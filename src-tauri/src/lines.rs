//! Upstream lines and mirrors published by the upstream address pages.
//! Publisher scripts are parsed as data; remote JavaScript is never executed.

use dom_query::Document;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, Instant};

pub const FIXED: [(&str, &str); 1] = [
    ("固定线路 1", "https://huangguoai.com"),
];
const PUBLISH_PAGES: [&str; 2] = [
    "https://huangguoai.pages.dev/",
    "https://huang-guo.pages.dev/",
];
/// 发布页域名本身，绝不能再拼子域当镜像用。
const PUBLISHER_HOSTS: [&str; 4] = [
    "huangguoai.pages.dev",
    "huang-guo.pages.dev",
    "huangguoai.com",
    "huangguoai.ai",
];
const MIRROR_MAX: usize = 60;
const PUBLISH_ARRAY_MAX: usize = 256;
const RECOMMENDED_MAX: usize = 20;
/// 国内实测：唯一可用的发布页 page+publish.js 耗时 2.1–7.2s（10 轮里 1 轮 >6s），
/// 6 秒预算会周期性把整份镜像列表判死，所以放到 12 秒。
const PAGE_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_PUBLISH_BYTES: usize = 512 * 1024;
const AUTO_PROBE_PATH: &str = "/api/videos?page=1&size=1";
/// 国内实测镜像探活 1.13–2.75s；3.0.14 真机再加一条：TLS 握手可能被概率性 RST，
/// 一次成功要 1.5–3s，所以预算放宽到 8 秒（内含最多 3 次尝试）。
const AUTO_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const AUTO_MIRROR_MAX: usize = 10;
/// 探测总预算里**每个域名族**最多占几条（3.0.22-b）。
///
/// 真机事故（小米九 / 2026-11-28 / W115，b1/b2 轮到）：发布页推的新族
/// `*.qxeylvrkf.cc` 有 8 个随机子域、**整族不可用**（92–156ms 就 refused），
/// 8 条预算被它一次吃光，真正能用的 `*.wsaditmwl.cc` 一条都没被探到 ——
/// 不清数据的常规启动从 1.577s 退化到 8.03 / 17.41s，第三轮直接没内容。
/// 所以候选按族封顶：一族只花 2 条，剩下的留给别的族。
const PROBE_PER_FAMILY: usize = 2;
/// 3.0.21：一次选线/换线的**探测总预算**（按「探测请求条数」算，不是按 origin 算）。
///
/// 真机证据（小米九，被墙网络）：一次冷启动里有 **47–108 条 `cmd=probe`** ——
/// 10 条候选 × 最多 3 次重试 + 9 条种子 + 主域，全都在白撞。目标是 ≤ 8 条：
/// 主域 2 + 镜像 4 + 兜底种子 2 就够判断「这一轮谁能用」了，因为 SETTLE_GRACE
/// 拿到第一个成功就收工。
///
/// 3.0.22-b 提到 10：加了「每族 ≤2 条」之后，单靠 8 条遇到「一族 2 条 + 种子 2 条
/// 全灭」时仍然探不到第 3 个族；10 条仍是个位数、仍远低于曾经的 22–39 条。
const PROBE_BUDGET: usize = 10;
/// 3.0.22：**整个进程**（一次冷启动）允许多少条自动探活。
///
/// 3.0.21 把 8 条当成「一次选线的预算」，但一次冷启动里会自动选线好几次
/// （boot 的 `line_auto` + 每次硬错误的 `line_failover` + 首屏 1s/3s/7s 重试），
/// 每建一次 gate 就又拿满 8 条 —— 真机 5 秒内发出 24 条 probe（17 个 origin）。
/// 现在这条预算挂在全进程上，用尽即停，并且打一行 `[net] probe budget exhausted n=10/10`。
const PROCESS_PROBE_BUDGET: usize = PROBE_BUDGET;
/// 探测并发上限（个位数）。被墙网络里 4 条并发足够在 2–4 秒内出结果，
/// 又不会像以前那样一次把 40+ 条请求塞进连接池排队。
const PROBE_CONCURRENCY: usize = 4;
/// 3.0.22-c：4 个槽里**永久保留 1 个**给「种子 / last-good」探活。
///
/// 真机根因（小米九 / c6768be）：死族把 4 条槽全占了，可用族的探活只能排队。
/// 种子与 last-good 是「最可能能用的那几条」，它们必须随时能上场。
const PROBE_RESERVED_SLOTS: usize = 1;
/// 3.0.22-c：从没成功过的族，同一时刻只放 1 条探活（死族并发上限）。
const PROBE_DEAD_FAMILY_LIMIT: usize = 1;
/// 3.0.24：全部候选都在拒绝表里时的**强制重探**总量（并发仍受 [`PROBE_CONCURRENCY`] 约束）。
///
/// 4 条并发 × 8 条总量 ≈ 两批，最快 2 秒内就能判出「到底有没有一条能通」。
/// 它有自己的预算闸门（[`ProbeGate::new`]）：走到这一步时全进程的 10 条预算通常
/// 已经被前面的候选花光了，再借 `ProbeGate::process()` 就等于什么都不做。
const FORCED_REPROBE_MAX: usize = 8;
/// 强制重探单条候选的预算（3.0.25：5s → 2s）。
///
/// 这一步只在「候选全被拒绝表挡住」时触发，要判的是 refused / TLS 阻断这种秒回的错误；
/// 5s 会让一次冷启动的最坏耗时变成 2.5s（正常轮）+ 5s（强制轮）＝ 7.5s，用户体感就是
/// 「点了设置页的重新识别，转好久」。2s × 两批（并发 4 / 总量 8）足够判死也够救活。
const FORCED_REPROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MIRROR_CACHE_TTL: Duration = Duration::from_secs(300);
/// 3.0.25：一轮自动选线的**总预算**（无可用 last_good 时）。
/// 以前三段叠加：last-good 串行 2.5s + 发布页最多 12s + 探活 8s —— 冷启动能到二十秒。
const PICK_BUDGET: Duration = Duration::from_millis(2500);
/// 3.0.25：发布页最多挡在探活前面多久。拿到镜像就多一批候选，拿不到就用已发出的主域/种子。
const LISTING_WAIT: Duration = Duration::from_millis(900);
/// 3.0.25：不等发布页、立刻开探的内置种子条数（每族各一条，见 `warm_seeds`）。
/// 取 2 是因为「两个不同的族」比「同族两个子域」的成功率高得多，且给发布页镜像留预算。
const SEED_WARM_MAX: usize = 2;
/// 3.0.25：预算不够这么多就**不做**强制重探（省得用户点一下白等）。
const FORCED_REPROBE_MIN: Duration = Duration::from_millis(400);
const SETTLE_GRACE: Duration = Duration::from_millis(350);
/// 冷启动「上次成功线路」单独探活的时间预算（3.0.20）。只有 2.5 秒：
/// 它 24 小时内刚成功过，正常一次握手 1–2 秒；超时就当它挂了走完整流程。
const LAST_GOOD_PROBE: Duration = Duration::from_millis(2500);
/// 第一个发布页成功后，再给另一页这么久补齐列表（另一页常常是被污染的，别等它）。
const MIRROR_GRACE: Duration = Duration::from_millis(2000);
/// 内置兜底（3.0.25 起**每轮都探**，不再等发布页候选够不够 `SEED_MIN`）：已知可用族的前缀。上游换族会失效，所以只当「发布页拉不到」时的最后一道兜底，
/// 且**不授予凭据信任**（不进 `TRUSTED_MIRRORS`）。
/// 3.0.14：`huang-guo.pages.dev/publish.js` 现在给的是 `aqkmowihz.cc` / `xxslfswu.cc`
/// 两族（子域是 19 所高校前缀随机拼）。旧族 dvygahpw/zuxszoix 已经探不通，
/// 保留两条旧族当「上游又换回来」的兜底，但新族排在前面。
const SEED_MIRRORS: [&str; 9] = [
    "https://thu.wsaditmwl.cc",
    "https://pku.wsaditmwl.cc",
    "https://zju.wsaditmwl.cc",
    "https://thu.aqkmowihz.cc",
    "https://pku.aqkmowihz.cc",
    "https://thu.xxslfswu.cc",
    "https://thu.dvygahpw.cc",
    "https://pku.dvygahpw.cc",
    "https://thu.zuxszoix.cc",
];
const MIRROR_CACHE_FILE: &str = "lines-cache.json";

/// Only origins actually parsed from a trusted publisher can enter this set.
/// Loading line.json, displaying the current line and probing a host never add trust.
static TRUSTED_MIRRORS: RwLock<Vec<String>> = RwLock::new(Vec::new());
/// 落盘缓存里的 origin：只允许「自动切线切过去（游客浏览）」，**不授予**登录凭据信任。
static CACHED_MIRRORS: RwLock<Vec<String>> = RwLock::new(Vec::new());
static MIRRORS_CACHE: RwLock<Option<(Instant, Value)>> = RwLock::new(None);
/// 应用数据目录，由 [`bind`] 在启动时绑定；落盘列表写这里。
static CACHE_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

pub fn bind(dir: &Path) {
    if let Ok(mut slot) = CACHE_DIR.write() {
        *slot = Some(dir.to_path_buf());
    }
}

fn cache_path() -> Option<PathBuf> {
    CACHE_DIR
        .read()
        .ok()
        .and_then(|dir| dir.as_ref().map(|dir| dir.join(MIRROR_CACHE_FILE)))
}

/// 把发布页解析出的列表落盘：下次发布页整晚拉不到时，仍有候选可探活。
fn save_mirrors_cache(items: &[Value]) {
    let Some(path) = cache_path() else { return };
    let saved_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if let Ok(text) = serde_json::to_string(&json!({ "saved_at": saved_at, "items": items })) {
        let _ = std::fs::write(path, text);
    }
}

/// 读回上一次成功的列表，标记 `stale`。**不调用 [`remember_published`]**：
/// 磁盘上的东西不是发布页说的，不能给登录凭据信任。
fn load_mirrors_cache() -> Option<Value> {
    let text = std::fs::read_to_string(cache_path()?).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let items: Vec<Value> = value
        .get("items")?
        .as_array()?
        .iter()
        .filter(|item| {
            item.get("url")
                .and_then(Value::as_str)
                .is_some_and(|url| crate::net::normalize_base(url).is_some())
        })
        .take(MIRROR_MAX)
        .cloned()
        .collect();
    if items.is_empty() {
        return None;
    }
    let recommended = items.iter().take(RECOMMENDED_MAX).cloned().collect::<Vec<_>>();
    remember_cached(&items);
    Some(json!({
        "source": "cache",
        "script": "",
        "items": items,
        "recommended_source": "cache",
        "recommended": recommended,
        "errors": [],
        "stale": true,
        "saved_at": value.get("saved_at").and_then(Value::as_u64).unwrap_or(0),
    }))
}

fn remember_published(items: &[Value]) {
    let mut known = TRUSTED_MIRRORS
        .write()
        .unwrap_or_else(|error| error.into_inner());
    for origin in items
        .iter()
        .filter_map(|item| item.get("url").and_then(Value::as_str))
    {
        if !known.iter().any(|value| value == origin) {
            if known.len() >= 256 {
                known.remove(0);
            }
            known.push(origin.to_owned());
        }
    }
}

pub fn is_trusted_mirror(origin: &str) -> bool {
    TRUSTED_MIRRORS
        .read()
        .map(|known| known.iter().any(|value| value == origin))
        .unwrap_or(false)
}

/// 落盘缓存里的 origin：可以自动切过去（游客浏览），但登录凭据信任仍只看
/// [`is_trusted_mirror`] / 固定线路 / 用户自定义线路。
pub fn is_cached_mirror(origin: &str) -> bool {
    CACHED_MIRRORS
        .read()
        .map(|known| known.iter().any(|value| value == origin))
        .unwrap_or(false)
}

/// 本次进程里**真探活通过**的 origin（3.0.22 A5）。
///
/// 为什么需要第三档：内置种子（`SEED_MIRRORS`）刻意不进 `TRUSTED_MIRRORS`（凭据信任），
/// 也不在落盘缓存里，于是 `net::apply_base` 的允许清单把它们全挡了 —— 真机上就成了
/// 「探活明明返回 ok（thu.wsaditmwl.cc 连续 7 次 1.0–1.9s ok），换线却一次都没成，
/// `[net] switch` 一行都没有，最后停在错误页」。
///
/// 这一档只是「**我们亲手从自己的候选表里探通过的地址**」，可以当线路用（游客浏览），
/// 但**不授予凭据信任**：`trusted_auth_origin` 不看它，切过去之后
/// `session.rebase_if_trusted` 仍为假 → 会话照样清掉，token 不会带过去。
static VERIFIED: RwLock<Vec<String>> = RwLock::new(Vec::new());
const VERIFIED_MAX: usize = 32;

/// 探活通过（拿到健康视频列表）时登记。只在内存里，进程重启即清空。
pub fn remember_verified(origin: &str) {
    let Some(origin) = crate::net::normalize_base(origin) else { return };
    let mut known = VERIFIED.write().unwrap_or_else(|error| error.into_inner());
    if known.iter().any(|value| value == &origin) {
        return;
    }
    if known.len() >= VERIFIED_MAX {
        known.remove(0);
    }
    known.push(origin);
}

/// 这条 origin 是不是本次进程里探活通过的候选（可以自动切过去，但**不带凭据**）。
pub fn is_verified_candidate(origin: &str) -> bool {
    VERIFIED
        .read()
        .map(|known| known.iter().any(|value| value == origin))
        .unwrap_or(false)
}

/// 首屏首枪可以改道去的「已知可用候选」（3.0.22-c 第三刀）。
///
/// 真机根因（`v3022b/n2.log`）：首屏第一条 `api_feed` 打在黑洞主域上等满 3000ms，
/// 而内置种子 `thu.wsaditmwl.cc` 的探活只要 1.58s。顺序：
///   ① 本进程探活成功过的 origin（`VERIFIED`）；
///   ② 24 小时内成功过的 `last_good`；
///   ③ 内置种子（按表序，跳过拒绝表 / 黑名单 / 本次已经试过的）。
///
/// 全部候选都不可用时返回 `None` —— 调用方这时才让首枪打主域（并给 1.5s 短预算）。
/// 不授予任何凭据信任：改道只是「游客请求换一条能通的线」，`trusted_auth_origin` 不看这里。
pub fn first_shot_candidate(exclude: &[String]) -> Option<String> {
    let usable = |origin: &str| {
        !is_fixed(origin)
            && !crate::line_health::blacklisted(origin)
            && !crate::line_health::blocked(origin)
            && !exclude.iter().any(|tried| tried.as_str() == origin)
    };
    let verified = VERIFIED
        .read()
        .map(|known| known.clone())
        .unwrap_or_default();
    if let Some(origin) = verified.into_iter().find(|origin| usable(origin)) {
        return Some(origin);
    }
    if let Some(last) = crate::line_health::last_good_info().filter(|last| last.fresh()) {
        if usable(&last.origin) {
            return Some(last.origin);
        }
    }
    SEED_MIRRORS
        .iter()
        .map(|origin| origin.to_string())
        .find(|origin| usable(origin))
}

#[cfg(test)]
fn clear_verified() {
    VERIFIED.write().unwrap_or_else(|error| error.into_inner()).clear();
}

fn remember_cached(items: &[Value]) {
    let mut known = CACHED_MIRRORS
        .write()
        .unwrap_or_else(|error| error.into_inner());
    known.clear();
    for origin in items
        .iter()
        .filter_map(|item| item.get("url").and_then(Value::as_str))
    {
        if known.len() >= 256 {
            break;
        }
        if !known.iter().any(|value| value == origin) {
            known.push(origin.to_owned());
        }
    }
}

pub fn fixed() -> Value {
    json!(FIXED
        .iter()
        .map(|(name, url)| json!({ "name": name, "url": url }))
        .collect::<Vec<_>>())
}

pub fn is_fixed(url: &str) -> bool {
    FIXED.iter().any(|(_, known)| *known == url)
}

struct PublishedPage {
    source: String,
    script: String,
    items: Vec<Value>,
}

/// Independent concurrent deadlines preserve either publisher's successful list.
///
/// 先到先用：任一页成功即可出列表，另一页只再等 [`MIRROR_GRACE`]。
/// 国内实测 `huangguoai.pages.dev` 被 DNS 污染（解析到 Facebook 段）会一直挂到超时，
/// 旧实现 `join` 死等两页，成功也要白等一整份 `PAGE_TIMEOUT`。
/// 两页都失败时退回磁盘上最后一次成功的列表（标 `stale`），不让自动选线变成零候选。
pub async fn mirrors() -> Result<Value, String> {
    let mut result = match publish_lists().await {
        Ok(value) => value,
        Err(error) => match load_mirrors_cache() {
            Some(mut cached) => {
                cached["errors"] = json!([error]);
                cached
            }
            None => return Err(error),
        },
    };
    let stale = result.get("stale").and_then(Value::as_bool) == Some(true);
    if let Some(items) = result.get("items").and_then(Value::as_array) {
        if !stale {
            // 只有真从发布页解析出来的 origin 才进信任集合。
            remember_published(items);
            save_mirrors_cache(items);
        }
    }
    result["stale"] = json!(stale);
    // 落盘兜底的结果不进内存缓存：发布页一恢复就立刻重试，别被 5 分钟 TTL 拖住。
    if !stale {
        if let Ok(mut cache) = MIRRORS_CACHE.write() {
            *cache = Some((Instant::now(), result.clone()));
        }
    }
    Ok(result)
}

/// 两个发布页并发拉取，第一个成功后再给另一页 `MIRROR_GRACE` 补齐。
async fn publish_lists() -> Result<Value, String> {
    let first = mirrors_from_page(PUBLISH_PAGES[0]);
    let second = mirrors_from_page(PUBLISH_PAGES[1]);
    tokio::pin!(first, second);
    let mut done: [Option<Result<PublishedPage, String>>; 2] = [None, None];
    let mut grace: Option<tokio::time::Instant> = None;
    while done[0].is_none() || done[1].is_none() {
        let deadline =
            grace.unwrap_or_else(|| tokio::time::Instant::now() + PAGE_TIMEOUT + Duration::from_secs(1));
        tokio::select! {
            result = &mut first, if done[0].is_none() => done[0] = Some(result),
            result = &mut second, if done[1].is_none() => done[1] = Some(result),
            _ = tokio::time::sleep_until(deadline) => break,
        }
        if grace.is_none() && done.iter().flatten().any(|result| result.is_ok()) {
            grace = Some(tokio::time::Instant::now() + MIRROR_GRACE);
        }
    }
    fn missing() -> Result<PublishedPage, String> {
        Err("地址发布页未返回".to_owned())
    }
    let [first, second] = done;
    merge_publishers(
        [first.unwrap_or_else(missing), second.unwrap_or_else(missing)],
        &crate::net::base(),
    )
}

/// Auto-pick uses a short-lived in-memory cache so repeated failovers avoid
/// re-fetching the publish pages every time.
async fn mirrors_cached() -> Result<Value, String> {
    if let Ok(cache) = MIRRORS_CACHE.read() {
        if let Some((at, value)) = cache.as_ref() {
            if at.elapsed() < MIRROR_CACHE_TTL {
                return Ok(value.clone());
            }
        }
    }
    mirrors().await
}

fn merge_publishers(
    results: [Result<PublishedPage, String>; 2],
    current: &str,
) -> Result<Value, String> {
    let mut pages = Vec::new();
    let mut errors = Vec::new();
    for (index, result) in results.into_iter().enumerate() {
        match result {
            Ok(page) => pages.push(page),
            Err(error) => errors.push(format!("{}: {error}", PUBLISH_PAGES[index])),
        }
    }
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    // Interleave lists so a full first page cannot hide the second publisher.
    for index in 0..MIRROR_MAX {
        for page in &pages {
            if let Some(item) = page.items.get(index) {
                if let Some(origin) = item.get("url").and_then(Value::as_str) {
                    if items.len() < MIRROR_MAX && seen.insert(origin.to_owned()) {
                        items.push(item.clone());
                    }
                }
            }
        }
    }
    if items.is_empty() {
        return Err(if errors.is_empty() {
            "地址发布页里没有可用的镜像地址".into()
        } else {
            errors.join("；")
        });
    }
    let mut recommended = Vec::new();
    let mut recommended_seen = HashSet::new();
    // The restored/rotated current line is display-only unless actually published.
    if let Some(origin) = crate::net::normalize_base(current) {
        if let Some(host) = url::Url::parse(&origin)
            .ok()
            .and_then(|value| value.host_str().map(str::to_owned))
        {
            recommended_seen.insert(origin.clone());
            recommended.push(json!({ "url": origin, "host": host }));
        }
    }
    for item in &items {
        if recommended.len() >= RECOMMENDED_MAX {
            break;
        }
        if let Some(origin) = item.get("url").and_then(Value::as_str) {
            if recommended_seen.insert(origin.to_owned()) {
                recommended.push(item.clone());
            }
        }
    }
    let sources: Vec<_> = pages.iter().map(|page| page.source.as_str()).collect();
    let scripts: Vec<_> = pages.iter().map(|page| page.script.as_str()).collect();
    Ok(
        json!({ "source": sources.join(", "), "script": scripts.join(", "), "items": items, "recommended_source": sources.join(", "), "recommended": recommended, "errors": errors }),
    )
}

async fn mirrors_from_page(page: &str) -> Result<PublishedPage, String> {
    // One deadline includes DNS, redirects, both bodies and parsing.
    tokio::time::timeout(PAGE_TIMEOUT, async {
        let html = get_text(page).await?;
        let script = script_src(page, &html)?;
        let js = get_text(&script).await?;
        let items = parse_mirrors(&js)?;
        Ok(PublishedPage {
            source: page.to_owned(),
            script,
            items,
        })
    })
    .await
    .map_err(|_| "获取地址发布页超时（12 秒）".to_owned())?
}

fn parse_mirrors(js: &str) -> Result<Vec<Value>, String> {
    let mut domains = js_array(js, "urls")?.unwrap_or_default();
    if domains.is_empty() {
        /* 发布脚本换写法（只给 `newestUrls` 里的完整 https://host，或整段没有 `urls` 数组）时，
           退回到「扫描所有字符串字面量里的域名」，别只认一种格式就把整份列表判死。
           仍然只做静态扫描，从不执行远端 JS。 */
        domains = scan_published_hosts(js)?;
    }
    let subs = js_array(js, "subdomains")?.unwrap_or_default();
    if domains.is_empty() {
        return Err("发布脚本中没有找到镜像域名".into());
    }
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    'domains: for domain in domains {
        let domain = domain.trim().trim_end_matches('/').to_ascii_lowercase();
        if !valid_dns_name(&domain) || PUBLISHER_HOSTS.contains(&domain.as_str()) {
            continue;
        }
        // 已经是三级以上主机名时不再拼子域，避免 thu.thu.xxx.cc 这种废候选。
        let hosts: Vec<_> = if subs.is_empty() || domain.split('.').count() >= 3 {
            vec![domain]
        } else {
            subs.iter()
                .filter_map(|sub| {
                    let sub = sub.trim().to_ascii_lowercase();
                    valid_dns_label(&sub).then(|| format!("{sub}.{domain}"))
                })
                .collect()
        };
        for host in hosts {
            if !valid_dns_name(&host) || PUBLISHER_HOSTS.contains(&host.as_str()) || !seen.insert(host.clone()) {
                continue;
            }
            let Some(origin) = crate::net::normalize_base(&format!("https://{host}")) else {
                continue;
            };
            items.push(json!({ "url": origin, "host": host }));
            if items.len() >= MIRROR_MAX {
                break 'domains;
            }
        }
    }
    if items.is_empty() {
        Err("发布脚本中没有合法镜像地址".into())
    } else {
        Ok(items)
    }
}

/// 静态扫描发布脚本里的字符串字面量，挑出「裸域名」或「完整 https://host」。
/// 发布页域名本身（pages.dev / huangguoai.com / .ai）会被剔除，免得拼出子域垃圾。
fn scan_published_hosts(js: &str) -> Result<Vec<String>, String> {
    let mut hosts = Vec::new();
    let mut seen = HashSet::new();
    for token in js_tokens(js)? {
        let JsToken::Quoted(raw) = token else { continue };
        let Ok(value) = js_string(raw) else { continue };
        let value = value.trim();
        if value.is_empty() || value.contains('@') || value.chars().any(char::is_control) {
            continue;
        }
        // 只认两种写法：完整 `https?://host`，或发布页那种带尾斜杠的站根 `xxx.cc/`。
        // 裸 `bad.example` 这种太含糊（注释/字符串/函数体里到处都是），一律不认。
        let rest = if let Some(rest) = value
            .strip_prefix("https://")
            .or_else(|| value.strip_prefix("http://"))
        {
            rest.trim_end_matches('/')
        } else if let Some(rest) = value.strip_suffix('/') {
            rest
        } else {
            continue;
        };
        // 带路径、端口、查询的一律不要：只接受裸 origin。
        if rest.contains('/') || rest.contains(':') || rest.contains('?') || rest.contains('#') {
            continue;
        }
        let host = rest.to_ascii_lowercase();
        if !valid_dns_name(&host) || PUBLISHER_HOSTS.contains(&host.as_str()) {
            continue;
        }
        if seen.insert(host.clone()) {
            hosts.push(host);
        }
        if hosts.len() >= PUBLISH_ARRAY_MAX {
            break;
        }
    }
    Ok(hosts)
}

fn valid_dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
}

fn valid_dns_name(value: &str) -> bool {
    value.len() <= 253
        && value.contains('.')
        && value.split('.').all(valid_dns_label)
        && !["localhost", "local", "internal", "home.arpa"]
            .iter()
            .any(|suffix| value == *suffix || value.ends_with(&format!(".{suffix}")))
        && url::Url::parse(&format!("https://{value}"))
            .ok()
            .is_some_and(|parsed| matches!(parsed.host(), Some(url::Host::Domain(_))))
}

/// Bounded decoded body; the publisher's outer deadline also covers a slow body.
async fn get_text(raw: &str) -> Result<String, String> {
    let target = url::Url::parse(raw).map_err(|_| "发布地址无效")?;
    // 发布页域名在国内会被 DNS 污染成公网 Facebook 段（不是 127.0.0.1，所以旧的
    // 「私网才回退 DoH」逻辑救不到），这里直接走加密 DoH 解析。
    let mut response = crate::net::get_public_dns(
        raw,
        PAGE_TIMEOUT,
        Some("text/html,application/javascript"),
        None,
    )
    .await?;
    // net::get checks DNS and redirects; publisher authority cannot cross origins.
    let final_url = response.url();
    if final_url.scheme() != "https"
        || final_url.origin() != target.origin()
        || (target.path().ends_with("/publish.js") && final_url.path() != target.path())
    {
        return Err("发布页或发布脚本跳转到了非可信地址".into());
    }
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PUBLISH_BYTES as u64)
    {
        return Err("地址发布页或脚本超过 512 KiB 限制".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| crate::net::err_text(&error))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_PUBLISH_BYTES {
            return Err("地址发布页或脚本超过 512 KiB 限制".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| "地址发布页或脚本不是有效 UTF-8".into())
}

fn script_src(page: &str, html: &str) -> Result<String, String> {
    let document = Document::from(html);
    for script in document.select("script[src]").iter() {
        if let Some(src) = script.attr("src") {
            if let Ok(url) = absolute(page, &src) {
                return Ok(url);
            }
        }
    }
    Err("地址发布页没有同源 publish.js 脚本".into())
}

fn absolute(base: &str, relative: &str) -> Result<String, String> {
    if relative.chars().any(char::is_control) {
        return Err("发布脚本地址含控制字符".into());
    }
    let base = url::Url::parse(base).map_err(|_| "发布页地址无效")?;
    let target = base.join(relative.trim()).map_err(|_| "发布脚本地址无效")?;
    if base.scheme() != "https"
        || target.scheme() != "https"
        || target.origin() != base.origin()
        || !target.username().is_empty()
        || target.password().is_some()
        || target.fragment().is_some()
        || target.path().rsplit('/').next() != Some("publish.js")
    {
        return Err("只接受发布页同源的 HTTPS publish.js".into());
    }
    Ok(target.to_string())
}

/// Persisted lines gain credential trust only after a publisher confirms them.
/// Anonymous probes must not call this function.
pub async fn verify_published_origin(origin: &str) -> Result<(), String> {
    let origin = crate::net::normalize_base(origin).ok_or("线路必须是安全 HTTPS origin")?;
    if is_fixed(&origin) || is_trusted_mirror(&origin) {
        return Ok(());
    }
    // Concurrent startup requests share a refresh and briefly cache misses.
    type Refresh = Option<(Instant, Result<(), String>)>;
    static REFRESH: std::sync::OnceLock<tokio::sync::Mutex<Refresh>> = std::sync::OnceLock::new();
    tokio::time::timeout(PAGE_TIMEOUT + Duration::from_secs(1), async {
        let mut refresh = REFRESH
            .get_or_init(|| tokio::sync::Mutex::new(None))
            .lock()
            .await;
        if is_trusted_mirror(&origin) {
            return Ok(());
        }
        if let Some((_, result)) = refresh
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(30))
        {
            result.clone()?;
        } else {
            let result = mirrors().await.map(|_| ());
            *refresh = Some((Instant::now(), result.clone()));
            result?;
        }
        if is_trusted_mirror(&origin) {
            Ok(())
        } else {
            Err("当前镜像未被可信地址发布页收录；请重新选择线路后登录".into())
        }
    })
    .await
    .map_err(|_| "验证镜像发布来源超时".to_owned())?
}

#[derive(Debug, PartialEq)]
enum JsToken<'a> {
    Ident(&'a str),
    Quoted(&'a str),
    Symbol(u8),
    Other,
}

/// A conservative lexer: comments, strings, templates and regular expressions
/// cannot introduce declarations. No remote JavaScript is ever evaluated.
fn js_tokens(source: &str) -> Result<Vec<JsToken<'_>>, String> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if bytes[at..].starts_with(b"//") {
            at += 2;
            while at < bytes.len() && bytes[at] != 10 {
                at += 1;
            }
            continue;
        }
        if bytes[at..].starts_with(b"/*") {
            at += 2;
            let Some(end) = source[at..].find("*/") else {
                return Err("发布脚本注释未闭合".into());
            };
            at += end + 2;
            continue;
        }
        if matches!(byte, 39 | 34 | 96) {
            let start = at;
            at += 1;
            while at < bytes.len() && bytes[at] != byte {
                if bytes[at] == 92 {
                    at += 1;
                }
                at += 1;
            }
            if at >= bytes.len() {
                return Err("发布脚本字符串未闭合".into());
            }
            at += 1;
            out.push(if byte == 96 {
                JsToken::Other
            } else {
                JsToken::Quoted(&source[start..at])
            });
            continue;
        }
        // Division is deliberately treated as a regex as well. Publisher data
        // requires no arithmetic; ambiguous input therefore fails closed.
        if byte == b'/' {
            at += 1;
            let mut in_class = false;
            while at < bytes.len() {
                match bytes[at] {
                    92 => {
                        at += 2;
                        continue;
                    }
                    b'[' => in_class = true,
                    b']' => in_class = false,
                    b'/' if !in_class => break,
                    10 | 13 => return Err("发布脚本包含不支持的表达式".into()),
                    _ => {}
                }
                at += 1;
            }
            if at >= bytes.len() {
                return Err("发布脚本表达式未闭合".into());
            }
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_alphabetic() {
                at += 1;
            }
            out.push(JsToken::Other);
            continue;
        }
        if byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$') {
            let start = at;
            at += 1;
            while at < bytes.len()
                && (bytes[at].is_ascii_alphanumeric() || matches!(bytes[at], b'_' | b'$'))
            {
                at += 1;
            }
            out.push(JsToken::Ident(&source[start..at]));
        } else {
            out.push(JsToken::Symbol(byte));
            at += 1;
        }
    }
    Ok(out)
}

fn js_string(raw: &str) -> Result<String, String> {
    let mut result = String::new();
    let mut chars = raw[1..raw.len() - 1].chars();
    while let Some(ch) = chars.next() {
        if ch != char::from(92) {
            if ch.is_control() {
                return Err("镜像字符串含控制字符".into());
            }
            result.push(ch);
            continue;
        }
        match chars.next() {
            Some(ch) if matches!(ch as u32, 92 | 39 | 34 | 47) => result.push(ch),
            Some('x') => {
                let code: String = chars.by_ref().take(2).collect();
                let byte = u8::from_str_radix(&code, 16)
                    .ok()
                    .filter(|_| code.len() == 2)
                    .ok_or("镜像字符串转义无效")?;
                result.push(char::from(byte));
            }
            Some('u') => {
                let code: String = chars.by_ref().take(4).collect();
                let number = u32::from_str_radix(&code, 16)
                    .ok()
                    .filter(|_| code.len() == 4)
                    .ok_or("镜像字符串转义无效")?;
                result.push(char::from_u32(number).ok_or("镜像字符串转义无效")?);
            }
            _ => return Err("镜像字符串含不支持的转义".into()),
        }
    }
    Ok(result)
}

/// Only literal top-level var/let/const arrays are accepted. Malformed
/// subdomains must not fall back to trusting the bare domains.
fn js_array(source: &str, name: &str) -> Result<Option<Vec<String>>, String> {
    let tokens = js_tokens(source)?;
    let mut depth = 0usize;
    let mut result = None;
    for (at, token) in tokens.iter().enumerate() {
        let declaration = matches!(token, JsToken::Ident("var" | "let" | "const"));
        if depth == 0 && declaration && tokens.get(at + 1) == Some(&JsToken::Ident(name)) {
            if result.is_some() {
                return Err(format!("发布脚本重复声明 {name}"));
            }
            if tokens.get(at + 2) != Some(&JsToken::Symbol(b'='))
                || tokens.get(at + 3) != Some(&JsToken::Symbol(b'['))
            {
                return Err(format!("发布脚本的 {name} 必须是字符串数组"));
            }
            let mut cursor = at + 4;
            let mut values = Vec::new();
            while tokens.get(cursor) != Some(&JsToken::Symbol(b']')) {
                let Some(JsToken::Quoted(raw)) = tokens.get(cursor) else {
                    return Err(format!("发布脚本的 {name} 含非字符串值"));
                };
                if values.len() >= PUBLISH_ARRAY_MAX {
                    return Err(format!("{name} exceeds the publisher array size limit"));
                }
                values.push(js_string(raw)?);
                cursor += 1;
                match tokens.get(cursor) {
                    Some(JsToken::Symbol(b',')) => cursor += 1,
                    Some(JsToken::Symbol(b']')) => {}
                    _ => return Err(format!("发布脚本的 {name} 数组格式无效")),
                }
            }
            if !matches!(tokens.get(cursor + 1), None | Some(JsToken::Symbol(b';'))) {
                return Err(format!("发布脚本的 {name} 不能使用动态表达式"));
            }
            result = Some(values);
        }
        match token {
            JsToken::Symbol(b'{' | b'(' | b'[') => depth += 1,
            JsToken::Symbol(b'}' | b')' | b']') => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(result)
}

/// Validate the unwrapped /api/videos data, rather than HTML or status alone.
pub(crate) fn healthy_video_data(data: &Value) -> bool {
    let Some(items) = data.get("items").and_then(Value::as_array) else {
        return false;
    };
    let Some(pagination) = data.get("pagination").and_then(Value::as_object) else {
        return false;
    };
    let integer = |key: &str| pagination.get(key).and_then(Value::as_u64);
    if integer("page").is_none_or(|n| n == 0)
        || integer("size").is_none_or(|n| n == 0)
        || integer("pages").is_none()
        || integer("total").is_none()
    {
        return false;
    }
    // These two fields are stable feed identity, unlike optional cover/score.
    items.iter().all(|item| {
        item.get("id")
            .and_then(Value::as_u64)
            .is_some_and(|id| id > 0)
            && item
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| !title.trim().is_empty())
    })
}

#[derive(Clone)]
pub struct Hit {
    pub tier: &'static str,
    pub url: String,
    pub ok: bool,
    pub reachable: bool,
    pub ms: u64,
    pub status: Option<u16>,
    error: Option<String>,
}

impl Hit {
    fn json(&self) -> Value {
        let mut value = json!({ "tier": self.tier, "url": self.url, "ok": self.ok,
            "reachable": self.reachable, "ms": self.ms, "status": self.status });
        if let Some(error) = &self.error {
            value["error"] = json!(error);
        }
        value
    }
}

async fn probe_hit(tier: &'static str, raw: &str) -> Hit {
    probe_hit_with(tier, raw, AUTO_PROBE_TIMEOUT, &ProbeGate::process()).await
}

/// 探测预算 + 并发闸门（3.0.21 A 节，3.0.22 改成**按进程**计）。
///
/// 以前每条候选自己重试 3 次，一次冷启动能刷出 47–108 条 `cmd=probe`；被墙网络里
/// 这些请求全是白撞，还把首屏挤在后面。
///
/// 3.0.21 的「一次选线共用一张预算（8 条）」**不够**：真机（小米九 / 2026-11-28）
/// 一次冷启动里 `line_auto` + `line_failover` + 首屏 1s/3s/7s 重试会各建一张 gate，
/// 5 秒内就发出 24 条探测（17 个不同 origin）。所以现在自动选线一律用
/// [`ProbeGate::process`]：**整个进程共享 8 条预算、共享 4 个并发槽**，用尽就停，
/// 并打一行 `[net] probe budget exhausted n=8`。
/// 手动测速（设置页「测速」）是用户显式点的，仍用 [`ProbeGate::new`] 自带预算。
#[derive(Clone)]
struct ProbeGate {
    /// `None` = 用全进程共享的那一份（自动选线）；`Some` = 自己一份（手动测速 / 单测）。
    left: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

/// 一次探活占住的并发槽（族闸门 + 池槽位），drop 即归还。
struct ProbeSlots {
    _family: Option<tokio::sync::OwnedSemaphorePermit>,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

/// 全进程共用的探测预算（3.0.22）：一次冷启动最多 8 条自动探活。
static PROCESS_PROBES_LEFT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(PROCESS_PROBE_BUDGET);
/// `[net] probe budget exhausted` 只打一次（否则每条被放弃的候选都刷一行）。
static PROBE_EXHAUSTED_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 通用并发槽（3.0.22-c）：`PROBE_CONCURRENCY` 减掉给种子 / last-good 的保留槽。
///
/// 真机根因（小米九 / c6768be / 清数据冷启 ×5）：4 条并发槽被死族占满（每条按
/// 3–6 秒的自适应首枪预算挂住），可用族的探活只能排队，首屏中位 6.22s。
/// 所以把「能用的那几条」的槽位从结构上留出来 —— 死族再多也抢不走。
fn general_sem() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| {
        std::sync::Arc::new(tokio::sync::Semaphore::new(
            PROBE_CONCURRENCY - PROBE_RESERVED_SLOTS,
        ))
    })
}

/// 保留槽（3.0.22-c）：只给 `tier=seed` / `last-good*` 用，平时空着也不借给死族。
fn reserved_sem() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(PROBE_RESERVED_SLOTS)))
}

/// 「从没成功过」的族共用的闸门：同族同时只放 [`PROBE_DEAD_FAMILY_LIMIT`] 条（3.0.22-c）。
///
/// 一族 8 个随机子域整族不可用时，以前一次能占满 4 条槽；现在一族最多 1 条，
/// 剩下的槽位留给别的族（真机：`*.wsaditmwl.cc` / `*.hvgbwwrxd.cc` 才是能用的）。
fn family_sem(family: &str) -> std::sync::Arc<tokio::sync::Semaphore> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Semaphore>>>,
    > = std::sync::OnceLock::new();
    let map = MAP.get_or_init(Default::default);
    let mut guard = match map.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard
        .entry(family.to_string())
        .or_insert_with(|| {
            std::sync::Arc::new(tokio::sync::Semaphore::new(PROBE_DEAD_FAMILY_LIMIT))
        })
        .clone()
}

impl ProbeGate {
    /// 自带预算的闸门（手动测速 / 单测）：预算只属于这一次调用。
    fn new(budget: usize) -> Self {
        Self {
            left: Some(std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                budget.min(MIRROR_MAX + 4),
            ))),
        }
    }

    /// 全进程共享的闸门（所有自动选线路径都用它）。
    fn process() -> Self {
        Self { left: None }
    }

    fn left_of(&self) -> usize {
        match &self.left {
            Some(left) => left.load(std::sync::atomic::Ordering::Relaxed),
            None => PROCESS_PROBES_LEFT.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// `true` = 全进程共享的闸门（自动选线）；`false` = 自带预算（手动测速 / 单测）。
    fn shared(&self) -> bool {
        self.left.is_none()
    }

    /// 用掉一个名额；用光了返回 false（并保证日志只打一次）。
    fn take_one(&self) -> bool {
        let shared = self.left.is_none();
        let taken = match &self.left {
            Some(left) => try_take(left),
            None => try_take(&PROCESS_PROBES_LEFT),
        };
        if !taken {
            note_probe_exhausted(shared);
        }
        taken
    }

    /// 拿一个探测名额（同时占一个并发槽）。预算用尽返回 None。
    ///
    /// 3.0.22-c 的三个约束都在这里：
    ///  * `reserved`（`tier=seed` / `last-good*`）抢不到通用槽时可以落**保留槽**，
    ///    死族只走通用槽 —— 可用族永远不会被死族排队排死；
    ///  * `family`（从没成功过的族）先拿族闸门，同族同时只放 1 条；
    ///  * 先抢槽、后扣预算（并发下不能先扣后排队，否则排队的一进来就把预算吃光）。
    async fn slot(&self, reserved: bool, family: Option<String>) -> Option<ProbeSlots> {
        if self.left_of() == 0 {
            note_probe_exhausted(self.left.is_none());
            return None;
        }
        let family_permit = match family {
            Some(family) => Some(family_sem(&family).acquire_owned().await.ok()?),
            None => None,
        };
        let slot = if let Ok(permit) = general_sem().clone().try_acquire_owned() {
            permit
        } else if reserved {
            match reserved_sem().clone().try_acquire_owned() {
                Ok(permit) => permit,
                /* 保留槽也满了（另一条种子 / last-good 在飞）：老老实实排通用槽 */
                Err(_) => general_sem().clone().acquire_owned().await.ok()?,
            }
        } else {
            general_sem().clone().acquire_owned().await.ok()?
        };
        self.take_one().then_some(ProbeSlots {
            _family: family_permit,
            _slot: slot,
        })
    }

    /// 剩余预算（单测用：验证「20 个并发只放行 8 个」）。
    #[cfg(test)]
    fn left(&self) -> usize {
        self.left_of()
    }
}

/// 原子地扣一个名额（用光返回 false）。
///
/// `fetch_update` 在新版 rustc 上标了 deprecated（指 `try_update`），但 `try_update`
/// 在旧 stable 上还不存在，CI 用哪版不确定 —— 这里显式关掉这条告警，保持与基线同一写法。
#[allow(deprecated)]
fn try_take(counter: &std::sync::atomic::AtomicUsize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    counter.fetch_update(Relaxed, Relaxed, |left| left.checked_sub(1)).is_ok()
}

/// 预算用尽时打一行（全进程只打一次）：`[net] probe budget exhausted n=10/10`。
fn note_probe_exhausted(shared: bool) {
    if !shared {
        return;
    }
    if !PROBE_EXHAUSTED_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let left = PROCESS_PROBES_LEFT.load(std::sync::atomic::Ordering::Relaxed);
        crate::netlog::probe_budget_exhausted(PROCESS_PROBE_BUDGET.saturating_sub(left), PROCESS_PROBE_BUDGET);
    }
}

/// 这一轮自动探活真正发出去几条（`[net] probe used=6/10`）。
///
/// 与 `probe budget exhausted` 的区别：即使没用尽也打一行，真机复测能直接
/// 看出「这一轮到底花了多少条」，不用数日志。
fn note_probe_used() {
    let left = PROCESS_PROBES_LEFT.load(std::sync::atomic::Ordering::Relaxed);
    crate::netlog::probe_used(PROCESS_PROBE_BUDGET.saturating_sub(left), PROCESS_PROBE_BUDGET);
}

/// 单测用：把全进程预算恢复成满额（`cargo test` 同进程跑多个用例）。
#[cfg(test)]
fn reset_process_probe_budget() {
    reset_probe_budget();
    for (sem, total) in [
        (general_sem(), PROBE_CONCURRENCY - PROBE_RESERVED_SLOTS),
        (reserved_sem(), PROBE_RESERVED_SLOTS),
    ] {
        if let Ok(permit) = sem.clone().try_acquire_many_owned(total as u32) {
            permit.forget();
            sem.add_permits(total);
        }
    }
}

/// 把全进程的探活预算恢复到满额（3.0.24：设置页「清空线路缓存并重探」用）。
///
/// 用户点这个按钮的场景就是「刚才哪条都不通」—— 那时 10 条预算多半已经花光，
/// 不恢复的话刚清完拒绝表也一条都探不出去（用户会以为按钮没生效）。
pub fn reset_probe_budget() {
    use std::sync::atomic::Ordering;
    PROCESS_PROBES_LEFT.store(PROCESS_PROBE_BUDGET, Ordering::Relaxed);
    PROBE_EXHAUSTED_LOGGED.store(false, Ordering::Relaxed);
}

/// 清掉发布页列表的内存缓存（3.0.24）：手动重探不该被 5 分钟 TTL 的旧列表拖住 ——
/// 上游换族很勤，旧列表往往就是「上一个已经被墙的族」。
pub fn clear_mirrors_cache() {
    if let Ok(mut cache) = MIRRORS_CACHE.write() {
        *cache = None;
    }
}

/// 这次探测没发出去（预算用尽 / 已经成功过不需要再问）时的占位结果。
fn exhausted_hit(tier: &'static str, origin: &str) -> Hit {
    Hit {
        tier,
        url: origin.to_owned(),
        ok: false,
        reachable: false,
        ms: 0,
        status: None,
        error: Some("探测预算已用尽（3.0.22：一次冷启动全进程 ≤8 条探活）".into()),
    }
}

/// 同 [`probe_hit`]，超时可调：硬错误后的紧急换线只给 4 秒，
/// 不能让一条被墙的镜像把首屏拖到 5 秒以上。
async fn probe_hit_with(tier: &'static str, raw: &str, timeout: Duration, gate: &ProbeGate) -> Hit {
    probe_hit_inner(tier, raw, timeout, gate, false).await
}

/// 强制重探专用（3.0.24）：**不看拒绝表**，探通就立刻清掉它的拒绝记录。
///
/// 为什么必须有这条路径：`probe_list` 早就会在「全部候选都在拒绝表里」时把候选原样退回去，
/// 但 `probe_hit_with` 第一件事就是查拒绝表 —— 退回的候选又被逐个秒拒，
/// 「强制放行」于是成了死代码，用户看到的仍然是「线路全部不可用」。
async fn probe_hit_forced(tier: &'static str, raw: &str, timeout: Duration, gate: &ProbeGate) -> Hit {
    probe_hit_inner(tier, raw, timeout, gate, true).await
}

async fn probe_hit_inner(
    tier: &'static str,
    raw: &str,
    timeout: Duration,
    gate: &ProbeGate,
    force: bool,
) -> Hit {
    let mut hit = Hit {
        tier,
        url: raw.to_owned(),
        ok: false,
        reachable: false,
        ms: 0,
        status: None,
        error: None,
    };
    let Some(origin) = crate::net::normalize_base(raw) else {
        hit.error = Some("线路必须是安全 HTTPS origin".into());
        return hit;
    };
    hit.url = origin.clone();
    let started = Instant::now();
    /* 拒绝表命中：连探活都不发（真机复测看 `[net] skip …` 这行）。
       `force`（全被拒时的强制重探）跳过这一步 —— 但那也要留一行，
       否则真机上看到一次「拒绝表里的线路真的发出去了」会以为是 bug。 */
    if let Some(age) = crate::line_health::blocked_age(&origin) {
        if !force {
            crate::netlog::skip_origin(&origin, "blocked", age);
            hit.error = Some("本地拒绝表：这条线路的 TLS 握手被断过，本轮跳过".into());
            return hit;
        }
        crate::netlog::skip_origin(&origin, "forced", age);
    }
    /* 3.0.14 真机结论：这类网络对 TLS 握手是**概率性**阻断 —— 同一域名同一条线路
       一次 curl 三分之一的尝试 TLS 能过（实测 3 次里 1 次 200）。探活只打一枪的话，
       一条其实能用的镜像会被判死，用户看到的就是「线路全部不可用」。
       所以探活在总预算内重试到成功（或预算用尽），不再单发一次定生死。
       3.0.21：重试次数受共用预算约束（见 [`ProbeGate`]），不再是无上限地 ×3。 */
    let attempts = if crate::line_health::ever_succeeded(&origin) { 3 } else { 2 };
    /* 3.0.22-c：从没成功过的 origin 如果是一次「黑洞超时」，再试只是把并发槽再占
       1.5 秒、把探测预算再吃掉一条 —— 直接判死，把槽让给下一个候选。
       快失败（refused / TLS RST，0.1–0.3s）仍然重试：这类网络对握手是概率性阻断。 */
    let retry_after_timeout = crate::line_health::ever_succeeded(&origin);
    /* 种子与 last-good 可以落保留槽；死族（从没成功过）同族一次只放 1 条。
       手动测速（自带预算的 gate）是用户显式点的：不受族闸门限制，也可以落保留槽。 */
    let reserved = !gate.shared() || tier == "seed" || tier.starts_with("last-good");
    let family = if !retry_after_timeout && gate.shared() {
        Some(family_of(&origin))
    } else {
        None
    };
    let deadline = started + timeout;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            hit.error.get_or_insert_with(|| format!("视频接口探测超时（{} 秒）", timeout.as_secs()));
            break;
        }
        let Some(_permit) = gate.slot(reserved, family.clone()).await else {
            hit.error.get_or_insert_with(|| "探测预算已用尽（3.0.22：一次冷启动全进程 ≤8 条探活）".into());
            break;
        };
        match tokio::time::timeout(
            remaining,
            crate::net::edge_probe(&origin, "GET", AUTO_PROBE_PATH, None, None),
        )
        .await
        {
            Ok(Ok(data)) => {
                hit.reachable = true;
                hit.status = Some(200);
                hit.ok = healthy_video_data(&data);
                if !hit.ok {
                    /* 上游停了边缘信封时，信封这条路会返回「接口已停用」；
                       虽然 net.rs 里已有自动直连兜底，探活这里再兜一层，避免因为
                       envelope/缓存状态差异把一条真能用的镜像判死。
                       3.0.22-c：这一发直连也要吃探活预算（以前它能绕过 deadline 挂到
                       客户端的默认超时，死族因此把槽占得更久）。 */
                    let direct_budget = crate::net::probe_budget_for(&origin);
                    match tokio::time::timeout(direct_budget, crate::net::probe_direct(&origin)).await {
                        Ok(Ok(true)) => {
                            hit.ok = true;
                        }
                        Ok(Ok(false)) => hit.error = Some("接口未返回有效视频列表数据".into()),
                        Ok(Err(error)) => hit.error = Some(error),
                        Err(_) => hit.error = Some("视频接口探测超时（探活预算）".into()),
                    }
                }
                break;
            }
            Ok(Err(error)) => {
                hit.error = Some(error);
                /* 只有链路层失败值得再试；403/401/业务错误重试没意义 */
                if crate::line_health::fault_kind(hit.error.as_deref().unwrap_or("")).is_none() {
                    break;
                }
                /* 刚被判死（写进拒绝表）的 origin 不必再试：这一轮它已经不可能通了，
                   再试只是多刷一条 cmd=probe。 */
                if crate::line_health::blocked(&origin) {
                    break;
                }
            }
            Err(_) => {
                hit.error = Some(format!("视频接口探测超时（{} 秒）", timeout.as_secs()));
                if !retry_after_timeout {
                    break;
                }
            }
        }
        if attempt >= attempts {
            break;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    hit.ms = started.elapsed().as_millis() as u64;
    if hit.ok {
        /* 3.0.22 A5：探活通过的地址登记成「可用候选」——内置种子不在发布页清单里，
           以前会被 `net::apply_base` 的允许清单挡掉（探通了也用不上）。 */
        remember_verified(&origin);
        /* 3.0.24：强制重探探通 = 拒绝表判错了，立刻把记录删掉（不再等 TTL）。
           正常探活不走这里（它本来就只在「没被拒」的候选上跑）。 */
        if force {
            crate::line_health::clear_deny(&origin);
        }
    }
    hit
}

/// Manual checks retain their JSON API and never change trust or active line.
///
/// 手动测速是用户显式点的，不受 `PROBE_BUDGET` 限制；但并发仍走同一个闸门
/// （个位数），免得一次手动测速把连接池塞满、把首屏挤在后面。
pub async fn probe(urls: Vec<String>) -> Value {
    let mut out = Vec::new();
    let gate = ProbeGate::new(MIRROR_MAX);
    for chunk in urls[..urls.len().min(MIRROR_MAX)].chunks(PROBE_CONCURRENCY) {
        let mut handles = Vec::new();
        for origin in chunk {
            let origin = origin.clone();
            let gate = gate.clone();
            handles.push(tokio::spawn(async move {
                probe_hit_with("mirror", &origin, AUTO_PROBE_TIMEOUT, &gate).await
            }));
        }
        for handle in handles {
            if let Ok(hit) = handle.await {
                out.push(hit.json());
            }
        }
    }
    json!(out)
}

/// 拒绝表命中的 origin 不再先撞（3.0.21 A 节）。
///
/// 但**全被判死时退回原列表**：本地拒绝表是「别白等」的优化，不是「什么都不能试」的
/// 判决。全部候选都在表里时仍然探一轮，总比直接告诉用户「线路全部不可用」好。
fn probe_list(candidates: Vec<String>) -> Vec<String> {
    let skipped: Vec<(String, u64)> = candidates
        .iter()
        .filter_map(|origin| crate::line_health::blocked_age(origin).map(|age| (origin.clone(), age)))
        .collect();
    if skipped.len() >= candidates.len() {
        return candidates;
    }
    for (origin, age) in skipped {
        crate::netlog::skip_origin(&origin, "blocked", age);
    }
    candidates
        .into_iter()
        .filter(|origin| crate::line_health::blocked_age(origin).is_none())
        .collect()
}

/// 这一轮**所有**候选都在拒绝表里（3.0.24 改法二的触发条件）。
///
/// 空列表不算：一条候选都没有时是「没得探」，不是「全被拒」，强制重探也无事可做。
fn all_candidates_denied(considered: &[String]) -> bool {
    !considered.is_empty() && considered.iter().all(|origin| crate::line_health::blocked(origin))
}

/// 全被拒时强制重探一轮（3.0.24 改法二）。
///
/// 触发场景就是用户报的那个死锁：`refused` 一次就把两个可用族都写进拒绝表，
/// 之后每个候选都被 `probe_hit_with` 秒拒，任何换线路径都只能返回 `all-down`。
///
/// 约束（与需求一致）：
///   * 总量 ≤ [`FORCED_REPROBE_MAX`]（8），并发仍 ≤ [`PROBE_CONCURRENCY`]（4，全局信号量）；
///   * 绕过拒绝表（[`probe_hit_forced`]），但**不授予任何凭据信任**，只登记「可用候选」；
///   * 探到能通的立刻 `clear_deny`（[`probe_hit_forced`] 内部做），调用方拿到 base 就能切过去；
///   * 打一行 `[net] forced re-probe n=<count> reason=all-denied`（真机复测就看它）。
///
/// 候选保序去重（调用方给的顺序 = 优先级：last-good / 镜像 / 种子 / 主域）。
async fn forced_reprobe(candidates: Vec<(String, &'static str)>) -> Vec<Hit> {
    let list = forced_reprobe_plan(candidates);
    if list.is_empty() {
        return Vec::new();
    }
    crate::netlog::forced_reprobe(list.len());
    /* 单测注入：离线套件里没有真网络，「全被拒 → 强制重探 → 选中 + 清记录」这条链路
       只能靠它跑通（真机路径永远走不到这儿）。 */
    #[cfg(test)]
    if let Some(stub) = FORCED_PROBE_STUB
        .read()
        .ok()
        .and_then(|stub| stub.as_ref().cloned())
    {
        return list
            .into_iter()
            .map(|(origin, tier)| {
                let ok_ms = stub
                    .iter()
                    .find(|(host, _)| *host == origin)
                    .map(|(_, ms)| *ms);
                let mut hit = Hit {
                    tier,
                    url: origin.clone(),
                    ok: ok_ms.is_some(),
                    reachable: true,
                    ms: ok_ms.unwrap_or(60),
                    status: Some(200),
                    error: None,
                };
                if hit.ok {
                    remember_verified(&origin);
                    crate::line_health::clear_deny(&origin);
                } else {
                    hit.error = Some("stub: 这条不通".into());
                }
                hit
            })
            .collect();
    }
    /* 自带预算的闸门：走到这一步时全进程的探活配额多半已经花光，
       借 `ProbeGate::process()` 会一条都拿不到（那就等于没强制）。 */
    let gate = ProbeGate::new(FORCED_REPROBE_MAX);
    let mut set = tokio::task::JoinSet::new();
    for (origin, tier) in list {
        let gate = gate.clone();
        set.spawn(async move { probe_hit_forced(tier, &origin, FORCED_REPROBE_TIMEOUT, &gate).await });
    }
    let mut hits = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(hit) = joined {
            hits.push(hit);
        }
    }
    hits
}

/// 强制重探的候选规划（纯函数，可单测）：按优先级去重、截到 [`FORCED_REPROBE_MAX`] 条。
fn forced_reprobe_plan(candidates: Vec<(String, &'static str)>) -> Vec<(String, &'static str)> {
    let mut seen = HashSet::new();
    let mut list: Vec<(String, &'static str)> = Vec::new();
    for (origin, tier) in candidates {
        let Some(origin) = crate::net::normalize_base(&origin) else { continue };
        if !seen.insert(origin.clone()) {
            continue;
        }
        list.push((origin, tier));
        if list.len() >= FORCED_REPROBE_MAX {
            break;
        }
    }
    list
}

/// 单测注入（3.0.24）：强制重探时「假装这些 origin 是通的（毫秒数）」，`None` = 用真网络。
#[cfg(test)]
static FORCED_PROBE_STUB: RwLock<Option<Vec<(String, u64)>>> = RwLock::new(None);

#[cfg(test)]
fn set_forced_probe_stub(stub: &[(String, u64)]) {
    let mut slot = FORCED_PROBE_STUB.write().unwrap_or_else(|error| error.into_inner());
    *slot = Some(stub.to_vec());
}

#[cfg(test)]
fn clear_forced_probe_stub() {
    let mut slot = FORCED_PROBE_STUB.write().unwrap_or_else(|error| error.into_inner());
    *slot = None;
}

/// 把 (origin, tier) 列表里的 origin 收成「这一轮考虑过的候选」，供 [`all_candidates_denied`] 用。
fn considered_origins(items: &[(String, &'static str)]) -> Vec<String> {
    items.iter().map(|(origin, _)| origin.clone()).collect()
}

/// 追加候选到「考虑过」列表（保序去重）。只服务于 [`all_candidates_denied`] 的判定：
/// 同一个 origin 在镜像/种子两处都出现时不该被算两次。
fn consider(considered: &mut Vec<(String, &'static str)>, items: impl IntoIterator<Item = (String, &'static str)>) {
    for (origin, tier) in items {
        if !considered.iter().any(|(known, _)| known == &origin) {
            considered.push((origin, tier));
        }
    }
}

/// 域名族 = 主机名最后两段：`thu.aqkmowihz.cc` / `pku.aqkmowihz.cc` 同族 `aqkmowihz.cc`，
/// `huangguoai.com` 自己一族。上游按族换域名（一次换一整族随机子域），
/// 所以「族」才是可用的判死单位。
fn family_of(origin: &str) -> String {
    let host = crate::netlog::host_of_str(origin);
    let parts: Vec<&str> = host.split('.').filter(|part| !part.is_empty()).collect();
    if parts.len() <= 2 {
        return host;
    }
    parts[parts.len() - 2..].join(".")
}

/// 候选按「每族 ≤ [`PROBE_PER_FAMILY`] 条」封顶，超出的丢掉（保序，先到先得）。
///
/// 3.0.22-b：单一死族曾把 8 条预算一次吃光，可用族一条都没探到（见 `PROBE_PER_FAMILY`）。
/// 被砍掉的族打一行 `[net] probe family=… keep=2 drop=6`，真机上能直接看出是哪一族在吃预算。
fn cap_per_family(candidates: Vec<String>) -> Vec<String> {
    cap_per_family_pairs(candidates.into_iter().map(|origin| (origin, ())).collect())
        .into_iter()
        .map(|(origin, ())| origin)
        .collect()
}

/// 带 tier 的版本（换线那条路径的候选是 `(origin, tier)`）。
fn cap_per_family_pairs<T>(items: Vec<(String, T)>) -> Vec<(String, T)> {
    let mut kept: Vec<(String, T)> = Vec::with_capacity(items.len());
    let mut per_family: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut dropped: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (origin, tier) in items {
        let family = family_of(&origin);
        let used = per_family.entry(family.clone()).or_insert(0);
        if *used >= PROBE_PER_FAMILY {
            *dropped.entry(family).or_insert(0) += 1;
            continue;
        }
        *used += 1;
        kept.push((origin, tier));
    }
    for (family, count) in dropped {
        crate::netlog::probe_family_capped(&family, PROBE_PER_FAMILY, count);
    }
    kept
}

/// A display recommendation is not proof of publication. Candidates are built
/// exclusively from the published items; the .ai landing page is never automatic.
fn auto_candidates(items: &[Value], current: &str, trusted: impl Fn(&str) -> bool) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    /* 3.0.22-b：这里就要按「族」节流 —— 只在最后截到 `AUTO_MIRROR_MAX` 条的话，
       一个死族的 10 个随机子域会把名额占满，别的族连候选都进不来。 */
    let mut per_family: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let current = crate::net::normalize_base(current);
    let published: Vec<_> = items
        .iter()
        .filter_map(|item| item.get("url").and_then(Value::as_str))
        .filter_map(crate::net::normalize_base)
        .filter(|origin| !is_fixed(origin) && trusted(origin))
        .collect();
    // Preserve an actually published current line as a candidate, even with a
    // large published list. A line restored only from disk never qualifies.
    if let Some(origin) = current.filter(|origin| published.contains(origin)) {
        seen.insert(origin.clone());
        candidates.push(origin);
    }
    for origin in published {
        if candidates.len() >= AUTO_MIRROR_MAX {
            break;
        }
        if !seen.insert(origin.clone()) {
            continue;
        }
        let used = per_family.entry(family_of(&origin)).or_insert(0);
        if *used >= PROBE_PER_FAMILY {
            continue;
        }
        *used += 1;
        candidates.push(origin);
    }
    candidates
}

fn pick_from_hits(hits: &[Hit]) -> Value {
    /* 自定义线路只在「别的线路都不通」时才算赢家：它可能有自己的登录体系，
       自动切过去会清会话（见 api::line_auto 的 rebase 规则），交给用户手动选更稳。
       内置种子排在有发布页背书的镜像之后、自定义线路之前。
       `(tier=="custom", tier=="seed", ms)` 让非自定义线路永远排在前面，同 tier 内仍按延迟取最快。 */
    let winner = hits
        .iter()
        .filter(|hit| hit.ok)
        .min_by_key(|hit| (hit.tier == "custom", hit.tier == "seed", hit.tier == "last-good-stale", hit.ms));
    let candidates: Vec<_> = hits.iter().map(Hit::json).collect();
    match winner {
        Some(hit) => json!({ "base": hit.url, "tier": hit.tier, "ms": hit.ms,
            "reason": match hit.tier { "main" => "main-ok", "custom" => "custom-ok", "seed" => "seed-ok", _ => "mirror-ok" }, "candidates": candidates }),
        None => {
            json!({ "base": "", "tier": "none", "ms": 0, "reason": "all-down", "candidates": candidates })
        }
    }
}

/// 用户显式保存的自定义线路（设置页「自定义线路」→ `line_custom_set`）。
///
/// 它不是发布页出来的，`is_trusted_mirror` 永远为 false，所以以前**压根不参与探活**：
/// 主站和发布页镜像同时不通时，哪怕自定义镜像明明可用，也会被判成 all-down、
/// 弹「线路全部不可用」（v3.0.5 报告第五节）。这里只把它加进**探活候选**
/// （tier = "custom"），不授予任何凭据信任 —— 凭据信任仍只看
/// `net::trusted_auth_origin`。
fn custom_candidate(current: &str) -> Option<String> {
    if !crate::net::is_custom_line() {
        return None;
    }
    let origin = crate::net::normalize_base(current)?;
    if is_fixed(&origin) {
        return None;
    }
    Some(origin)
}

/// Prefer the real main API when it responds promptly; otherwise fetch cached
/// mirrors concurrently and settle shortly after the first healthy mirror.
///
/// 3.0.25 口径（用户反馈「线路识别怎么这么慢」）：**整轮选线有总预算**，不再是一段段叠加。
/// 旧链路最坏情况 = last-good 串行探 2.5s → 发布页最多 12s（`PAGE_TIMEOUT`）
/// → 镜像探活 8s（`AUTO_PROBE_TIMEOUT`），冷启动能到二十秒，首屏一直停在骨架。
/// 现在：
///   ① 24h 内成功过的线路**直接采纳**，0 条探针、≤100ms；
///   ② 没有可用 last_good 时：主域 / 自定义 / 内置种子**立刻并发**探（不等发布页）；
///   ③ 发布页最多额外等 [`LISTING_WAIT`]，拿到就再补一批镜像候选（同一轮去重）；
///   ④ 到 [`PICK_BUDGET`] 一定出结果，一条能通的就在 `SETTLE_GRACE` 后收工。
pub async fn auto_pick() -> Value {
    let started = tokio::time::Instant::now();
    let current = crate::net::base();
    let usable = |origin: &str| {
        !is_fixed(origin)
            && !crate::line_health::blacklisted(origin)
            && !crate::line_health::blocked(origin)
    };
    /* ① 上次成功过的线路就是首选 —— **直接采纳，一条探针都不发**。
       旧实现只认「last_good 与当前 base 是同一条」，否则先串行探它 2.5s（`LAST_GOOD_PROBE`），
       探不通再从头走完整流程；这段白等就是「识别线路很慢」的第一来源。
       last_good 真死了也不至于卡住：首屏第一个请求会快速失败并走 `line_failover`
       （7s 预算、换线），代价远小于「每次冷启动都白等一轮」。 */
    if let Some(last) = crate::line_health::last_good_info().filter(|last| last.fresh()) {
        if usable(&last.origin) {
            let reason = if last.origin == current { "last-good-keep" } else { "last-good-adopt" };
            crate::netlog::pick_done(
                &crate::netlog::host_of_str(&last.origin),
                started.elapsed().as_millis(),
                0,
                reason,
            );
            return json!({
                "base": last.origin, "tier": "last-good", "ms": 0,
                "reason": reason, "candidates": [],
            });
        }
    }
    let gate = ProbeGate::process();
    /* 主域在拒绝表里就**一个请求都不发**：以前这里要白等 4.5 秒再灌几十条探活。 */
    let main_handle = match crate::line_health::blocked_age(FIXED[0].1) {
        Some(age) => {
            crate::netlog::skip_origin(FIXED[0].1, "blocked", age);
            tokio::spawn(async move { exhausted_hit("main", FIXED[0].1) })
        }
        None => {
            let gate = gate.clone();
            let origin = FIXED[0].1.to_string();
            tokio::spawn(async move { probe_logged("main", origin, PICK_BUDGET, &gate).await })
        }
    };
    let mirrors_handle = tokio::spawn(mirrors_cached());
    auto_pick_full(main_handle, mirrors_handle, Vec::new(), gate, started).await
}

/// 自动选线专用的探活包装：多发一行 `[net] pick probe host=<h> ms=<n> ok|err`。
///
/// 只走自动选线（手动测速 / 紧急换线不打这行，免得 `adb logcat -s hguox-net` 被刷屏）——
/// 用户报「识别慢」时，这一行就是「到底哪条候选、等了多久、通不通」的现场。
async fn probe_logged(
    tier: &'static str,
    origin: String,
    budget: Duration,
    gate: &ProbeGate,
) -> Hit {
    let started = tokio::time::Instant::now();
    let hit = probe_hit_with(tier, &origin, budget, gate).await;
    crate::netlog::pick_probe(
        &crate::netlog::host_of_str(&origin),
        started.elapsed().as_millis(),
        hit.ok,
    );
    hit
}

async fn auto_pick_full(
    main_handle: tokio::task::JoinHandle<Hit>,
    mirrors_handle: tokio::task::JoinHandle<Result<Value, String>>,
    mut hits: Vec<Hit>,
    gate: ProbeGate,
    started: tokio::time::Instant,
) -> Value {
    let deadline = started + PICK_BUDGET;
    /* 3.0.24：这一轮**考虑过的候选**（按优先级：last-good → 自定义 → 种子 → 发布页镜像 → 主域）。
       只用于最后判断「是不是全都被拒了，该强制重探一轮」。 */
    let mut considered: Vec<(String, &'static str)> = Vec::new();
    let mut set = tokio::task::JoinSet::new();
    let mut probes = 1usize; /* 主域那一条已经在 auto_pick 里发出去了 */

    /* 24h 内的 last-good：走到这里说明它被拒绝表挡住了（否则 auto_pick 已经直接采纳）。
       它至少真通过一次，强制重探必须放在第一顺位。 */
    if let Some(last) = crate::line_health::last_good_info().filter(|last| last.fresh()) {
        if !is_fixed(&last.origin) {
            consider(&mut considered, [(last.origin, "last-good")]);
        }
    }
    set.spawn(async move { main_handle.await.ok() });

    /* 自定义线路永远先探：发布页列表拿不到时它照样要参与，
       否则「镜像列表抓不到 + 主站不通」会直接把用户的可用自定义线路判死。 */
    if let Some(origin) = custom_candidate(&crate::net::base()) {
        consider(&mut considered, [(origin.clone(), "custom")]);
        let gate = gate.clone();
        probes += 1;
        set.spawn(async move { Some(probe_logged("custom", origin, PICK_BUDGET, &gate).await) });
    }
    /* 内置种子：**先只发「每族一条」的前 [`SEED_WARM_MAX`] 条**，不等发布页。
       以前发布页一慢，连种子都还没探，整轮就在等一个可能 12s 才回来的请求；
       但一次把 8 条种子全发出去会把全进程 10 条探活预算吃光（发布页镜像一条都轮不上），
       所以这里的种子只当「发布页没回来时的先头部队」，剩下的等发布页失败/超时再补。 */
    let seeds = cap_per_family(probe_list(
        SEED_MIRRORS.iter().map(|origin| origin.to_string()).collect(),
    ));
    let mut seed_families: HashSet<String> = HashSet::new();
    let mut warm_seeds: Vec<String> = Vec::new();
    let mut late_seeds: Vec<String> = Vec::new();
    for origin in seeds {
        if warm_seeds.len() < SEED_WARM_MAX && seed_families.insert(family_of(&origin)) {
            warm_seeds.push(origin);
        } else {
            late_seeds.push(origin);
        }
    }
    consider(&mut considered, warm_seeds.iter().map(|origin| (origin.clone(), "seed")));
    probes += warm_seeds.len();
    crate::netlog::pick_start(probes);
    for origin in warm_seeds {
        let gate = gate.clone();
        set.spawn(async move { Some(probe_logged("seed", origin, PICK_BUDGET, &gate).await) });
    }

    /* ③ 发布页：**有界等待**，不再 `await` 到底。它是冷启动唯一能拿到「当前族」镜像的来源，
       但一页预算 12s、离线时 13s —— 串在探活前面就是「线路识别慢」的全部来源。
       等不到就用已经发出的主域/种子；镜像留给失败后的 `line_failover`（那条路径会重新抓）。 */
    let listing = match tokio::time::timeout(LISTING_WAIT, mirrors_handle).await {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => Err(format!("获取镜像列表失败: {err}")),
        Err(_) => Err(format!(
            "发布页超过 {}ms，本轮只用主域/自定义/种子",
            LISTING_WAIT.as_millis()
        )),
    };

    if let Ok(listing) = &listing {
        let items = listing
            .get("items")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        // 落盘兜底的列表不是发布页说的：只当探活候选，不授予凭据信任。
        let stale = listing.get("stale").and_then(Value::as_bool) == Some(true);
        let cached: HashSet<String> = if stale {
            items
                .iter()
                .filter_map(|item| item.get("url").and_then(Value::as_str).map(str::to_owned))
                .collect()
        } else {
            HashSet::new()
        };
        let candidates = auto_candidates(items, &crate::net::base(), |origin| {
            is_trusted_mirror(origin) || cached.contains(origin)
        });
        /* 3.0.21：拒绝表里的镜像不再先撞（全都命中时退回原列表，见 probe_list）。
           3.0.22-b：再按「每族 ≤2 条」封顶 —— 单一死族的 8 个随机子域不能把预算吃光。
           3.0.25：**同一轮已经探过的 origin 不再发第二遍**（种子和发布页列表经常重叠）。 */
        let candidates = cap_per_family(probe_list(candidates))
            .into_iter()
            .filter(|origin| !considered.iter().any(|(known, _)| known == origin))
            .collect::<Vec<_>>();
        consider(&mut considered, candidates.iter().map(|origin| (origin.clone(), "mirror")));
        probes += candidates.len();
        for origin in candidates {
            let gate = gate.clone();
            set.spawn(async move { Some(probe_logged("mirror", origin, PICK_BUDGET, &gate).await) });
        }
    }
    /* 发布页没回来（超时/抓不到）：种子的剩余族现在补上 —— 这时它们就是唯一候选了。 */
    if !matches!(&listing, Ok(_)) {
        consider(&mut considered, late_seeds.iter().map(|origin| (origin.clone(), "seed")));
        probes += late_seeds.len();
        for origin in late_seeds {
            let gate = gate.clone();
            set.spawn(async move { Some(probe_logged("seed", origin, PICK_BUDGET, &gate).await) });
        }
    }
    /* 主域排最后：被墙网络里它最可能是死的，强制重探时先把名额给镜像和种子。 */
    consider(&mut considered, [(FIXED[0].1.to_string(), "main")]);

    /* ④ 收：最多到 deadline；探到第一条能通后再给 `SETTLE_GRACE`，够选最快的那条。 */
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let until = match settle_deadline {
            Some(settle) => settle.min(deadline),
            None => deadline,
        };
        let next = tokio::select! {
            res = set.join_next() => res,
            _ = tokio::time::sleep_until(until) => None,
        };
        let Some(joined) = next else {
            break;
        };
        if let Ok(Some(hit)) = joined {
            let ok = hit.ok;
            hits.push(hit);
            if ok && settle_deadline.is_none() {
                settle_deadline = Some(tokio::time::Instant::now() + SETTLE_GRACE);
            }
        }
    }
    set.abort_all();

    /* 真机取证：这一轮自动选线实际发了几条探活（`[net] probe used=6/10`）。 */
    note_probe_used();

    let mut result = pick_from_hits(&hits);
    /* 3.0.24 改法二：一条都没通，而且**所有候选都在拒绝表里** —— 这不是「网络真的全挂了」，
       而是拒绝表把候选清空了。此时不返回 all-down，强制重探一轮（≤8 条、并发 ≤4），
       探通一条就切过去（它的拒绝记录在 `probe_hit_forced` 里已被删掉）。
       3.0.25：预算不够（正常那一轮已经用掉 2.5s）就跳过，别让一次点击白等 7 秒。 */
    if result["reason"] == "all-down" && all_candidates_denied(&considered_origins(&considered)) {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left >= FORCED_REPROBE_MIN {
            let forced = forced_reprobe(considered).await;
            let rescued = forced.iter().any(|hit| hit.ok);
            hits.extend(forced);
            result = pick_from_hits(&hits);
            result["forced_reprobe"] = json!(rescued);
        } else {
            crate::netlog::forced_reprobe_skipped(left.as_millis());
        }
    }
    if let Err(error) = listing {
        result["mirror_error"] = json!(error);
    }
    /* 并发兜底：如果本轮探活期间，另一路（如 failover 或业务请求）已经探通并写下了
       本进程可信的 last_good，直接采纳它，不要再返回 all-down 让首屏继续空等。 */
    if result["reason"] == "all-down" {
        if let Some(last) = crate::line_health::last_good_info().filter(|last| last.fresh()) {
            if !is_fixed(&last.origin)
                && !crate::line_health::blacklisted(&last.origin)
                && !crate::line_health::blocked(&last.origin)
                && crate::line_health::succeeded_in_session(&last.origin)
            {
                remember_verified(&last.origin);
                result = json!({
                    "base": last.origin, "tier": "last-good", "ms": 0,
                    "reason": "last-good-session", "candidates": result["candidates"],
                });
            }
        }
    }
    let reason = result
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("all-down")
        .to_owned();
    let host = result
        .get("base")
        .and_then(Value::as_str)
        .map(crate::netlog::host_of_str)
        .unwrap_or_else(|| "-".to_string());
    crate::netlog::pick_done(&host, started.elapsed().as_millis(), probes, &reason);
    result
}

/// 紧急换线：网络层硬错误（TLS 被阻断 / 连接重置 / DNS 污染）时，立刻在
/// 「磁盘缓存的镜像 + 内置种子」里找一条真能用的，第一个成功的就算数。
///
/// 故意**不抓发布页**：发布页一次要 2–12 秒（还可能同样被墙），首屏等不起。
/// 候选顺序：上次可用（磁盘 line-health.json）→ 发布页缓存 → 内置种子；
/// 黑名单里的（刚失败过）与 `exclude` 本身直接跳过。
/// 并发探一批候选，第一个真的能用的就返回（其余立刻取消）。
async fn race_candidates(
    candidates: Vec<(String, &'static str)>,
    budget: Duration,
    gate: &ProbeGate,
) -> (Option<Hit>, Vec<Hit>) {
    let mut set = tokio::task::JoinSet::new();
    for (origin, tier) in candidates {
        let gate = gate.clone();
        set.spawn(async move { probe_hit_with(tier, &origin, budget, &gate).await });
    }
    let mut hits: Vec<Hit> = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(hit) = joined {
            let ok = hit.ok;
            hits.push(hit);
            if ok {
                set.abort_all();
                let winner = hits.last().cloned();
                return (winner, hits);
            }
        }
    }
    (None, hits)
}

/// 多排除版本：首屏自动重试时每次要换到「还没试过的」那一条（3.0.20），
/// 单靠 exclude 当前线路不够 —— 上一轮换到 A 失败了，这一轮得把 A 也排除。
pub async fn failover_excluding(excludes: &[String]) -> Value {
    /* 4s → 7s：概率性 TLS 阻断下，4 秒常常连一次成功握手都赶不上 */
    const FAILOVER_PROBE: Duration = Duration::from_secs(7);
    const FAILOVER_MAX: usize = 8;

    /* 发布页在后台先抓起来 —— 真机上它常常是唯一还能拿到「当前族」的来源，
       和第一阶段的探活并行，省掉 5~10 秒。 */
    let published = tokio::spawn(async { mirrors().await });
    let gate = ProbeGate::process();
    let mut excluded: HashSet<String> = HashSet::new();
    for raw in excludes {
        /* 3.0.22：前端传的是 `hostOf()` 出来的**裸主机名**（`thu.x.cc`），
           `normalize_base` 只认带 https:// 的完整 origin —— 以前这里对裸主机名一律
           返回 None，于是「每次换一条没试过的候选」其实从没生效过：换线还是会
           挑回刚失败的那条，白白多烧探测预算。这里补一次补全。 */
        let candidate = raw.trim();
        let normalized = crate::net::normalize_base(candidate)
            .or_else(|| crate::net::normalize_base(&format!("https://{candidate}")));
        if let Some(origin) = normalized {
            excluded.insert(origin);
        }
    }
    let mut seen = excluded.clone();
    let mut candidates: Vec<(String, &'static str)> = Vec::new();
    let mut hits: Vec<Hit> = Vec::new();

    /* 3.0.20：24h 内成功过的线路先单独敲一次（2.5 秒）。被墙网络里换线最理想的结果
       就是「回到上次那条通的」，而它通常一次握手就有答复；打不通再并发探一批，
       免得一条死线路先把首屏的 7 秒预算吃掉。
       如果这条线路在**本进程内**已经刚刚探通/请求成功过且不在排除列表，直接采纳（0 探活），
       避免被已耗光的进程级探活预算卡死。 */
    if let Some(last) = crate::line_health::last_good_info().filter(|last| last.fresh()) {
        if !excluded.contains(&last.origin)
            && !is_fixed(&last.origin)
            && !crate::line_health::blacklisted(&last.origin)
            && !crate::line_health::blocked(&last.origin)
        {
            if crate::line_health::succeeded_in_session(&last.origin) {
                remember_verified(&last.origin);
                return json!({
                    "base": last.origin, "tier": "failover", "ms": 0,
                    "reason": "failover-last-good", "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
                });
            }
            let last_gate = if gate.left_of() == 0 { ProbeGate::new(1) } else { gate.clone() };
            let hit = probe_hit_with("last-good", &last.origin, LAST_GOOD_PROBE, &last_gate).await;
            if hit.ok {
                hits.push(hit);
                crate::line_health::record_probe(hits.iter().map(Hit::json).collect());
                let hit = hits.last().cloned().unwrap_or_else(|| unreachable!());
                return json!({
                    "base": hit.url, "tier": "failover", "ms": hit.ms,
                    "reason": "failover-last-good", "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
                });
            }
            hits.push(hit);
        }
    }

    let push = |raw: String, tier: &'static str, candidates: &mut Vec<(String, &'static str)>, seen: &mut HashSet<String>| {
        let Some(origin) = crate::net::normalize_base(&raw) else { return };
        if is_fixed(&origin) || crate::line_health::blacklisted(&origin) || !seen.insert(origin.clone()) {
            return;
        }
        candidates.push((origin, tier));
    };

    if let Some(good) = crate::line_health::last_good() {
        push(good, "last-good", &mut candidates, &mut seen);
    }
    if let Some(listing) = load_mirrors_cache() {
        for item in listing.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
            /* 3.0.22-b：这里**不能**按条数提前截断 —— 同族的随机子域会先把 8 个名额占满，
               真正能用的别的族连候选都进不来（b3 那轮就是这样卡死的）。
               先收齐、再按族封顶、最后才截到 FAILOVER_MAX。 */
            if let Some(url) = item.get("url").and_then(Value::as_str) {
                push(url.to_string(), "mirror", &mut candidates, &mut seen);
            }
        }
    }
    for origin in SEED_MIRRORS {
        push(origin.to_string(), "seed", &mut candidates, &mut seen);
    }
    let candidates: Vec<(String, &'static str)> = cap_per_family_pairs(candidates)
        .into_iter()
        .take(FAILOVER_MAX)
        .collect();

    let race_gate = if gate.left_of() == 0 { ProbeGate::new(4) } else { gate.clone() };
    let (winner, raced) = race_candidates(candidates.clone(), FAILOVER_PROBE, &race_gate).await;
    hits.extend(raced);
    if let Some(hit) = winner {
        crate::line_health::record_probe(hits.iter().map(Hit::json).collect());
        return json!({
            "base": hit.url, "tier": "failover", "ms": hit.ms,
            "reason": "failover-ok", "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
        });
    }

    /* 3.0.24 改法二：第一阶段候选**全部**在拒绝表里 —— 上面那次 race 其实一条请求都没发
       （每个候选都被 `probe_hit_with` 秒拒）。先去强制重探一轮，再考虑抓发布页（2–12 秒）。
       这就是用户报的死锁：`refused` 一次把两个可用族都写进表，之后永远只能 all-down。 */
    let mut forced_done = false;
    if all_candidates_denied(&considered_origins(&candidates)) {
        let forced = forced_reprobe(candidates.clone()).await;
        forced_done = true;
        let rescued = forced.iter().any(|hit| hit.ok);
        hits.extend(forced);
        if rescued {
            crate::line_health::record_probe(hits.iter().map(Hit::json).collect());
            let picked = pick_from_hits(&hits);
            return json!({
                "base": picked["base"].clone(), "tier": "failover", "ms": picked["ms"].clone(),
                "reason": "failover-forced", "forced_reprobe": true,
                "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
            });
        }
    }

    /* 第二阶段：磁盘缓存 + 内置种子全挂 → 抓一次发布页再试。
       真机教训：上游换族很勤（这次实测发布页已经给出 wsaditmwl.cc，而种子还是上一族），
       只靠内置种子必然追不上。这里多花几秒，但换来「被墙网络里还有路可走」。 */
    /* 这里必须强制重抓发布页：mirrors_cached() 在 TTL 内会直接回旧列表，
       而旧列表正是「上一个族」，全都被墙 —— 真机上就是这个原因导致
       failover 明明有可用镜像却报「全部不可用」。 */
    if let Ok(Ok(listing)) = published.await {
        let items = listing.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let mut fresh: Vec<(String, &'static str)> = Vec::new();
        for item in items {
            if let Some(url) = item.get("url").and_then(Value::as_str) {
                push(url.to_string(), "published", &mut fresh, &mut seen);
            }
        }
        /* 同样：先收齐再按族封顶（同一族 8 个随机子域不许占满名额）。 */
        let fresh: Vec<(String, &'static str)> = cap_per_family_pairs(fresh)
            .into_iter()
            .take(FAILOVER_MAX)
            .collect();
        let fresh_gate = if gate.left_of() == 0 { ProbeGate::new(4) } else { gate.clone() };
        let (winner, more) = race_candidates(fresh.clone(), FAILOVER_PROBE, &fresh_gate).await;
        hits.extend(more);
        if let Some(hit) = winner {
            crate::line_health::record_probe(hits.iter().map(Hit::json).collect());
            return json!({
                "base": hit.url, "tier": "failover", "ms": hit.ms,
                "reason": "failover-published", "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
            });
        }
        /* 新族也已经被拒绝表写死：同样强制放行一轮。整通调用最多一轮
           （`forced_done`），免得一次换线把 8+8 条全烧在一个明显不通的网络里。 */
        if !forced_done && all_candidates_denied(&considered_origins(&fresh)) {
            let forced = forced_reprobe(fresh.clone()).await;
            forced_done = true;
            let rescued = forced.iter().any(|hit| hit.ok);
            hits.extend(forced);
            if rescued {
                crate::line_health::record_probe(hits.iter().map(Hit::json).collect());
                let picked = pick_from_hits(&hits);
                return json!({
                    "base": picked["base"].clone(), "tier": "failover", "ms": picked["ms"].clone(),
                    "reason": "failover-forced", "forced_reprobe": true,
                    "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
                });
            }
        }
    }

    crate::line_health::record_probe(hits.iter().map(Hit::json).collect());
    json!({
        "base": "", "tier": "none", "ms": 0, "reason": "all-down", "forced_reprobe": forced_done,
        "candidates": hits.iter().map(Hit::json).collect::<Vec<_>>(),
    })
}

pub async fn try_main() -> Value {
    let hit = probe_hit("main", FIXED[0].1).await;
    let mut result = hit.json();
    result["base"] = json!(hit.url);
    result
}

pub async fn health() -> Value {
    let hit = probe_hit("current", &crate::net::base()).await;
    let mut result = hit.json();
    result["base"] = json!(hit.url);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /* 3.0.22-b：域名族 = 主机名最后两段（上游按族换域名，族才是判死单位）。 */
    #[test]
    fn family_is_the_last_two_labels() {
        assert_eq!(family_of("https://thu.aqkmowihz.cc"), "aqkmowihz.cc");
        assert_eq!(family_of("https://zju.wsaditmwl.cc/api/videos"), "wsaditmwl.cc");
        assert_eq!(family_of("https://huangguoai.com"), "huangguoai.com");
    }

    /* 3.0.22-b 真机事故：发布页推的 `*.qxeylvrkf.cc` 有 8 个随机子域且整族不可用，
       8 条探测预算被它一次吃光，能用的 `*.wsaditmwl.cc` 一条都没被探到
       （不清数据的冷启从 1.577s 退化到 8.03 / 17.41s，第三轮直接没内容）。 */
    #[test]
    fn family_cap_leaves_room_for_a_working_family() {
        let mut candidates: Vec<String> = [
            "thu", "pku", "zju", "nju", "fdu", "sysu", "sjtu", "xmu",
        ]
        .iter()
        .map(|host| format!("https://{host}.qxeylvrkf.cc"))
        .collect();
        candidates.push("https://thu.wsaditmwl.cc".into());
        candidates.push("https://pku.wsaditmwl.cc".into());
        candidates.push("https://zju.wsaditmwl.cc".into());

        let kept = cap_per_family(candidates);

        assert_eq!(
            kept.iter().filter(|origin| origin.ends_with("qxeylvrkf.cc")).count(),
            PROBE_PER_FAMILY,
            "死族最多只花 PROBE_PER_FAMILY 条"
        );
        assert!(
            kept.iter().any(|origin| origin.ends_with("thu.wsaditmwl.cc")),
            "可用族必须留在候选里（这正是旧实现丢掉的那条）"
        );
        assert_eq!(kept.len(), PROBE_PER_FAMILY * 2, "两族各留 2 条");
    }

    /* 每族上限同样作用在 `(origin, tier)` 候选上（换线路径走的是带 tier 的版本）。 */
    #[test]
    fn family_cap_keeps_tiers() {
        let items: Vec<(String, &'static str)> = vec![
            ("https://thu.qxeylvrkf.cc".into(), "mirror"),
            ("https://pku.qxeylvrkf.cc".into(), "mirror"),
            ("https://zju.qxeylvrkf.cc".into(), "mirror"),
            ("https://thu.wsaditmwl.cc".into(), "seed"),
        ];
        let kept = cap_per_family_pairs(items);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept.last().map(|(_, tier)| *tier), Some("seed"));
    }

    fn origins(items: &[Value]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| item["url"].as_str())
            .collect()
    }

    #[test]
    fn literal_arrays_support_comments_quotes_and_trailing_commas() {
        let js = r#"/* before */ var urls = ['EXAMPLE.COM/', "two.example",];
          const subdomains = [ 'one', // line comment
          'two', ]; var untouched = 'https://example.com/';"#;
        let items = parse_mirrors(js).unwrap();
        assert_eq!(
            origins(&items),
            [
                "https://one.example.com",
                "https://two.example.com",
                "https://one.two.example",
                "https://two.two.example"
            ]
        );
        assert_eq!(
            js_array("let urls = ['https://host/'];", "urls")
                .unwrap()
                .unwrap(),
            ["https://host/"]
        );
    }

    #[test]
    fn fake_declarations_in_comments_strings_templates_and_regex_are_ignored() {
        for js in [
            r#"// var urls=['bad.example'];"#,
            r#"/* var urls=['bad.example']; */"#,
            r#"const text = "var urls=['bad.example'];";"#,
            r#"const text = `var urls=['bad.example'];`;"#,
            r#"const regex = /var urls=['bad.example'];/;"#,
            r#"var urlsExtra=['bad.example'];"#,
            r#"function notRun() { var urls=['bad.example']; }"#,
        ] {
            assert!(parse_mirrors(js).is_err(), "{js}");
        }
    }

    #[test]
    fn dynamic_or_malformed_arrays_fail_closed_including_subdomains() {
        for js in [
            r#"var urls=['one.example', getHost()];"#,
            r#"var urls=['one.example' + '.evil'];"#,
            r#"var urls=['one.example'].concat(other);"#,
            r#"var urls=['one.example']; var urls=['two.example'];"#,
            r#"var urls=['one.example']; var subdomains=getSubs();"#,
            r#"var urls=['one.example']; var subdomains=['one', 2];"#,
            r#"var urls=['one.example']; /* unfinished"#,
        ] {
            assert!(parse_mirrors(js).is_err(), "{js}");
        }
    }

    #[test]
    fn hostnames_are_canonical_bounded_and_not_paths_or_literal_ips() {
        let items = parse_mirrors(r#"var urls=['Example.COM', 'example.com/', '127.0.0.1', 'localhost', 'x.local', 'x.internal', 'x.home.arpa', 'https://evil.example', 'evil.example/path', 'a.example:443', '-a.example', 'valid.example'];"#).unwrap();
        assert_eq!(
            origins(&items),
            ["https://example.com", "https://valid.example"]
        );
        let js = format!(
            "var urls=[{}];",
            (0..100)
                .map(|n| format!("'host{n}.example'"))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(parse_mirrors(&js).unwrap().len(), MIRROR_MAX);
    }

    #[test]
    fn publish_script_is_same_origin_and_exact_filename() {
        let page = PUBLISH_PAGES[0];
        for html in [
            "<script src='publish.js?v=2'></script>",
            "<script src=publish.js></script>",
            r#"<script src='/analytics.js'></script><script src="/publish.js"></script>"#,
        ] {
            let script = script_src(page, html).unwrap();
            assert!(script.starts_with("https://huangguoai.pages.dev/publish.js"));
        }
        for target in [
            "http://huangguoai.pages.dev/publish.js",
            "https://other.example/publish.js",
            "//other.example/publish.js",
            "javascript:publish.js",
            "https://user@huangguoai.pages.dev/publish.js",
            "/publish.js#fragment",
            "/publish.js/extra",
            "/publish.js.evil",
        ] {
            assert!(absolute(page, target).is_err(), "{target}");
        }
        assert!(script_src(page, "<script src='analytics.js'></script>").is_err());
    }

    fn page(source: &str, hosts: &[&str]) -> Result<PublishedPage, String> {
        Ok(PublishedPage {
            source: source.into(),
            script: format!("{source}publish.js"),
            items: hosts
                .iter()
                .map(|host| json!({"host": host, "url": format!("https://{host}")}))
                .collect(),
        })
    }

    #[test]
    fn publisher_failure_retains_other_success_and_current_is_display_only() {
        let value = merge_publishers(
            [
                Err("timeout".into()),
                page(PUBLISH_PAGES[1], &["a.example"]),
            ],
            "https://restored.example",
        )
        .unwrap();
        assert_eq!(
            origins(value["items"].as_array().unwrap()),
            ["https://a.example"]
        );
        assert_eq!(value["recommended"][0]["url"], "https://restored.example");
        assert_eq!(value["errors"].as_array().unwrap().len(), 1);
        assert!(merge_publishers([Err("first".into()), Err("second".into())], FIXED[0].1).is_err());
    }

    #[test]
    fn publisher_lists_interleave_and_deduplicate() {
        let value = merge_publishers(
            [
                page(PUBLISH_PAGES[0], &["a.example", "c.example"]),
                page(PUBLISH_PAGES[1], &["b.example", "a.example"]),
            ],
            "https://a.example",
        )
        .unwrap();
        assert_eq!(
            origins(value["items"].as_array().unwrap()),
            [
                "https://a.example",
                "https://b.example",
                "https://c.example"
            ]
        );
        assert_eq!(value["recommended"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn health_requires_real_unwrapped_feed_data() {
        let valid = json!({"items": [{"id": 12, "title": "video"}], "pagination": {"page": 1, "pages": 2, "size": 1, "total": 2}});
        assert!(healthy_video_data(&valid));
        assert!(healthy_video_data(
            &json!({"items": [], "pagination": {"page": 1, "pages": 0, "size": 1, "total": 0}})
        ));
        for invalid in [
            Value::Null,
            json!("<html>200 OK</html>"),
            json!({}),
            json!({"status": 0, "msg": "denied"}),
            json!({"status": 1, "data": valid}),
            json!({"items": []}),
            json!({"items": [{}], "pagination": {"page": 1, "pages": 1, "size": 1, "total": 1}}),
        ] {
            assert!(!healthy_video_data(&invalid), "{invalid}");
        }
    }


    /// 3.0.21 A3（3.0.22 扩到**按进程**）：探测**条数**有上限（目标 ≤8），
    /// 并发不超过 4 —— 以前 10 条候选 × 3 次重试 + 9 条种子能刷出 47–108 条。
    #[tokio::test]
    async fn probe_gate_caps_the_batch_at_eight_requests_and_four_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gate = ProbeGate::new(PROBE_BUDGET);
        let inflight = std::sync::Arc::new(AtomicUsize::new(0));
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let gate = gate.clone();
            let inflight = inflight.clone();
            let peak = peak.clone();
            set.spawn(async move {
                let Some(_permit) = gate.slot(false, None).await else { return false };
                let now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                inflight.fetch_sub(1, Ordering::SeqCst);
                true
            });
        }
        let mut granted = 0;
        while let Some(joined) = set.join_next().await {
            if joined.ok() == Some(true) {
                granted += 1;
            }
        }
        assert_eq!(granted, PROBE_BUDGET, "20 个候选并发抢，只应放行 PROBE_BUDGET 条探活");
        assert_eq!(gate.left(), 0, "预算应当被扣干净");
        assert!(peak.load(Ordering::SeqCst) <= PROBE_CONCURRENCY, "并发峰值 {} 超过 {}", peak.load(Ordering::SeqCst), PROBE_CONCURRENCY);
    }

    /// 3.0.22 A4：探测预算挂在**全进程**上 —— 一次冷启动里「多次选线」共用 `PROBE_BUDGET` 条。
    ///
    /// 真机证据（小米九 / 2026-11-28）：18:55:09–18:55:15 的 5 秒内 24 条 `cmd=probe`
    /// （17 个不同 origin），因为 boot 的 line_auto、每次硬错误的 line_failover、
    /// 首屏 1s/3s/7s 重试各自建了一张 gate，每张都拿满 8 条。
    #[tokio::test]
    async fn process_probe_budget_is_shared_across_batches() {
        let _guard = crate::line_health::test_state_lock();
        reset_process_probe_budget();
        /* 两处都从 PROBE_BUDGET 推，不再把总数写死：3.0.22-b 把预算从 8 提到 10 之后，
           这条用例一直红着（第一轮 6 条、第二轮实际还剩 4 条，断言却写死 2）。 */
        const FIRST_ROUND: usize = 6;
        let first = ProbeGate::process();
        let mut granted = 0;
        for _ in 0..FIRST_ROUND {
            if first.slot(false, None).await.is_some() {
                granted += 1;
            }
        }
        assert_eq!(granted, FIRST_ROUND, "第一轮选线先花掉 {FIRST_ROUND} 条");

        /* 第二次选线（新的 gate，但同一次冷启动）：只剩 PROBE_BUDGET - FIRST_ROUND 条 */
        let second = ProbeGate::process();
        let mut more = 0;
        for _ in 0..FIRST_ROUND {
            if second.slot(false, None).await.is_some() {
                more += 1;
            }
        }
        assert_eq!(
            more,
            PROBE_BUDGET - FIRST_ROUND,
            "全进程总共只放行 {PROBE_BUDGET} 条探活，第二次选线只剩 {} 条",
            PROBE_BUDGET - FIRST_ROUND
        );
        assert_eq!(second.left(), 0, "预算扣干净");
        assert!(ProbeGate::process().slot(false, None).await.is_none(), "用尽之后一条都不再发");
        reset_process_probe_budget();
        assert_eq!(ProbeGate::process().left(), PROBE_BUDGET, "复位后预算回到满额");
    }

    /* 3.0.22-c 第三刀：首枪候选顺序 —— 探活成功过的优先，其次 last_good，最后内置种子；
       拒绝表 / 本次已经试过的候选不参与。真机 n2 靠的就是「种子能当首枪」。 */
    #[test]
    fn first_shot_candidate_prefers_verified_then_seed() {
        let _guard = crate::line_health::test_state_lock();
        let dir = std::env::temp_dir().join(format!("hguox-first-shot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        bind(&dir);
        crate::line_health::bind(&dir);
        clear_verified();

        /* 没有任何已验证候选：落到内置种子 */
        let first = first_shot_candidate(&[]).expect("内置种子必须能当首枪候选");
        assert!(SEED_MIRRORS.contains(&first.as_str()), "应当是内置种子，实际 {first}");
        assert!(!is_fixed(&first), "主域不能当首枪候选");

        /* 本进程探活成功过的排在种子前面 */
        let verified = "https://probe-ok.example.cc";
        remember_verified(verified);
        assert_eq!(first_shot_candidate(&[]).as_deref(), Some(verified));

        /* 本次已经试过并失败的候选要跳过 */
        assert_ne!(
            first_shot_candidate(&[verified.to_string()]).as_deref(),
            Some(verified),
            "刚失败的候选不能再占首枪"
        );

        /* 拒绝表里的候选跳过 */
        crate::line_health::deny(verified, "refused");
        assert_ne!(
            first_shot_candidate(&[]).as_deref(),
            Some(verified),
            "拒绝表里的候选不能当首枪"
        );

        clear_verified();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.22-c 改法二（a）：通用槽被死族占满时，种子 / last-good 仍必须能上场。
    ///
    /// 真机根因（小米九 / c6768be / 清数据冷启 ×5）：4 条并发槽被死族占满，
    /// 可用族（`*.wsaditmwl.cc` / `*.hvgbwwrxd.cc`）的探活只能排队，首屏中位 6.22s。
    #[tokio::test]
    async fn seed_probe_keeps_a_reserved_slot_when_dead_families_fill_the_pool() {
        let _guard = crate::line_health::test_state_lock();
        reset_process_probe_budget();
        let gate = ProbeGate::process();

        /* 熟族把通用槽全占满（= 真机里死族各占一条 1.5s 起的短探活） */
        let mut held = Vec::new();
        for index in 0..(PROBE_CONCURRENCY - PROBE_RESERVED_SLOTS) {
            let family = family_of(&format!("https://thu.dead{index}.example"));
            held.push(
                gate.slot(false, Some(family))
                    .await
                    .expect("通用槽还没满时应当立刻拿到"),
            );
        }

        /* 再来一条死族：只许排队（不能抢走保留槽） */
        let late = tokio::time::timeout(
            Duration::from_millis(80),
            gate.slot(false, Some(family_of("https://thu.late.example"))),
        )
        .await;
        assert!(late.is_err(), "死族不许越过通用槽上限（通用槽 3 个）");

        /* 种子：立刻落保留槽 */
        let seed = tokio::time::timeout(
            Duration::from_millis(80),
            gate.slot(true, Some(family_of("https://thu.wsaditmwl.cc"))),
        )
        .await
        .expect("种子探活不许被死族排队排死");
        assert!(seed.is_some(), "种子必须能拿到保留槽");

        drop(seed);
        drop(held);
        reset_process_probe_budget();
    }

    /// 3.0.22-c 改法二（b）：从没成功过的族同时只放 1 条探活。
    ///
    /// 一族 8 个随机子域整族不可用时（真机 `*.qxeylvrkf.cc`），以前一次能占满 4 条槽。
    #[tokio::test]
    async fn dead_family_probes_are_serialised_to_one_at_a_time() {
        let _guard = crate::line_health::test_state_lock();
        reset_process_probe_budget();
        let gate = ProbeGate::process();
        let family = family_of("https://thu.qxeylvrkf.cc");

        let first = gate
            .slot(false, Some(family.clone()))
            .await
            .expect("第一条应当拿到槽");
        let second = tokio::time::timeout(
            Duration::from_millis(80),
            gate.slot(false, Some(family.clone())),
        )
        .await;
        assert!(second.is_err(), "同族第二条第必须等第一条让出槽位");

        drop(first);
        let third = tokio::time::timeout(
            Duration::from_millis(150),
            gate.slot(false, Some(family)),
        )
        .await
        .expect("第一条让出槽位后同族下一条要能继续");
        assert!(third.is_some(), "族闸门要在 drop 之后立刻归还");
        reset_process_probe_budget();
    }

    /// 3.0.22 A5：探活通过的内置种子可以被切成线路，但**不带凭据**。
    ///
    /// 真机证据（小米九 / 2026-11-28，net2–net5.log）：`thu.wsaditmwl.cc` 探活连续
    /// 7 次 ok（1.0–1.9s），但 `[net] switch` 一行都没有 —— 它不在发布页清单/落盘缓存里，
    /// `apply_base` 直接拒绝，于是「有可用线路却停在错误页」。
    #[test]
    fn verified_candidate_can_become_the_base_without_credential_trust() {
        let _guard = crate::line_health::test_state_lock();
        let dir = std::env::temp_dir().join(format!("hguox-verified-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::net::bind_base(&dir);
        clear_verified();
        let seed = "https://thu.seed.example";
        assert!(crate::net::set_base(seed).is_err(), "没探活通过的地址不能当线路（挡住伪造 origin）");
        remember_verified(seed);
        assert!(crate::lines::is_verified_candidate(seed));
        let applied = crate::net::set_base(seed).expect("探活通过的候选必须能切过去");
        assert_eq!(applied, seed);
        assert!(!crate::net::trusted_auth_origin(seed), "探活通过 ≠ 凭据信任：token 不会带到这条线路上");
        /* 收尾：把 base 还回主站，别影响别的用例 */
        let _ = crate::net::set_base(crate::net::DEFAULT_BASE);
        clear_verified();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 「换一条没试过的候选」以前对裸主机名无效（`hostName` 不是合法 origin）。
    #[test]
    fn bare_hosts_in_the_exclude_list_are_understood() {
        assert_eq!(crate::net::normalize_base("thu.example.cc"), None, "裸主机名本身不是合法 origin");
        assert_eq!(
            crate::net::normalize_base(&format!("https://{}", "thu.example.cc")).as_deref(),
            Some("https://thu.example.cc"),
            "补上 https:// 之后就能进排除集合（failover_excluding 现在这么补）"
        );
    }

    /// 3.0.21 A1：拒绝表命中的镜像不再先撞；但**全被拒绝时退回原列表**，
    /// 不能因为一张「别白等」的表把候选清空、直接判 all-down。
    #[test]
    fn blocked_mirrors_are_skipped_unless_every_candidate_is_blocked() {
        let _guard = crate::line_health::test_state_lock();
        let blocked = "https://denied-mirror.example";
        let open = "https://open-mirror.example";
        crate::line_health::deny(blocked, "tls");
        assert_eq!(
            probe_list(vec![blocked.to_string(), open.to_string()]),
            vec![open.to_string()],
            "被墙镜像不该再进探测列表"
        );
        assert_eq!(
            probe_list(vec![blocked.to_string()]),
            vec![blocked.to_string()],
            "全都命中拒绝表时仍然探一轮（总比直接说「线路全部不可用」好）"
        );
    }

    /// 拒绝表命中时探测立即返回、**一个请求都不发**（`cmd=probe` 不再灌水）。
    #[tokio::test]
    async fn denied_origin_is_not_probed_at_all() {
        let _guard = crate::line_health::test_state_lock();
        let origin = "https://denied-probe.example";
        crate::line_health::deny(origin, "tls");
        let gate = ProbeGate::new(PROBE_BUDGET);
        let hit = probe_hit_with("mirror", origin, AUTO_PROBE_TIMEOUT, &gate).await;
        assert!(!hit.ok);
        assert_eq!(hit.error.as_deref(), Some("本地拒绝表：这条线路的 TLS 握手被断过，本轮跳过"));
        assert_eq!(gate.left(), PROBE_BUDGET, "跳过的 origin 不消耗探测预算");
    }

    /// 3.0.24 改法二（验收 4）：**全部候选都在拒绝表里** → 不再直接报 all-down，
    /// 强制重探一轮（≤8 条、日志 `forced re-probe n=…`）；其中一条其实能通 →
    /// 被 `pick_from_hits` 选中，并且它的拒绝记录**当场**被删掉（不等到 TTL）。
    #[tokio::test]
    async fn all_denied_candidates_fall_back_to_a_forced_reprobe() {
        let _guard = crate::line_health::test_state_lock();
        let dir = std::env::temp_dir().join(format!("hguox-forced-reprobe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        bind(&dir);
        crate::line_health::bind(&dir);
        clear_verified();
        reset_process_probe_budget();

        let a = "https://thu.denied.cc";
        let b = "https://pku.denied.cc";
        let c = "https://zju.denied.cc";
        for origin in [a, b, c] {
            crate::line_health::deny(origin, "refused");
        }
        let considered: Vec<(String, &'static str)> = vec![
            (a.to_string(), "mirror"),
            (b.to_string(), "mirror"),
            (c.to_string(), "mirror"),
        ];
        assert!(
            all_candidates_denied(&considered_origins(&considered)),
            "三条都在拒绝表里 → 触发条件成立"
        );
        /* 只要有一条没被拒，就不该走强制重探（它本来就该被正常探到） */
        assert!(
            !all_candidates_denied(&[a.to_string(), "https://open.denied.cc".to_string()]),
            "还有一条没被拒就不算 all-denied"
        );

        /* 模拟「只有 b 其实是通的」：这就是用户报的那个场景 ——
           表把它们全判死了，但其中一条真的能通。 */
        set_forced_probe_stub(&[(b.to_string(), 132)]);
        let hits = forced_reprobe(considered).await;
        clear_forced_probe_stub();

        assert_eq!(hits.len(), 3, "强制重探把所有候选都试了一轮");
        assert_eq!(hits.iter().filter(|hit| hit.ok).count(), 1, "只有 b 通");
        let picked = pick_from_hits(&hits);
        assert_eq!(picked["base"], b, "探通的那条被选中");
        assert!(!crate::line_health::blocked(b), "探通就把它的拒绝记录删掉（不等到 TTL）");
        assert!(crate::line_health::blocked(a), "没探通的仍然留在表里（下次别再白等）");
        assert!(crate::line_health::blocked(c));
        assert_eq!(crate::line_health::denied_origins().len(), 2, "表里只剩两条");

        clear_verified();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3.0.24：强制重探的候选规划 —— 保序去重、总量封顶 8 条（并发另有 4 条的全局闸门）。
    #[test]
    fn forced_reprobe_plan_keeps_priority_and_caps_at_eight() {
        let many: Vec<(String, &'static str)> = (0..6)
            .map(|index| (format!("https://thu.family{index}.cc"), "mirror"))
            .chain((0..6).map(|index| (format!("https://pku.family{index}.cc"), "seed")))
            .collect();
        let planned = forced_reprobe_plan(many);
        assert_eq!(planned.len(), FORCED_REPROBE_MAX, "最多 8 条");
        assert_eq!(planned[0].0, "https://thu.family0.cc", "保序：先给的先试");
        assert_eq!(planned.last().map(|(_, tier)| *tier), Some("seed"));

        /* 重复 + 不合法（裸主机名 / http）一律去掉 */
        let messy: Vec<(String, &'static str)> = vec![
            ("https://thu.x.cc".into(), "mirror"),
            ("https://thu.x.cc".into(), "seed"),
            ("thu.x.cc".into(), "mirror"),
            ("http://plain.x.cc".into(), "mirror"),
        ];
        let planned = forced_reprobe_plan(messy);
        assert_eq!(planned.len(), 1, "{planned:?}");
        assert_eq!(planned[0], ("https://thu.x.cc".to_string(), "mirror"));
    }

    /// 3.0.24：`consider` 按 origin 保序去重（同一 origin 在镜像/种子两处都出现时不该算两次），
    /// `all_candidates_denied` 正是靠它数「这轮考虑过几条」。
    ///
    /// 这条用例锁住 3.0.24 让 main 编译不过的那处比较：`known` 是 `&String`（迭代借用），
    /// `origin` 是 owned `String`，`&String == String` 没有 `PartialEq` 实现（rustc E0277）。
    /// 改成 `known == &origin`（与同文件 `remember_verified` 的写法一致）后两边都是引用。
    #[test]
    fn consider_dedupes_by_origin_and_keeps_the_first_tier() {
        let mut considered: Vec<(String, &'static str)> = Vec::new();
        /* 命中分支：同一个 origin 第二次出现（先镜像后种子）不该被算成两条 */
        consider(
            &mut considered,
            [
                ("https://thu.same.cc".to_string(), "mirror"),
                ("https://pku.same.cc".to_string(), "mirror"),
            ],
        );
        consider(
            &mut considered,
            [
                ("https://thu.same.cc".to_string(), "seed"),
                ("https://zju.other.cc".to_string(), "seed"),
            ],
        );

        let origins = considered_origins(&considered);
        assert_eq!(
            origins,
            vec![
                "https://thu.same.cc".to_string(),
                "https://pku.same.cc".to_string(),
                "https://zju.other.cc".to_string(),
            ],
            "同一 origin 只留一条，且保持先到的顺序"
        );
        assert_eq!(considered[0].1, "mirror", "先到的 tier 不被后到的覆盖");
        assert_eq!(considered[2].1, "seed", "新 origin 照常追加");

        /* 未命中分支也要走通：全新 origin 必须真的进列表，否则「考虑过」会少算 */
        let mut single: Vec<(String, &'static str)> = Vec::new();
        consider(&mut single, [("https://main.example.cc".to_string(), "main")]);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].0, "https://main.example.cc");
    }

    fn hit(url: &str, ok: bool, ms: u64) -> Hit {
        Hit {
            tier: "mirror",
            url: url.into(),
            ok,
            reachable: true,
            ms,
            status: Some(200),
            error: None,
        }
    }

    /// 3.0.20：超过 24h 的 last_good 只当普通候选 —— 排在发布页镜像之后（网络可能早变了），
    /// 但仍比内置种子优先（它至少真通过一次）。
    #[test]
    fn stale_last_good_ranks_after_published_mirrors() {
        let mut stale = hit("https://stale.example", true, 40);
        stale.tier = "last-good-stale";
        let picked = pick_from_hits(&[stale.clone(), hit("https://pub.example", true, 900)]);
        assert_eq!(picked["base"], "https://pub.example");
        let mut seed = hit("https://seed.example", true, 10);
        seed.tier = "seed";
        let picked = pick_from_hits(&[stale, seed]);
        assert_eq!(picked["base"], "https://stale.example", "过期的 last_good 仍比内置种子优先");
    }

    #[test]
    fn all_down_never_returns_a_line_to_switch_to() {
        for hits in [vec![], vec![hit("https://bad.example", false, 1)]] {
            let selected = pick_from_hits(&hits);
            assert_eq!(selected["reason"], "all-down");
            assert_eq!(selected["base"], "");
            assert_eq!(selected["tier"], "none");
        }
        let selected = pick_from_hits(&[
            hit("https://html.example", false, 1),
            hit("https://slow.example", true, 20),
            hit("https://fast.example", true, 8),
        ]);
        assert_eq!(selected["base"], "https://fast.example");
    }

    #[test]
    fn auto_candidates_require_publication_and_exclude_ai_landing_page() {
        let items = [
            json!({"url": "https://huangguoai.ai"}),
            json!({"url": "https://published.example"}),
            json!({"url": "https://untrusted.example"}),
            json!({"url": "https://published.example"}),
        ];
        let candidates = auto_candidates(&items, "https://restored.example", |origin| {
            origin == "https://published.example"
        });
        assert_eq!(candidates, ["https://published.example"]);
        assert!(auto_candidates(&[], "https://restored.example", |_| true).is_empty());
    }

    /// 上游 2026-11-20 换了域名族（dvygahpw.cc / zuxszoix.cc），格式仍是 urls+subdomains。
    #[test]
    fn current_publisher_format_yields_one_host_per_subdomain() {
        let js = r#"
var subdomains = ['thu','pku','fdu'];
var urls=[
	'dvygahpw.cc/',
	'zuxszoix.cc/',
];
var otherUrls = ['https://huangguoai.pages.dev','https://huang-guo.pages.dev'];
var foreverUrls = ['https://huangguoai.com','https://huangguoai.ai'];
"#;
        let items = parse_mirrors(js).unwrap();
        assert_eq!(
            origins(&items),
            [
                "https://thu.dvygahpw.cc",
                "https://pku.dvygahpw.cc",
                "https://fdu.dvygahpw.cc",
                "https://thu.zuxszoix.cc",
                "https://pku.zuxszoix.cc",
                "https://fdu.zuxszoix.cc",
            ]
        );
    }

    /// 换写法（只有完整 https://host，没有 urls 数组）也要能解析；发布页域名不能变成镜像。
    #[test]
    fn script_without_urls_array_falls_back_to_static_host_scan() {
        let js = r#"
var newestUrls = ['https://thu.dvygahpw.cc','https://pku.zuxszoix.cc','newfamily.cc/'];
var otherUrls = ['https://huangguoai.pages.dev','https://huangguoai.com','https://huangguoai.ai'];
var emails = ['huangguoaiai@gmail.com'];
"#;
        let items = parse_mirrors(js).unwrap();
        assert_eq!(
            origins(&items),
            [
                "https://thu.dvygahpw.cc",
                "https://pku.zuxszoix.cc",
                "https://newfamily.cc"
            ]
        );
    }

    /// 落盘兜底：读回来标 stale，且**不**授予凭据信任。
    #[test]
    fn persisted_mirror_cache_is_stale_and_never_trusted() {
        let dir = std::env::temp_dir().join(format!("hguox-lines-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        bind(&dir);
        let items = [json!({"url": "https://cached.example", "host": "cached.example"})];
        save_mirrors_cache(&items);
        let cached = load_mirrors_cache().unwrap();
        assert_eq!(cached["stale"], json!(true));
        assert_eq!(origins(cached["items"].as_array().unwrap()), ["https://cached.example"]);
        // 落盘缓存可以「切过去」，但绝不进登录凭据信任集合。
        assert!(is_cached_mirror("https://cached.example"));
        assert!(!is_trusted_mirror("https://cached.example"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本进程已经成功过的 last_good，即使进程探活预算已耗尽，failover_excluding 也应立即采纳。
    #[tokio::test]
    async fn failover_adopts_session_last_good_even_when_probe_budget_exhausted() {
        let _guard = crate::line_health::test_state_lock();
        let dir = std::env::temp_dir().join(format!("hguox-failover-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        bind(&dir);
        crate::line_health::bind(&dir);
        clear_verified();
        reset_process_probe_budget();
        let gate = ProbeGate::process();
        for _ in 0..PROBE_BUDGET {
            assert!(gate.slot(false, None).await.is_some());
        }
        assert_eq!(gate.left(), 0);

        let good = "https://thu.session-good.example";
        crate::line_health::note_success(good);
        let picked = failover_excluding(&["thu.dead.example".to_string()]).await;
        assert_eq!(picked["base"], good);
        assert_eq!(picked["reason"], "failover-last-good");

        clear_verified();
        reset_process_probe_budget();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
