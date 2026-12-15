//! 线路健康：网络层「硬错误」的归因、失败计数、黑名单与可用线路记忆。
//!
//! 为什么单独一个模块：`lines.rs` 负责「有哪些候选」，`net.rs` 负责「怎么发请求」，
//! 而「这条线路是不是刚被网络层打断、要不要暂时别再选它」这件事两边都要读，
//! 放在任一边都会形成环依赖。这里只做状态，不发请求。
//!
//! 三条规则（对应 3.0.14 报告 A 节）：
//!   1. 只有**链路层**失败才算 origin 不可用：DNS 污染 / TLS 阻断 / 连接重置 /
//!      连接被拒 / 超时。HTTP 4xx/5xx 是站点在说话，不是线路断了，绝不能据此换线；
//!   2. 同一 origin 会话内失败 2 次后进黑名单，10 分钟 TTL，期间不再优先选它；
//!   3. 最近一次真正成功的 origin 落盘（下次启动优先用它），黑名单只在内存里 ——
//!      重启后网络环境可能已经变了，不该带着旧的坏印象启动。
//!
//! 3.0.21 补第 4 条（内存黑名单**救不了冷启动**：它随进程重启清零，所以每次开机
//! 都先撞一遍被墙的 origin）：
//!   4. 「经过完整协议」的失败（TCP 已接通、TLS 握手被断 —— 真机在
//!      huangguoai.com:443 上是 ClientHello 后 0.18–0.23s 的 RST）写进**本地拒绝表**
//!      并落盘；下次启动**直接跳过**，不再先撞。纯 DNS 污染不写
//!      （那可能只是临时），成功一次立刻把该 origin 从拒绝表删掉。
//!
//! 3.0.24（用户报「全部网络不可用」/ 骨架卡 7–16 秒）：拒绝表的有效期是**按「瞬时抖动」
//! 的假设**定的（refused 6h / 连续超时 30min / TLS 24h），但真机上只有两个可用族，
//! 各自抖一次就被排除数小时 → 候选清空 → 无论怎么换都只能报「线路全部不可用」，只能等
//! TTL 自己过期。第 5 条改成「短 ttl 起步、同类重犯才加重」：
//!   5. refused 10 分钟 / 连续超时 5 分钟 / TLS 2 小时起步；同一 origin 在旧记录还没过期时
//!      又犯**同一类**失败，才按 ×3、×6 加重（封顶 [`DENY_TTL_MAX`] = 24h）。成功一次就清表、
//!      计数归零。这样「抖一下」只花 10 分钟，「一直坏」仍然会被压到一天。
//!      另外几条兜底：全部候选都在表里时强制重探一轮（`lines::forced_reprobe`），
//!      设置页还能一键 [`reset_all`] 清空重探。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 黑名单有效期（报告要求 10 分钟）。
const BLACKLIST_TTL: Duration = Duration::from_secs(10 * 60);
/// 同一 origin 连续失败多少次判死。
const FAIL_THRESHOLD: u32 = 2;
const HEALTH_FILE: &str = "line-health.json";
/// 本地拒绝表（3.0.21）：**落盘**。和上面 10 分钟的内存黑名单是两件事：
/// 黑名单管「这一轮别优先选它」，拒绝表管「重启后别再白等它」。
/// 有效期按失败形态分档，起步 5 分钟～2 小时，同类重犯加重到顶 24 小时（3.0.24）。
const DENY_FILE: &str = "line-deny.json";
/// TLS 阻断 / 握手后被 reset 写表后的**起步**有效期（3.0.24：24h → 2h）。
///
/// 为什么不再一上来就 24 小时：真机（小米九 / 3.0.23 验收）上只有两个可用族，
/// 每族各抖一次就被排除一整天 → 候选清空 → 用户看到的是「线路全部不可用」。
/// 2 小时足够覆盖「这一轮冷启动别再白等它」，又能让网络环境一好转就自己恢复。
/// 真的持续坏下去的 origin 由 [`DENY_ESCALATION`] 加重到 [`DENY_TTL_MAX`]。
const DENY_TTL_SECS: u64 = 2 * 60 * 60;
/// 拒绝表任何一档允许的**最长**有效期（3.0.24）：加重到顶也只压 24 小时。
///
/// 单独一个上限是因为 [`DENY_TTL_SECS`] 现在是「起步值」而不是「上限」——
/// 以前它一个常量身兼两职（默认值 + clamp 上限），改小起步值会顺手把加重也压死。
const DENY_TTL_MAX: u64 = 24 * 60 * 60;
/// 「纯超时」写表后的起步有效期（3.0.24：30min → 5min）。
///
/// 为什么更短：一条被墙的 origin 是黑洞时，我们只等得到「自己的预算用尽」（首屏 3–6s），
/// 而这也可能只是弱网下的慢请求。5 分钟足够覆盖「这一次冷启动之后连着几次都白等」，
/// 又不会因为一次基站切换就把一条能用的线路丢掉半小时。
const TIMEOUT_DENY_TTL_SECS: u64 = 5 * 60;
/// `refused` 写表后的**起步**有效期（3.0.24：6h → 10min）。
///
/// 真机根因：`err=refused` 是这类网络里最常见的瞬时形态（服务器重启、临时限流、
/// 中间设备抖动都会给），6 小时把它当成「这一天都别试」是错的。10 分钟足够让
/// 这一轮冷启动不再反复白撞，又能在用户在设置里点一下重探后马上恢复。
const REFUSED_DENY_TTL_SECS: u64 = 10 * 60;
/// 同一 origin 在旧记录**还没过期**时又犯同类失败的加重倍数（3.0.24）。
///
/// 第 1 次 ×1（起步 ttl），第 2 次 ×3，第 3 次及以后 ×6 —— 乘完封顶 [`DENY_TTL_MAX`]。
/// 效果：refused 10min → 30min → 1h；连续超时 5min → 15min → 30min；
/// TLS 2h → 6h → 12h。**不成功就不降级**，但「抖一次」也只花起步那点时间。
const DENY_ESCALATION: [u64; 3] = [1, 3, 6];
/// 同一 origin 连续几次「纯超时」才判死（3.0.22，可配）。
///
/// 真机（小米九 / 2026-11-28）的失败形态是 `err=timeout` 的黑洞：主域 12s 一次、
/// 一次冷启动能白等三次以上。单次超时不写表（可能只是抖动），连续两次就写。
static TIMEOUT_DENY_THRESHOLD: AtomicU32 = AtomicU32::new(2);
/// 默认阈值（`set_timeout_deny_threshold(0)` 复位用）。
const TIMEOUT_DENY_DEFAULT: u32 = 2;

/// 覆盖「连续几次超时写表」的阈值（0 = 回到默认 2）。返回生效值。
///
/// 目前只有单测和排查脚本会调它（真机上看的是默认值 2）；留着是为了现场能改，
/// 不用重编译就能验证「阈值 1 / 3 会不会更合适」。
#[allow(dead_code)]
pub fn set_timeout_deny_threshold(n: u32) -> u32 {
    let n = if n == 0 { TIMEOUT_DENY_DEFAULT } else { n.clamp(1, 10) };
    TIMEOUT_DENY_THRESHOLD.store(n, Ordering::Relaxed);
    n
}

pub fn timeout_deny_threshold() -> u32 {
    TIMEOUT_DENY_THRESHOLD.load(Ordering::Relaxed)
}

#[derive(Clone, Debug)]
struct Entry {
    fails: u32,
    /// 黑名单到期时间；None = 还没判死。
    until: Option<Instant>,
    /// 连续「纯超时」次数（成功或别的错误类型都会清零）—— 见 [`TIMEOUT_DENY_THRESHOLD`]。
    timeouts: u32,
}

static STATE: RwLock<Option<HashMap<String, Entry>>> = RwLock::new(None);

/// 最近一次换线尝试的候选明细（诊断报告里读，只在内存里留一份）。
static PROBE_LOG: RwLock<Vec<serde_json::Value>> = RwLock::new(Vec::new());

pub fn record_probe(rows: Vec<serde_json::Value>) {
    if let Ok(mut log) = PROBE_LOG.write() {
        *log = rows;
    }
}

pub fn probe_log() -> Vec<serde_json::Value> {
    PROBE_LOG.read().map(|log| log.clone()).unwrap_or_default()
}
static DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

fn with_state<R>(f: impl FnOnce(&mut HashMap<String, Entry>) -> R) -> R {
    let mut slot = match STATE.write() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    f(slot.get_or_insert_with(HashMap::new))
}

fn health_path() -> Option<PathBuf> {
    DIR.read()
        .ok()
        .and_then(|dir| dir.as_ref().map(|dir| dir.join(HEALTH_FILE)))
}

pub fn bind(dir: &Path) {
    if let Ok(mut slot) = DIR.write() {
        *slot = Some(dir.to_path_buf());
    }
    /* 换数据目录（测试/切账号）后，拒绝表与成功记录必须重新从盘里读，
       否则会把上一个目录的记忆带过来。 */
    if let Ok(mut slot) = DENY.write() {
        *slot = None;
    }
    if let Ok(mut slot) = SUCCEEDED.write() {
        *slot = None;
    }
}

/// 链路层失败分类。返回 None 表示这是「站点在回答/我们自己的安全策略」，
/// 不是线路不可用。
///
/// 这里刻意不认 `HTTP xxx`、业务错误文案和策略拒绝：把 403 当成线路挂了会
/// 在账号没权限时满世界换线路，那是比「打不开」更难查的 bug。
pub fn fault_kind(message: &str) -> Option<&'static str> {
    let msg = message.trim();
    if msg.is_empty() || msg.starts_with("HTTP ") || msg == "401" || msg == "403" {
        return None;
    }
    // 我们自己的安全策略拒绝（内网地址、降级重定向、跨域凭据…）不是线路问题。
    if msg.contains("禁止") || msg.contains("只允许") || msg.contains("仅供游客") {
        return None;
    }
    let lower = msg.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle) || msg.contains(needle));
    if has(&["dns", "解析失败", "name or service not known", "no such host"]) {
        Some("dns")
    } else if has(&["tls", "ssl", "handshake", "certificate", "证书"]) {
        Some("tls")
    } else if has(&["reset", "eof", "broken pipe", "connection aborted", "connection closed", "连接被重置"]) {
        Some("reset")
    } else if has(&["refused", "拒绝连接"]) {
        Some("refused")
    } else if has(&["unreachable", "no route to host", "network is down", "网络不可达"]) {
        Some("unreachable")
    } else if has(&["timeout", "timed out", "deadline", "超时"]) {
        Some("timeout")
    } else if has(&["connect error", "connection error", "sendrequest", "send request"]) {
        /* reqwest 在系统级 RST 上给的原文就是 `client error (Connect) ← tcp connect error
           ← deadline has elapsed`：既没有 "timeout" 也没有 "reset" 字样。
           真机首轮就是因为漏了这条，明明被拦却当成普通业务失败（不换线、甩英文）。 */
        Some("connect")
    } else {
        None
    }
}

static SAVED: RwLock<Option<(String, Instant)>> = RwLock::new(None);

/// 记一次成功：清掉失败计数与黑名单，并把「上次可用线路」落盘。
pub fn note_success(origin: &str) {
    if origin.is_empty() {
        return;
    }
    with_state(|state| {
        state.remove(origin);
    });
    /* 成功一次就从拒绝表删掉 + 记进「成功过」集合（冷启动超时压缩要用）。 */
    clear_deny(origin);
    if let Ok(mut slot) = SUCCEEDED.write() {
        if let Some(set) = slot.as_mut() {
            set.insert(origin.to_string());
        } else {
            *slot = Some(std::collections::HashSet::from([origin.to_string()]));
        }
    }
    /* 每次成功都写盘没必要（首页一屏十几个请求）：同一 origin 一分钟内只写一次。 */
    let skip = SAVED
        .read()
        .ok()
        .and_then(|saved| saved.clone())
        .is_some_and(|(saved, at)| saved == origin && at.elapsed() < Duration::from_secs(60));
    if skip {
        return;
    }
    save_last_good(origin);
    if let Ok(mut slot) = SAVED.write() {
        *slot = Some((origin.to_string(), Instant::now()));
    }
}

/// 记一次失败；达到阈值进黑名单，返回本次判定出的错误类型。
///
/// 3.0.22：顺带维护「连续纯超时」计数 —— 拒绝表要不要写由 [`note_transport_failure`] 定，
/// 单次超时只累加、不判死。
pub fn note_failure(origin: &str, message: &str) -> Option<&'static str> {
    let kind = fault_kind(message)?;
    if origin.is_empty() {
        return Some(kind);
    }
    let now = Instant::now();
    with_state(|state| {
        let entry = state.entry(origin.to_string()).or_insert(Entry { fails: 0, until: None, timeouts: 0 });
        entry.fails = entry.fails.saturating_add(1);
        if kind == "timeout" {
            entry.timeouts = entry.timeouts.saturating_add(1);
        } else {
            /* 「连续」才计数：中间夹一次别的失败类型就重新数 */
            entry.timeouts = 0;
        }
        if entry.fails >= FAIL_THRESHOLD {
            entry.until = Some(now + BLACKLIST_TTL);
        }
    });
    Some(kind)
}

/// 该 origin 连续超时了几次（没记录为 0）。只在写拒绝表时用。
fn timeout_streak(origin: &str) -> u32 {
    with_state(|state| state.get(origin).map(|entry| entry.timeouts).unwrap_or(0))
}

/// 立即判死（自动换线时对「刚刚失败的那条」用）：不用等第二次。
pub fn penalize(origin: &str) {
    if origin.is_empty() {
        return;
    }
    let until = Instant::now() + BLACKLIST_TTL;
    with_state(|state| {
        let entry = state
            .entry(origin.to_string())
            .or_insert(Entry { fails: FAIL_THRESHOLD, until: Some(until), timeouts: 0 });
        entry.fails = entry.fails.max(FAIL_THRESHOLD);
        entry.until = Some(until);
    });
}

pub fn blacklisted(origin: &str) -> bool {
    let now = Instant::now();
    with_state(|state| match state.get(origin) {
        Some(entry) => entry.until.is_some_and(|until| now < until),
        None => false,
    })
}

/* ── 本地拒绝表（3.0.21 A 节） ───────────────────────────────
 *
 * 真机事实（小米九 / Xiaomi_501_5G，2026-11-25）：huangguoai.com:443 是 **TLS 级 RST**
 * —— TCP 能连上，ClientHello 之后 0.18–0.23s 被断。每次冷启动都要先吞一个超时、
 * 再灌几十条探活才切到 .cc 镜像，7 次冷启动里 2 次 35 秒没内容。
 *
 * 内存黑名单救不了这件事：它随进程重启清零。所以这里单开一张**落盘**的表，
 * 只记「TCP 通了、TLS 握手被断」这种经过完整协议的失败（纯 DNS 污染可能是临时的，
 * 不写表），24 小时过期，命中就直接跳过、连探活都不发。
 */

/// 拒绝表条目：判死时刻（unix 秒）+ 这条记录的有效期（秒）+ 同类失败的重犯次数。
///
/// 3.0.22 起按「失败形态」给不同有效期：TLS 阻断 / 握手后被 reset 是网络侧的持续封锁，
/// 2 小时起步（3.0.24 前是 24 小时）；`refused` 与连续超时可能只是瞬时（服务器重启、
/// 基站切换），10 分钟 / 5 分钟起步。3.0.24 起 `repeats`（落盘）决定加重倍数：
/// 同一条线路在旧记录还没过期时又坏一次 → ×3，再坏 → ×6（封顶 [`DENY_TTL_MAX`]）。
#[derive(Clone, Copy, Debug)]
struct Denied {
    at: u64,
    ttl: u64,
    /// 同类失败的第几次（1 = 首次，落盘里老记录没有这个字段时按 1 算）。
    repeats: u32,
    /// 失败类型（`tls` / `refused` / `reset` / `timeout`…）：只有**同一类**重犯才加重。
    /// 超时和 TLS 被断不是一回事，混着数会把一次偶发超时升级成「一直被墙」。
    kind: &'static str,
}

/// 失败类型收成 `&'static str`：拒绝表要落盘、要跨进程比较「是不是同一类失败」，
/// 不能借调用方传进来的临时字符串。不认识的类型归成 `""`。
fn static_kind(reason: &str) -> &'static str {
    match reason {
        "tls" => "tls",
        "refused" => "refused",
        "reset" => "reset",
        "timeout" => "timeout",
        "dns" => "dns",
        "connect" => "connect",
        "unreachable" => "unreachable",
        _ => "",
    }
}

/// origin → 判死记录。懒加载自 [`DENY_FILE`]。
static DENY: RwLock<Option<HashMap<String, Denied>>> = RwLock::new(None);
/// 本次进程里真的成功过的 origin。「已经成功过的 origin 不降超时」要用它：
/// 磁盘上的 last_good 只有一条，而一次冷启动里可能有两条线路先后成功过。
static SUCCEEDED: RwLock<Option<std::collections::HashSet<String>>> = RwLock::new(None);
/// 拒绝表文件路径。
fn deny_path() -> Option<PathBuf> {
    DIR.read()
        .ok()
        .and_then(|dir| dir.as_ref().map(|dir| dir.join(DENY_FILE)))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// 读拒绝表（丢掉过期条目）。文件坏了就当空的：拒绝表是优化，不该拖垮启动。
fn read_deny_file() -> HashMap<String, Denied> {
    let Some(path) = deny_path() else { return HashMap::new() };
    let Ok(text) = std::fs::read_to_string(&path) else { return HashMap::new() };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return HashMap::new() };
    let now = now_secs();
    value
        .get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let origin = crate::net::normalize_base(item.get("origin").and_then(Value::as_str)?)?;
                    let at = item.get("at").and_then(Value::as_u64)?;
                    /* 老格式（3.0.21）没有 ttl 字段：按 TLS 档起步值算。
                       时钟回拨（at 比现在还晚）也当成刚判死，别永久钉死一条线路 */
                    let ttl = item
                        .get("ttl")
                        .and_then(Value::as_u64)
                        .unwrap_or(DENY_TTL_SECS)
                        .min(DENY_TTL_MAX);
                    /* 3.0.24：重犯次数也落盘（老记录按 1 次算）。
                       夹一下上限：分母之外的值（手改过的文件）不能让它永远加重 */
                    let repeats = item
                        .get("count")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .clamp(1, DENY_ESCALATION.len() as u64) as u32;
                    let kind = static_kind(item.get("kind").and_then(Value::as_str).unwrap_or(""));
                    /* 3.0.24 收紧了 TTL 口径。老版本写下的记录（没有 kind 字段，ttl 按旧口径
                       最长 24 小时）最多只在新口径的 TLS 档内继续生效 —— 否则升级完仍然会
                       卡在旧死锁里：「表里躺着一条 6 小时的 refused，可用族全被挡」。
                       带 kind 的新记录按自己的档位（含加重）算，不在这里打折。 */
                    let ttl = if kind.is_empty() { ttl.min(DENY_TTL_SECS) } else { ttl };
                    (now.saturating_sub(at) < ttl).then_some((origin, Denied { at, ttl, repeats, kind }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn with_deny<R>(f: impl FnOnce(&mut HashMap<String, Denied>) -> R) -> R {
    let mut slot = match DENY.write() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    if slot.is_none() {
        *slot = Some(read_deny_file());
    }
    f(slot.get_or_insert_with(HashMap::new))
}

fn save_deny() {
    let Some(path) = deny_path() else { return };
    let items: Vec<Value> = with_deny(|table| {
        let now = now_secs();
        table.retain(|_, entry| now.saturating_sub(entry.at) < entry.ttl);
        table
            .iter()
            .map(|(origin, entry)| {
                json!({ "origin": origin, "at": entry.at, "ttl": entry.ttl, "count": entry.repeats, "kind": entry.kind })
            })
            .collect()
    });
    let body = json!({ "items": items }).to_string();
    let temp = path.with_extension("json.tmp");
    let _ = std::fs::write(&temp, body).and_then(|_| std::fs::rename(&temp, path));
}

/// 拒绝表命中时返回「判死了多久」（秒）；没命中返回 None。
pub fn blocked_age(origin: &str) -> Option<u64> {
    let origin = crate::net::normalize_base(origin)?;
    with_deny(|table| {
        table.get(&origin).and_then(|entry| {
            let age = now_secs().saturating_sub(entry.at);
            (age < entry.ttl).then_some(age)
        })
    })
}

pub fn blocked(origin: &str) -> bool {
    blocked_age(origin).is_some()
}

/// 写拒绝表 + 落盘 + 打一行 logcat（真机复测就是用这行确认「这次没白等」）。
///
/// TLS 档的起步有效期；`refused` / 连续超时走 [`deny_for`] 用更短的 ttl。
#[allow(dead_code)]
pub fn deny(origin: &str, reason: &str) {
    deny_for(origin, reason, DENY_TTL_SECS);
}

/// 同 [`deny`]，但可以指定这条记录的**起步**有效期（见 [`Denied`]）。
///
/// 3.0.24 起两件事同时发生：
///   * 同一条线路在旧记录还没过期时又被判死 → 重犯次数 +1，ttl 按 [`DENY_ESCALATION`]
///     加重（10 分钟 → 30 分钟 → 1 小时，TLS 档 2h → 6h → 12h，封顶 [`DENY_TTL_MAX`]）；
///   * 旧记录还活着且比这次的加重值更长 → 保留旧到期时间（只更新计数），
///     免得「每次失败都从 now 重新计时」变成永久续期。
pub fn deny_for(origin: &str, reason: &str, ttl_secs: u64) {
    let Some(origin) = crate::net::normalize_base(origin) else { return };
    let base = ttl_secs.clamp(60, DENY_TTL_MAX);
    let kind = static_kind(reason);
    let at = now_secs();
    /* 返回：(生效 ttl, 生效起点, 重犯次数)。
       起点 == now 表示这次真的延长/新建了记录，值得打一行；只是「旧记录更晚到期、不动」就不打。 */
    let (ttl, entry_at, repeats) = with_deny(|table| {
        let previous = table.get(&origin).copied();
        /* 只有「旧记录还没过期」才算重犯：过期之后再坏是新一轮，从起步值算起 */
        let live = previous.filter(|old| at.saturating_sub(old.at) < old.ttl);
        /* 而且只有**同一类**失败才算重犯（见 [`Denied::kind`]） */
        let repeats = live
            .filter(|old| old.kind == kind)
            .map(|old| old.repeats.saturating_add(1))
            .unwrap_or(1)
            .clamp(1, DENY_ESCALATION.len() as u32);
        let factor = DENY_ESCALATION[(repeats - 1) as usize];
        let escalated = base.saturating_mul(factor).min(DENY_TTL_MAX);
        let entry = match live {
            /* 旧记录还活着、而且比这次更晚到期：保留它 —— 换成一种失败不该让一条
               已经被判死的线路提前解封（比如 TLS 被断 2h 之后又来一次 5min 的超时） */
            Some(old) if old.at.saturating_add(old.ttl) >= at.saturating_add(escalated) => old,
            _ => Denied { at, ttl: escalated, repeats, kind },
        };
        let entry_at = entry.at;
        let ttl = entry.ttl;
        let repeats = entry.repeats;
        table.insert(origin.clone(), entry);
        (ttl, entry_at, repeats)
    });
    save_deny();
    /* 第一次写（或升级成更硬的判断 / 加重）才打日志：同一条线路每次失败都打会刷屏 */
    if entry_at == at {
        crate::netlog::deny_origin(&origin, reason, ttl, repeats);
    }
}

/// 成功一次就把该 origin 从拒绝表删掉：拒绝表只是「别先撞」的优化，
/// 一旦证明它是通的，必须立刻恢复它（否则会白丢一条可用线路）。
///
/// 3.0.24 起 `pub(crate)`：强制重探（`lines::forced_reprobe`）探通一条时也要立刻清记录。
pub(crate) fn clear_deny(origin: &str) {
    let Some(origin) = crate::net::normalize_base(origin) else { return };
    let removed = with_deny(|table| table.remove(&origin).is_some());
    if removed {
        save_deny();
    }
}

/// 清空拒绝表 + 内存失败计数/黑名单（设置页「清空线路缓存并重探」，3.0.24）。
///
/// 清的是**失败记忆**，不是成功记忆：`last_good`（上次真通过的那条）和本次进程里
/// 「成功过」的集合都保留 —— 它们不是「失败计数」，而且清掉只会让下次冷启动多撞一轮。
///
/// 返回清掉多少条拒绝表记录，供 toast / 诊断报告显示。
pub fn reset_all() -> usize {
    let cleared = with_deny(|table| {
        let count = table.len();
        table.clear();
        count
    });
    save_deny();
    /* 内存黑名单（10 分钟）与「连续超时」计数一起清：它们和拒绝表是同一件事的两个层级，
       只清落盘那张表会让用户在设置里点了「清空」之后仍被内存黑名单挡住。 */
    with_state(|state| state.clear());
    if let Ok(mut log) = PROBE_LOG.write() {
        log.clear();
    }
    cleared
}

/// 当前拒绝表里**仍然有效**的 origin（诊断 / 日志用，不含凭据或请求内容）。
pub fn denied_origins() -> Vec<String> {
    let now = now_secs();
    with_deny(|table| {
        table
            .iter()
            .filter(|(_, entry)| now.saturating_sub(entry.at) < entry.ttl)
            .map(|(origin, _)| origin.clone())
            .collect()
    })
}

/// 这个 origin 有没有成功过（本次进程 / 磁盘上的 last_good）。
/// 冷启动把首枪预算压到 1.5s 时，**只压没成功过的**（成功过的不降超时）。
pub fn ever_succeeded(origin: &str) -> bool {
    succeeded_in_session(origin) || crate::net::normalize_base(origin)
        .is_some_and(|o| last_good().as_deref().is_some_and(|last| last == o))
}

/// 本次进程内已经真的成功过的 origin（不含磁盘上的旧 last_good）。
pub fn succeeded_in_session(origin: &str) -> bool {
    let Some(origin) = crate::net::normalize_base(origin) else { return false };
    SUCCEEDED
        .read()
        .ok()
        .and_then(|set| set.as_ref().map(|set| set.contains(&origin)))
        .unwrap_or(false)
}

/// 「经过完整协议」或「快失败」的失败：TCP 已接通但 TLS 握手被断、或连接被立刻拒绝。
///
/// 3.0.22 补充真机（小米九 / 2026-11-28，同一家宽带，主域黑洞 + 镜像多 `refused`）：
/// 只认 `tls` / `SendRequest` 阶段的 `reset` 时，拒绝表在这类网络里**永远是空的**
/// —— 表空 → 冷启动每次都从最坏的那条撞起。
///
/// 所以把 `refused` 也算进来：TCP 层 0.08 秒就回 RST，说明对端/中间设备明确不让连，
/// 大概率不是瞬时抖动。纯 DNS 污染仍不写（移动网络里 DNS 一分钟能变三次）。
///
/// `timeout` **不能**只看一句错误文案就写表：一次超时可能只是弱网慢请求，阈值判断
/// （同一 origin 连续 N 次）在 [`note_transport_failure`] 里做，这里不认。
pub fn complete_protocol_failure(message: &str) -> bool {
    match fault_kind(message) {
        Some("tls") => true,
        Some("refused") => true,
        /* SendRequest 阶段的 reset 说明 TCP 已经通了（握手之后才断）；
           Connect 阶段的 reset / 纯 timeout 不算 */
        Some("reset") => {
            let lower = message.to_ascii_lowercase();
            lower.contains("sendrequest")
                || lower.contains("before message completed")
                || lower.contains("handshake")
        }
        _ => false,
    }
}

/// 失败样本收口：内存黑名单 + 拒绝表，一处判定。
///
/// 调用方（`net.rs` 的 `edge_route`）已经拿到 `fault_kind` 的结论；这里再加一层
/// 「要不要写 24 小时拒绝表」的判断：
///   * `tls` / 握手后 `reset` / `refused` → 立刻写；
///   * `timeout` → 同一 origin 连续 [`timeout_deny_threshold`] 次才写（30 分钟有效期）；
///   * 其余（dns / connect / unreachable）→ 不写，可能只是临时。
pub fn note_transport_failure(origin: &str, message: &str) -> Option<&'static str> {
    let kind = note_failure(origin, message)?;
    if complete_protocol_failure(message) {
        /* refused 也可能只是服务器重启/维护窗口：比 TLS 阻断短一个量级 */
        let ttl = if kind == "refused" { REFUSED_DENY_TTL_SECS } else { DENY_TTL_SECS };
        deny_for(origin, kind, ttl);
    } else if kind == "timeout" && timeout_streak(origin) >= timeout_deny_threshold() {
        deny_for(origin, kind, TIMEOUT_DENY_TTL_SECS);
    }
    Some(kind)
}

fn save_last_good(origin: &str) {
    let Some(path) = health_path() else { return };
    let saved_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let body = json!({ "last_good": origin, "saved_at": saved_at }).to_string();
    let temp = path.with_extension("json.tmp");
    let _ = std::fs::write(&temp, body).and_then(|_| std::fs::rename(&temp, path));
}

/// 上次成功线路的「新鲜期」（3.0.20）：24 小时内成功过，冷启动就直接用它当头号候选，
/// 连主域都不探（被墙网络里每次先撞主域是最贵的浪费）。超过 24 小时只当普通候选，
/// 优先级降到发布页镜像之后 —— 网络环境可能早就变了。
pub const LAST_GOOD_FRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// 上次成功线路 + 距那次成功过了多久（磁盘记录，可能为空）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastGood {
    pub origin: String,
    pub age: Duration,
}

impl LastGood {
    /// 24 小时内成功过：可以跳过探活直接沿用。
    pub fn fresh(&self) -> bool {
        self.age < LAST_GOOD_FRESH
    }
}

pub fn last_good_info() -> Option<LastGood> {
    let text = std::fs::read_to_string(health_path()?).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let origin = crate::net::normalize_base(value.get("last_good").and_then(Value::as_str)?)?;
    let saved_at = value.get("saved_at").and_then(Value::as_u64).unwrap_or(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    Some(LastGood {
        origin,
        age: Duration::from_secs(now.saturating_sub(saved_at)),
    })
}

/// 上次真正连通过、且仍然可信的 origin（磁盘记录，可能为空）。
pub fn last_good() -> Option<String> {
    last_good_info().map(|last| last.origin)
}

/// 测试用全局互斥：`bind()` 改的是进程级状态，多线程跑用例时必须串行。
#[cfg(test)]
pub fn test_state_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 诊断/日志快照：黑名单 + 本地拒绝表与失败计数（不含任何凭据或请求内容）。
pub fn snapshot() -> Value {
    let now = Instant::now();
    let blocked = with_state(|state| {
        state
            .iter()
            .filter(|(_, entry)| entry.until.is_some_and(|until| now < until))
            .map(|(origin, entry)| {
                json!({
                    "origin": origin,
                    "fails": entry.fails,
                    "ttl_left_s": entry.until.map(|until| until.saturating_duration_since(now).as_secs()).unwrap_or(0),
                })
            })
            .collect::<Vec<_>>()
    });
    let denied = with_deny(|table| {
        table
            .iter()
            .map(|(origin, entry)| json!({ "origin": origin, "age_s": now_secs().saturating_sub(entry.at), "ttl_s": entry.ttl, "count": entry.repeats }))
            .collect::<Vec<_>>()
    });
    json!({ "blacklist": blocked, "deny": denied, "last_good": last_good(), "last_good_age_s": last_good_info().map(|last| last.age.as_secs()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_only_transport_level_failures() {
        for (message, kind) in [
            ("error sending request ← client error (Connect) ← dns error", "dns"),
            ("DNS 解析失败", "dns"),
            ("error sending request ← client error (SendRequest) ← tls handshake eof", "tls"),
            ("connection reset by peer (os error 104)", "reset"),
            ("tls handshake eof", "tls"),
            ("error sending request ← connection refused", "refused"),
            ("请求超时", "timeout"),
            ("operation timed out", "timeout"),
            /* 小米九真机原文（2026-11-25）：系统 DNS 指到死地址时就是这个链条 */
            ("error sending request for url (https://pku.zekpkeusp.cc/api/edge/request) ← client error (Connect) ← tcp connect error ← deadline has elapsed", "timeout"),
            ("error sending request for url (https://x/api/edge/request) ← client error (Connect) ← tcp connect error", "connect"),
            ("error sending request for url (https://x/) ← client error (SendRequest) ← connection closed before message completed", "reset"),
        ] {
            assert_eq!(fault_kind(message), Some(kind), "{message}");
        }
        for message in [
            "HTTP 403: forbidden",
            "HTTP 500: server error",
            "401",
            "403",
            "镜像线路仅供游客浏览；登录/注册请切换到固定线路",
            "禁止访问普通内网",
            "接口返回失败",
            "",
        ] {
            assert_eq!(fault_kind(message), None, "{message}");
        }
    }

    #[test]
    fn two_failures_blacklist_and_success_clears() {
        /* note_success 会落盘 last_good，必须和别的「用临时目录」的用例串行 */
        let _guard = disk_guard();
        let origin = "https://bl.example";
        assert!(!blacklisted(origin));
        note_failure(origin, "tls handshake eof");
        assert!(!blacklisted(origin), "一次失败不该判死");
        note_failure(origin, "connection reset by peer");
        assert!(blacklisted(origin), "两次失败后进黑名单");

        note_success(origin);
        assert!(!blacklisted(origin), "成功一次就该解除");

        /* HTTP 错误不计数：四次 403 之后仍然可选 */
        for _ in 0..4 {
            note_failure(origin, "HTTP 403: forbidden");
        }
        assert!(!blacklisted(origin));
    }

    #[test]
    fn penalize_blocks_immediately() {
        let _guard = disk_guard();
        let origin = "https://pen.example";
        penalize(origin);
        assert!(blacklisted(origin));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hguox-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `bind()` 改的是进程级全局目录，而 cargo test 默认多线程跑 ——
    /// 所有碰线路健康状态的用例必须串行，否则会互相把对方的数据目录换掉。
    fn disk_guard() -> std::sync::MutexGuard<'static, ()> {
        super::test_state_lock()
    }

    /// 3.0.21 A1（3.0.22 扩充）：`tls` / 握手后被 reset / **`refused`** 才写拒绝表；
    /// 纯 DNS 污染 / 连接超时 / 连不上（connect）不写 —— 那可能只是临时。
    #[test]
    fn only_complete_protocol_failures_enter_the_deny_table() {
        for message in [
            "error sending request ← client error (SendRequest) ← tls handshake eof",
            "tls handshake eof",
            "error sending request for url (https://x/) ← client error (SendRequest) ← connection closed before message completed",
            /* 3.0.22 真机失败形态（小米九 / 2026-11-28）：TCP 立刻被拒，0.08–1.3s */
            "error sending request ← connection refused",
            "error sending request for url (https://x/api/edge/request) ← client error (Connect) ← tcp connect error ← Connection refused (os error 111)",
        ] {
            assert!(complete_protocol_failure(message), "应当写拒绝表：{message}");
        }
        for message in [
            "error sending request ← client error (Connect) ← dns error",
            "DNS 解析失败",
            "error sending request ← client error (Connect) ← tcp connect error ← deadline has elapsed",
            "请求超时",
            "operation timed out",
            "HTTP 403: forbidden",
            "connection reset by peer (os error 104)",
            "",
        ] {
            assert!(!complete_protocol_failure(message), "不该写拒绝表：{message}");
        }
    }

    /// 3.0.22 A2 / 3.0.24：`refused` 立刻写表（真机这类网络的主失败形态），
    /// 起步有效期 10 分钟（3.0.24 前是 6 小时 —— 那是「全部网络不可用」的直接原因）。
    #[test]
    fn refused_enters_the_deny_table_immediately_with_a_short_ttl() {
        let _guard = disk_guard();
        let dir = temp_dir("deny-refused");
        bind(&dir);
        let origin = "https://qnv.example.cc";
        assert!(!blocked(origin), "空表：不该命中");
        note_transport_failure(origin, "error sending request ← connection refused");
        assert!(blocked(origin), "连接被拒一次就该写表（0.08s 的失败，不值得再撞一轮）");

        /* 起步有效期是 10 分钟：读回来带 ttl/count 字段，且比 TLS 档短 */
        let text = std::fs::read_to_string(dir.join(DENY_FILE)).expect("要落盘");
        let value: Value = serde_json::from_str(&text).unwrap();
        let ttl = value["items"][0]["ttl"].as_u64().unwrap();
        assert_eq!(ttl, REFUSED_DENY_TTL_SECS, "{text}");
        assert_eq!(ttl, 10 * 60, "3.0.24 起 refused 起步 10 分钟");
        assert_eq!(value["items"][0]["count"].as_u64(), Some(1), "首次记录数是 1");
        assert!(ttl < DENY_TTL_SECS);

        /* 10 分钟零 1 分之后再读：过期丢弃（以前是 6 小时，这就是那道死锁） */
        let stale = now_secs().saturating_sub(REFUSED_DENY_TTL_SECS + 60);
        std::fs::write(
            dir.join(DENY_FILE),
            json!({ "items": [{ "origin": origin, "at": stale, "ttl": REFUSED_DENY_TTL_SECS }] }).to_string(),
        )
        .unwrap();
        bind(&dir);
        assert!(!blocked(origin), "refused 的记录只留 10 分钟");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.24 验收 1：三种失败类型写进表的 TTL 与设计表一致 ——
    /// tls 2h / refused 10min / 连续超时 5min（不再是 24h / 6h / 30min）。
    #[test]
    fn the_three_failure_kinds_write_the_3_0_24_ttls() {
        let _guard = disk_guard();
        /* 常量本身就是「设计表」：单一事实来源，单测和实现对不上会先在这里红 */
        assert_eq!(DENY_TTL_SECS, 2 * 60 * 60, "TLS 阻断起步 2 小时");
        assert_eq!(REFUSED_DENY_TTL_SECS, 10 * 60, "refused 起步 10 分钟");
        assert_eq!(TIMEOUT_DENY_TTL_SECS, 5 * 60, "连续超时起步 5 分钟");
        assert_eq!(DENY_TTL_MAX, 24 * 60 * 60, "加重封顶 24 小时");

        let dir = temp_dir("deny-ttl-table");
        bind(&dir);
        let read_ttl = |origin: &str| -> u64 {
            let text = std::fs::read_to_string(dir.join(DENY_FILE)).expect("要落盘");
            let value: Value = serde_json::from_str(&text).unwrap();
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["origin"].as_str() == Some(origin))
                .and_then(|item| item["ttl"].as_u64())
                .unwrap_or(0)
        };

        note_transport_failure("https://tls.example.cc", "tls handshake eof");
        assert_eq!(read_ttl("https://tls.example.cc"), DENY_TTL_SECS, "TLS 档");

        note_transport_failure("https://refused.example.cc", "error sending request ← connection refused");
        assert_eq!(read_ttl("https://refused.example.cc"), REFUSED_DENY_TTL_SECS, "refused 档");

        let timeout = "error sending request ← client error (Connect) ← tcp connect error ← deadline has elapsed";
        note_transport_failure("https://timeout.example.cc", timeout);
        note_transport_failure("https://timeout.example.cc", timeout);
        assert_eq!(read_ttl("https://timeout.example.cc"), TIMEOUT_DENY_TTL_SECS, "连续超时档");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.24 验收 2：「同类重犯升到长 TTL」—— 旧记录还没过期时再犯同一种失败才加重
    /// （×1 → ×3 → ×6，封顶 24h）；成功一次就清表、计数归零；过期之后重犯从起步值重新算。
    #[test]
    fn repeated_failures_escalate_the_ttl_and_success_resets_it() {
        let _guard = disk_guard();
        let dir = temp_dir("deny-escalate");
        bind(&dir);
        let origin = "https://flaky.example.cc";
        let read = |field: &str| -> u64 {
            let text = std::fs::read_to_string(dir.join(DENY_FILE)).expect("要落盘");
            let value: Value = serde_json::from_str(&text).unwrap();
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["origin"].as_str() == Some(origin))
                .and_then(|item| item[field].as_u64())
                .unwrap_or(0)
        };

        note_transport_failure(origin, "error sending request ← connection refused");
        assert_eq!(read("ttl"), REFUSED_DENY_TTL_SECS, "首次：起步 10 分钟");
        assert_eq!(read("count"), 1);

        note_transport_failure(origin, "error sending request ← connection refused");
        assert_eq!(read("ttl"), REFUSED_DENY_TTL_SECS * 3, "第 2 次重犯：×3 = 30 分钟");
        assert_eq!(read("count"), 2);

        note_transport_failure(origin, "error sending request ← connection refused");
        assert_eq!(read("ttl"), REFUSED_DENY_TTL_SECS * 6, "第 3 次重犯：×6 = 1 小时");
        assert_eq!(read("count"), 3);

        /* 再来第 4 次：倍数封顶在 ×6，不会无限涨；也绝不会超过 24 小时 */
        note_transport_failure(origin, "error sending request ← connection refused");
        assert_eq!(read("ttl"), REFUSED_DENY_TTL_SECS * 6, "封顶在 ×6");
        assert!(read("ttl") <= DENY_TTL_MAX);

        /* TLS 档同样加重：2h → 6h → 12h（不是一上来就 24h） */
        let tls_origin = "https://tls-flaky.example.cc";
        crate::line_health::deny_for(tls_origin, "tls", DENY_TTL_SECS);
        crate::line_health::deny_for(tls_origin, "tls", DENY_TTL_SECS);
        let text = std::fs::read_to_string(dir.join(DENY_FILE)).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let tls_ttl = value["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["origin"].as_str() == Some(tls_origin))
            .and_then(|item| item["ttl"].as_u64())
            .unwrap_or(0);
        assert_eq!(tls_ttl, DENY_TTL_SECS * 3, "TLS 第 2 次重犯 ×3 = 6 小时");

        /* 成功一次：清表 + 计数归零 —— 下次再坏是新的第 1 次（起步值） */
        note_success(origin);
        assert!(!blocked(origin), "通了就从表里删掉");
        note_transport_failure(origin, "error sending request ← connection refused");
        assert_eq!(read("ttl"), REFUSED_DENY_TTL_SECS, "成功之后再坏：回到起步值");
        assert_eq!(read("count"), 1);

        /* 过期之后重犯也算新一轮：把记录改成「刚过期」，再写一次 */
        let expired = now_secs().saturating_sub(REFUSED_DENY_TTL_SECS + 1);
        std::fs::write(
            dir.join(DENY_FILE),
            json!({ "items": [{ "origin": origin, "at": expired, "ttl": REFUSED_DENY_TTL_SECS, "count": 2 }] }).to_string(),
        )
        .unwrap();
        bind(&dir);
        note_transport_failure(origin, "error sending request ← connection refused");
        assert_eq!(read("ttl"), REFUSED_DENY_TTL_SECS, "过期的旧记录不算重犯");
        assert_eq!(read("count"), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.24 验收 3：设置页「清空线路缓存并重探」要能**一次清干净**——
    /// 拒绝表（含落盘）+ 内存黑名单/连续超时计数，且不清 last_good（那是成功记忆）。
    #[test]
    fn reset_all_clears_the_deny_table_and_the_memory_blacklist() {
        let _guard = disk_guard();
        let dir = temp_dir("deny-reset");
        bind(&dir);
        let origin = "https://reset.example.cc";
        note_transport_failure(origin, "error sending request ← connection refused");
        assert!(blocked(origin));
        assert_eq!(denied_origins(), vec![origin.to_string()]);
        note_success(origin); /* 造一条 last_good，验证它不会被清掉 */
        note_transport_failure(origin, "error sending request ← connection refused");
        penalize(origin);
        assert!(blacklisted(origin), "内存黑名单里也该有它");

        let cleared = reset_all();
        assert!(cleared >= 1, "返回清掉的条数（{cleared}）");
        assert!(!blocked(origin), "拒绝表清空");
        assert!(denied_origins().is_empty(), "内存里的表也空了");
        assert!(!blacklisted(origin), "内存黑名单一起清（否则点了「清空」还是选不到它）");
        assert_eq!(last_good().as_deref(), Some(origin), "last_good 是成功记忆，不清");

        /* 落盘也清了：换目录再 bind 回来（= 重启）仍然不命中 */
        bind(&dir);
        assert!(!blocked(origin), "落盘文件里的记录也删掉了");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.22 A3：单次超时**不**写表（可能只是弱网慢请求），同一 origin 连续两次才写，
    /// 中间夹一次别的失败类型就重新计数；阈值可配。
    #[test]
    fn consecutive_timeouts_deny_at_the_configured_threshold() {
        let _guard = disk_guard();
        let dir = temp_dir("deny-timeout");
        bind(&dir);
        let origin = "https://blackhole.example.cc";
        let timeout = "error sending request ← client error (Connect) ← tcp connect error ← deadline has elapsed";

        note_transport_failure(origin, timeout);
        assert!(!blocked(origin), "一次超时不能判死（可能只是瞬时抖动）");
        note_transport_failure(origin, "error sending request ← client error (Connect) ← dns error");
        note_transport_failure(origin, timeout);
        assert!(!blocked(origin), "中间夹了别的失败类型：连续计数要重新数");

        note_transport_failure(origin, timeout);
        assert!(blocked(origin), "连续两次超时才写表");
        assert!(blocked_age(origin).is_some());

        /* 阈值可配：改成 1 次 */
        assert_eq!(set_timeout_deny_threshold(1), 1);
        let other = "https://one-shot.example.cc";
        note_transport_failure(other, timeout);
        assert!(blocked(other), "阈值改成 1 之后，一次超时就写表");
        set_timeout_deny_threshold(0);
        assert_eq!(timeout_deny_threshold(), 2, "0 = 回到默认阈值");

        /* 成功一次立刻解除（超时记录的短 ttl 不能让它赖着） */
        note_success(origin);
        assert!(!blocked(origin), "通了就必须从拒绝表里删掉");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deny_table_persists_until_its_ttl_and_is_cleared_by_a_success() {
        let _guard = disk_guard();
        let dir = temp_dir("deny");
        bind(&dir);
        let origin = "https://huangguoai.com";

        assert!(!blocked(origin), "空表：不该命中");
        note_transport_failure(origin, "error sending request ← client error (SendRequest) ← tls handshake eof");
        assert!(blocked(origin), "TLS 被断一次就该写进拒绝表");
        assert_eq!(blocked_age(origin), Some(0), "刚判死，年龄 0 秒");

        /* 落盘：换目录再 bind 回来，等于「重启进程」 */
        let text = std::fs::read_to_string(dir.join(DENY_FILE)).expect("拒绝表要落盘");
        assert!(text.contains("huangguoai.com"), "{text}");
        bind(&dir);
        assert!(blocked(origin), "重启后仍然命中（这一条就是 3.0.21 要的「下次启动直接跳过」）");

        /* 超过 TLS 档（2h）的条目读回来就丢掉 —— 3.0.24 前这里是 24h，
           真机上「两个可用族各抖一次 = 一整天没网」就死在这一点上 */
        let stale_at = now_secs().saturating_sub(DENY_TTL_SECS + 60);
        std::fs::write(
            dir.join(DENY_FILE),
            json!({ "items": [{ "origin": origin, "at": stale_at }] }).to_string(),
        )
        .unwrap();
        bind(&dir);
        assert!(!blocked(origin), "过了这一档 TTL 就不再跳过（网络可能已经变了）");

        /* 成功一次立刻解除：拒绝表只是「别先撞」，不是永久判决 */
        note_transport_failure(origin, "tls handshake eof");
        assert!(blocked(origin));
        note_success(origin);
        assert!(!blocked(origin), "成功一次必须把拒绝表里的这条删掉");
        assert!(ever_succeeded(origin), "成功过的 origin 进「成功过」集合（不降超时）");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.24 升级路径：旧版本（没有 kind 字段、ttl 按旧口径最长 24h）写下的记录，
    /// 最多只在新口径的 TLS 档（2h）内继续生效；换一种失败不会让已判死的线路提前解封。
    #[test]
    fn legacy_records_are_capped_and_a_different_kind_never_shortens_the_ban() {
        let _guard = disk_guard();
        let dir = temp_dir("deny-legacy");
        bind(&dir);
        let origin = "https://legacy.example.cc";
        let now = now_secs();
        let write = |at: u64, ttl: u64| {
            std::fs::write(
                dir.join(DENY_FILE),
                json!({ "items": [{ "origin": origin, "at": at, "ttl": ttl }] }).to_string(),
            )
            .unwrap();
            bind(&dir);
        };

        /* 旧格式（没有 kind）：3 小时前判死、写着 6 小时的 ttl —— 按新口径最长 2 小时算，已过期。
           这一条就是「升级到 3.0.24 之后旧表还在挡路」的修复。 */
        write(now.saturating_sub(3 * 3600), 6 * 3600);
        assert!(!blocked(origin), "老口径 6 小时的记录按新口径最多留 2 小时");

        /* 1 小时前的旧记录仍然生效（还没到 2 小时） */
        write(now.saturating_sub(3600), 6 * 3600);
        assert!(blocked(origin), "2 小时之内的旧记录继续生效，不会一升级就全放行");

        /* 换一种失败不缩短已有的判死时间：TLS 判 2 小时之后来一次 5 分钟的超时 */
        reset_all();
        crate::line_health::deny_for(origin, "tls", DENY_TTL_SECS);
        let tls_ttl = std::fs::read_to_string(dir.join(DENY_FILE))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value["items"][0]["ttl"].as_u64())
            .unwrap_or(0);
        assert_eq!(tls_ttl, DENY_TTL_SECS);
        crate::line_health::deny_for(origin, "timeout", TIMEOUT_DENY_TTL_SECS);
        assert!(blocked(origin), "换成超时之后仍然在表里");
        let after = std::fs::read_to_string(dir.join(DENY_FILE))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value["items"][0]["ttl"].as_u64())
            .unwrap_or(0);
        assert_eq!(after, DENY_TTL_SECS, "换一类失败不许把 2 小时降成 5 分钟");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// DNS 污染只进内存黑名单，不写 24 小时的拒绝表。
    #[test]
    fn dns_pollution_never_enters_the_deny_table() {
        let _guard = disk_guard();
        let dir = temp_dir("deny-dns");
        bind(&dir);
        let origin = "https://pku.example.cc";
        note_transport_failure(origin, "error sending request ← client error (Connect) ← dns error");
        assert!(!blocked(origin), "DNS 污染可能只是临时，不能写 24 小时拒绝表");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.20：冷启动只在 last_good「24h 内成功过」时才跳过探活；
    /// 超过一天就只当普通候选（`fresh()` 为假）。
    #[test]
    fn last_good_recency_decides_the_boot_fast_path() {
        let _guard = disk_guard();
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hguox-last-good-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        bind(&dir);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();

        let write = |saved_at: u64| {
            std::fs::write(
                dir.join(HEALTH_FILE),
                json!({ "last_good": "https://huangguoai.com", "saved_at": saved_at }).to_string(),
            )
            .unwrap();
        };

        write(now - 60);
        let last = last_good_info().expect("刚成功过的一分钟前要能读回来");
        assert_eq!(last.origin, "https://huangguoai.com");
        assert!(last.fresh(), "1 分钟前成功过：冷启动直接沿用");

        write(now - 23 * 3600);
        assert!(last_good_info().expect("23 小时前").fresh(), "23 小时仍在新鲜期内");

        write(now - 25 * 3600);
        assert!(!last_good_info().expect("25 小时前").fresh(), "超过 24 小时降级为普通候选");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn succeeded_in_session_distinguishes_live_success_from_disk_last_good() {
        let _guard = disk_guard();
        let dir = temp_dir("session-ok");
        bind(&dir);
        let disk_only = "https://disk-only.example.cc";
        let live_ok = "https://live-ok.example.cc";
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        std::fs::write(
            dir.join(HEALTH_FILE),
            json!({ "last_good": disk_only, "saved_at": now }).to_string(),
        )
        .unwrap();
        assert!(ever_succeeded(disk_only));
        assert!(!succeeded_in_session(disk_only), "仅磁盘记录不算本进程已验证成功");
        note_success(live_ok);
        assert!(succeeded_in_session(live_ok), "本进程刚成功过必须返回 true");
        std::fs::remove_dir_all(&dir).ok();
    }
}
