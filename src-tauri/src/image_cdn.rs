//! 图片 CDN 地址解析（3.2.0）。
//!
//! 官网 `/api/home` 的 banner 只给站内相对路径（`/upload_01/...`），真正的文件在图片 CDN 上，
//! 而 CDN 域名上游换过三次：`pic.qnlycc.cn` → `pic.adjykj.com` →（2026-12）`pic.hfdqcn.cn`。
//! 写死域名那两版都死在「hero 8 张全空、没有占位、刷新也不恢复」上。
//!
//! 现在的域名来源分四级，按可信度排：
//!
//! 1. **学到（learned）**：真实接口响应里出现过的绝对图片地址主机。
//!    `/api/videos?page=1&size=2` 的 `items[].cover` / `items[].author.avatar`、
//!    `/api/videos/{id}` 的 `cover` 都是 `https://<cdn>/upload_01/...?auth_key=...`
//!    （签名只管单张图能不能取，主机名就是当前 CDN）。任何一次 API JSON 经过
//!    [`crate::net::edge`] 都会调 [`observe`]：学到就进内存 + 应用数据目录 `image_cdn.txt`。
//!    `/api/home` 自己永远学不到（它全是相对路径），这一级靠别的接口带。
//! 2. **HTML 抽（html）**：一次 `GET <当前线路>/`，从首页 HTML 里抽 `https://…/upload…` 的主机
//!    （上游首页有 120+ 个现成的图片绝对地址），出现次数最多的那个当 CDN。
//!    结论缓存 24h（`image_cdn_html.txt`），失败静默——HTML 只是「域名线索」，取不到就走下一级。
//! 3. **内置候选（seeds）**：当前 `pic.hfdqcn.cn` 在前，备用 `new2.hfdqcn.cn`，旧域名留尾巴
//!    （上游回滚时仍能找回能用的那个）。并发探测（`Range: bytes=0-1023`），谁先 2xx 用谁。
//! 4. **全失败**：日志 + 回落第一候选，冷却 [`RETRY_COOL`]，离线/被墙时不反复白等。
//!
//! 总预算 [`PROBE_BUDGET`]（1.2s）盖住全部探测与 HTML 抽取：首屏在等这个结果。
//!
//! 自愈：图片下载遇**网络层**失败（TLS/DNS/连不上/超时，非 HTTP 4xx/5xx）时 [`invalidate`]
//! 作废 learned/html 两级缓存，下一次 `api_home` 重新学。
//!
//! 取证：`adb logcat -s hguox-net | grep cdn`，解析结果**变更**时各一行
//! `[net] cdn source=learned|html|seeds base=… took=…ms`；每个候选的失败行照旧。

use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 内置候选。`pic.hfdqcn.cn` 是 2026-12 上游首页 125 处引用的当前 CDN；
/// `new2.hfdqcn.cn` 备用；后两个是历史域名，留着防上游回滚。
const SEEDS: [&str; 4] = [
    "https://pic.hfdqcn.cn",
    "https://new2.hfdqcn.cn",
    "https://pic.adjykj.com",
    "https://pic.qnlycc.cn",
];

/// 一次解析的**总**预算：首屏在等这个结果，宁可退回第一候选，也不让 hero 多等一秒以上。
const PROBE_BUDGET: Duration = Duration::from_millis(1200);

/// 单个候选的连接预算（并发，总预算兜底）。旧域名是「连不上」而不是慢，
/// 所以必须比总预算小，免得一个死域名把总预算吃光。
const PROBE_EACH: Duration = Duration::from_millis(900);

/// 首页 HTML 的读取上限：只需要域名，读满 1MB 仍没抽到就放弃（首页实测 255KB）。
const HTML_MAX_BYTES: u64 = 1024 * 1024;

/// 首页 HTML 结论的有效期。
const HTML_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// 全失败后的冷却：这段时间内不再探测，直接用第一候选。
const RETRY_COOL: Duration = Duration::from_secs(30);

/// 低优先候选先通时，给更优先的候选这么长的「追赶窗口」再定案。
/// 为什么值得：上游首页 125 处引用 `pic.hfdqcn.cn`、只有 2 处引用 `new2`，两者的文件集
/// 未必完全一致，先通的那个不一定是文件最全的那种。窗口只加在「第一名不是第一候选」时，
/// 首屏最坏多 0.25s，总量仍在 [`PROBE_BUDGET`] 内。
const PRIORITY_GRACE: Duration = Duration::from_millis(250);

/// 留给「抽 HTML」的最小剩余预算：再少就没有意义了。
const HTML_MIN_BUDGET: Duration = Duration::from_millis(150);

type Fut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// 单次可达性探测：给 URL 和预算，返回 HTTP 状态码（网络层失败给 `Err`）。
pub(crate) type ProbeFn = Arc<dyn Fn(String, Duration) -> Fut<Result<u16, String>> + Send + Sync>;

/// 取一页 HTML（给 URL 与预算），失败/非 2xx/超限给 `None`。
pub(crate) type HtmlFn = Arc<dyn Fn(String, Duration) -> Fut<Option<String>> + Send + Sync>;

/// 域名来源，用于日志与状态判定。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Source {
    Learned,
    Html,
    Seeds,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Learned => "learned",
            Source::Html => "html",
            Source::Seeds => "seeds",
        }
    }
}

/// 网络能力注入点：生产用 [`Io::real`]，单测换成假实现（不碰真网络、可控耗时）。
#[derive(Clone)]
pub(crate) struct Io {
    probe: ProbeFn,
    html: HtmlFn,
}

impl Io {
    fn real() -> Self {
        Self {
            probe: Arc::new(|url, budget| {
                Box::pin(async move {
                    match crate::net::get_range(&url, budget, 1024).await {
                        Ok(response) => Ok(response.status().as_u16()),
                        Err(error) => Err(error),
                    }
                })
            }),
            html: Arc::new(|url, budget| Box::pin(fetch_html(url, budget))),
        }
    }

    #[cfg(test)]
    fn fake(
        probe: impl Fn(String, Duration) -> Fut<Result<u16, String>> + Send + Sync + 'static,
        html: impl Fn(String, Duration) -> Fut<Option<String>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            probe: Arc::new(probe),
            html: Arc::new(html),
        }
    }
}

struct CdnState {
    /// 本次进程实际在用的 CDN origin（不带结尾斜杠），以及它是怎么来的。
    resolved: Option<String>,
    source: Option<Source>,
    /// 从接口响应学到的主机：优先级最高，落盘（`image_cdn.txt`）。
    learned: Option<String>,
    /// 首页 HTML 的结论 + 取到的时刻（调用方自己判断 24h 有效期）。
    html: Option<(String, SystemTime)>,
    /// 上一次「全失败」的时刻（冷却用）。
    failed_at: Option<Instant>,
    /// 上一次打出去的解析日志，避免同一结论反复刷屏。
    announced: Option<(Source, String)>,
    /// 应用数据目录，启动时由 [`bind`] 绑定。
    dir: Option<PathBuf>,
}

pub(crate) struct Cdn {
    io: Io,
    state: Mutex<CdnState>,
}

impl Cdn {
    fn new(io: Io) -> Self {
        Self {
            io,
            state: Mutex::new(CdnState {
                resolved: None,
                source: None,
                learned: None,
                html: None,
                failed_at: None,
                announced: None,
                dir: None,
            }),
        }
    }

    /// 绑定应用数据目录并恢复两级落盘缓存（learned / 24h 内的 html 结论）。
    fn bind(&self, dir: &Path) {
        let learned = std::fs::read_to_string(dir.join("image_cdn.txt"))
            .ok()
            .and_then(|text| origin(text.trim()));
        let html = std::fs::read_to_string(dir.join("image_cdn_html.txt"))
            .ok()
            .and_then(|text| {
                let (base_line, at_line) = text.split_once(' ')?;
                let base = origin(base_line.trim())?;
                let at = at_line.trim().parse::<u64>().ok()?;
                Some((base, UNIX_EPOCH + Duration::from_secs(at)))
            });
        if let Ok(mut state) = self.state.lock() {
            state.dir = Some(dir.to_path_buf());
            if state.learned.is_none() {
                state.learned = learned;
            }
            if state.html.is_none() {
                state.html = html;
            }
            /* 上次学到的域名：这次进程没解析过就直接用（升级/重启后零成本）。 */
            if state.resolved.is_none() {
                if let Some(base) = state.learned.clone() {
                    state.resolved = Some(base);
                    state.source = Some(Source::Learned);
                }
            }
        }
    }

    fn resolved(&self) -> Option<String> {
        self.state.lock().ok().and_then(|state| state.resolved.clone())
    }

    fn cooling(&self) -> bool {
        self.state
            .lock()
            .ok()
            .is_some_and(|state| state.failed_at.is_some_and(|at| at.elapsed() < RETRY_COOL))
    }

    /// HTML 结论（`fresh` = 在 24h 有效期内）。
    fn html_cache(&self) -> Option<(String, bool)> {
        let state = self.state.lock().ok()?;
        let (base, at) = state.html.clone()?;
        let fresh = at.elapsed().map(|age| age < HTML_TTL).unwrap_or(false);
        Some((base, fresh))
    }

    /// 打一行解析日志（同一结论只打一次）+ 一次结构化埋点。
    fn announce(&self, source: Source, base: &str, started: Instant) {
        let ms = started.elapsed().as_millis() as u64;
        let changed = match self.state.lock() {
            Ok(mut state) => {
                let key = (source, base.to_string());
                if state.announced.as_ref() == Some(&key) {
                    false
                } else {
                    state.announced = Some(key);
                    true
                }
            }
            Err(_) => false,
        };
        if !changed {
            return;
        }
        crate::netlog::net(&format!(
            "[net] cdn source={} base={} took={}ms",
            source.as_str(),
            host_of(base),
            ms
        ));
        crate::playback_log::record(
            "network.image_cdn",
            json!({ "base": base, "source": source.as_str(), "ms": ms }),
        );
    }

    /// 记下本次生效的解析结果（落盘 learned 见 [`Self::persist_learned`]）。
    fn remember(&self, source: Source, base: &str, started: Instant) {
        let base = base.trim_end_matches('/').to_string();
        if let Ok(mut state) = self.state.lock() {
            state.resolved = Some(base.clone());
            state.source = Some(source);
            state.failed_at = None;
            if source == Source::Learned {
                state.learned = Some(base.clone());
            }
        }
        if source == Source::Learned {
            self.persist_learned(&base);
        }
        self.announce(source, &base, started);
    }

    fn persist_learned(&self, base: &str) {
        let dir = self.state.lock().ok().and_then(|state| state.dir.clone());
        let Some(dir) = dir else { return };
        let path = dir.join("image_cdn.txt");
        let temp = dir.join("image_cdn.txt.tmp");
        if std::fs::write(&temp, base)
            .and_then(|_| std::fs::rename(&temp, &path))
            .is_err()
        {
            crate::netlog::net("[net] cdn cache write failed");
        }
    }

    fn persist_html(&self, base: &str, at: SystemTime) {
        let dir = self.state.lock().ok().and_then(|state| state.dir.clone());
        let Some(dir) = dir else { return };
        let secs = at
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let path = dir.join("image_cdn_html.txt");
        let temp = dir.join("image_cdn_html.txt.tmp");
        if std::fs::write(&temp, format!("{base} {secs}"))
            .and_then(|_| std::fs::rename(&temp, &path))
            .is_err()
        {
            crate::netlog::net("[net] cdn html cache write failed");
        }
    }

    /// 没有可探测线索时给一个最可信的答案：24h 内的 HTML 结论 → 第一候选。
    /// 不写进 `resolved`（所以下次刷新仍会重新解析），只报一行日志。
    fn best_known(&self, started: Instant) -> String {
        if let Some((base, true)) = self.html_cache() {
            self.announce(Source::Html, &base, started);
            return base;
        }
        let base = SEEDS[0].to_string();
        self.announce(Source::Seeds, &base, started);
        base
    }

    /// 接口响应里出现了绝对图片地址 → 直接学（第 1 级，不探测：地址就是这条活响应给的）。
    fn learn_from_hints(&self, hints: &Value, started: Instant) -> Option<String> {
        let host = hosts_in(hints).into_iter().next()?;
        self.remember(Source::Learned, &host, started);
        Some(host)
    }

    /// 抽一次站首页 HTML（第 2 级）。`origin` 是当前线路，`budget` 是这次允许花的钱。
    async fn learn_from_html(
        &self,
        origin: &str,
        started: Instant,
        budget: Duration,
    ) -> Option<String> {
        let url = format!("{}/", origin.trim_end_matches('/'));
        let fetch_started = Instant::now();
        let html = (self.io.html)(url, budget).await?;
        let host = hosts_from_html(&html).into_iter().next()?;
        let at = SystemTime::now();
        if let Ok(mut state) = self.state.lock() {
            state.html = Some((host.clone(), at));
        }
        self.persist_html(&host, at);
        crate::netlog::net(&format!(
            "[net] cdn html n={} ms={}",
            host_of(&host),
            fetch_started.elapsed().as_millis()
        ));
        let _ = started;
        Some(host)
    }

    /// 解析本次要用的 CDN origin，调用方拿它拼 [`absolute`]。
    pub(crate) async fn resolve(&self, hints: &Value, sample: &str) -> String {
        let started = Instant::now();
        let sample = sample.trim();

        /* ① 已经解析过（本进程学到 / 上次落盘）：零成本。 */
        if let Some(base) = self.resolved() {
            return base;
        }

        /* ① 这次响应自己就带绝对图片地址（/api/videos、/api/videos/{id}）：学到就用。 */
        if let Some(base) = self.learn_from_hints(hints, started) {
            return base;
        }

        /* 这次没有任何相对图片路径（banners 为空）：没东西可探，也别为首屏白等。 */
        if sample.is_empty() {
            return self.best_known(started);
        }

        if self.cooling() {
            crate::netlog::net("[net] cdn cooling skip probe");
            return self.best_known(started);
        }

        /* ②/③ 候选：24h 内的 HTML 结论在前，然后是内置候选。 */
        let html = self.html_cache();
        let mut candidates: Vec<String> = Vec::new();
        if let Some((base, true)) = &html {
            candidates.push(base.clone());
        }
        for seed in SEEDS {
            if !candidates.iter().any(|candidate| candidate == seed) {
                candidates.push(seed.to_string());
            }
        }
        let html_first = html.is_some_and(|(_, fresh)| fresh);

        if let Some(base) = probe_first(&self.io, &candidates, sample, started).await {
            let source = if html_first && candidates.first().is_some_and(|first| first == &base) {
                Source::Html
            } else {
                Source::Seeds
            };
            self.remember(source, &base, started);
            return base;
        }

        /* ② 候选全不通：上游可能把 CDN 换到内置候选之外了。抽一次首页 HTML，看现在引用谁。 */
        let remaining = PROBE_BUDGET.saturating_sub(started.elapsed());
        if remaining >= HTML_MIN_BUDGET {
            let budget = remaining.min(PROBE_EACH);
            if let Some(base) = self
                .learn_from_html(&crate::net::base(), started, budget)
                .await
            {
                self.remember(Source::Html, &base, started);
                return base;
            }
        }

        /* ④ 全失败：日志 + 回落第一候选并冷却。不写进 resolved，冷下来后会重新试。 */
        if let Ok(mut state) = self.state.lock() {
            state.failed_at = Some(Instant::now());
        }
        let fallback = SEEDS[0].to_string();
        crate::netlog::net(&format!(
            "[net] cdn probe failed n={} ms={} fallback={}",
            candidates.len(),
            started.elapsed().as_millis(),
            host_of(&fallback)
        ));
        self.announce(Source::Seeds, &fallback, started);
        fallback
    }

    /// 任何 API JSON 都过这里（[`crate::net::edge`] 收口）：学到当前 CDN 主机就记下。
    /// 只认 `/upload…` 路径的绝对 https 地址，`https://huangguoai.com/v/1` 这类页面地址不算。
    fn observe(&self, value: &Value) {
        let Some(host) = hosts_in(value).into_iter().next() else {
            return;
        };
        let started = Instant::now();
        let update = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let update = match state.source {
                /* 已经学到过：不再被第二条响应带跑（两个合法主机来回跳会让 hero 反复换域名；
                   真换了域名时图片会下载失败 → invalidate 清缓存 → 重新学）。 */
                Some(Source::Learned) => false,
                /* 还没结果 / 只是在用种子：学到的更可信，换。 */
                _ => state.resolved.as_deref() != Some(host.as_str()),
            };
            if update {
                state.learned = Some(host.clone());
                state.resolved = Some(host.clone());
                state.source = Some(Source::Learned);
                state.failed_at = None;
            }
            update
        };
        if !update {
            return;
        }
        self.persist_learned(&host);
        self.announce(Source::Learned, &host, started);
    }

    /// 图片下载遇到**网络层**失败（不是 HTTP 4xx/5xx）：作废缓存的 CDN，下次重新学。
    fn invalidate(&self, url: &str, error: &str) {
        if error.starts_with("HTTP ") {
            return;
        }
        let Some(host) = image_origin(url) else {
            return;
        };
        let dir = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let known = state.resolved.as_deref() == Some(host.as_str())
                || state.learned.as_deref() == Some(host.as_str())
                || state.html.as_ref().is_some_and(|(base, _)| base == &host);
            if !known {
                return;
            }
            state.resolved = None;
            state.source = None;
            state.learned = None;
            state.html = None;
            state.failed_at = None;
            state.announced = None;
            state.dir.clone()
        };
        if let Some(dir) = dir {
            let _ = std::fs::remove_file(dir.join("image_cdn.txt"));
            let _ = std::fs::remove_file(dir.join("image_cdn_html.txt"));
        }
        crate::netlog::net(&format!("[net] cdn invalidated {}", host_of(&host)));
    }
}

/* ───────────────────────── 全局实例（app 用） ───────────────────────── */

static CDN: Lazy<Cdn> = Lazy::new(|| Cdn::new(Io::real()));

/// 启动时绑定应用数据目录，并恢复上次学到的域名。
pub fn bind(dir: &Path) {
    CDN.bind(dir);
}

/// 任意 API 响应 → 学 CDN 主机（见 [`Cdn::observe`]）。
pub fn observe(value: &Value) {
    CDN.observe(value);
}

/// 解析本次要用的 CDN origin（见 [`Cdn::resolve`]）。
pub async fn resolve(hints: &Value, sample: &str) -> String {
    CDN.resolve(hints, sample).await
}

/// 图片下载失败时调用（见 [`Cdn::invalidate`]）。
pub fn invalidate(url: &str, error: &str) {
    CDN.invalidate(url, error);
}

/* ───────────────────────── 纯函数（可单测） ───────────────────────── */

/// 只接受「纯 HTTPS origin」：带路径/查询串/片段的值一律不认，免得脏值写进缓存。
fn origin(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "https"
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// 日志用：`https://pic.x.cn` → `pic.x.cn`。
fn host_of(base: &str) -> String {
    url::Url::parse(base)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| base.to_string())
}

/// 接口给的是不是可直接加载的绝对地址。
pub fn is_absolute(raw: &str) -> bool {
    raw.starts_with("https://") || raw.starts_with("http://")
}

/// 把官网的相对图片路径拼成可直接加载的绝对地址；已是绝对地址就原样返回。
pub fn absolute(base: &str, raw: &str) -> String {
    let raw = raw.trim();
    if is_absolute(raw) {
        raw.to_string()
    } else if raw.starts_with('/') {
        format!("{base}{raw}")
    } else {
        format!("{base}/{raw}")
    }
}

/// 官网图片的路径前缀：`/upload_01/upload/…`。
fn is_image_path(path: &str) -> bool {
    path.starts_with("/upload")
}

/// 单条绝对地址 → 它的图片 CDN origin（不是图片地址就返回 `None`）。
fn image_origin(raw: &str) -> Option<String> {
    if !is_absolute(raw) {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "https" || !is_image_path(parsed.path()) {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// 递归收集接口响应里出现过的图片域名（保持出现顺序、去重）。
fn hosts_in(value: &Value) -> Vec<String> {
    fn walk(value: &Value, depth: usize, out: &mut Vec<String>) {
        if depth > 6 {
            return;
        }
        match value {
            Value::String(text) => {
                if let Some(host) = image_origin(text) {
                    if !out.contains(&host) {
                        out.push(host);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, depth + 1, out);
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    walk(item, depth + 1, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, 0, &mut out);
    out
}

/// 首页 HTML → 图片 CDN 候选主机，**按出现次数从多到少**（首页模板里的主 CDN 引用最多，
/// 实测当前 121 次 vs 备用域 0~2 次），次数相同保持首次出现的顺序。
fn hosts_from_html(html: &str) -> Vec<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find("https://") {
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/' | ':')))
            .unwrap_or(tail.len());
        if let Some(host) = image_origin(&tail[..end]) {
            match counts.iter_mut().find(|(known, _)| known == &host) {
                Some((_, count)) => *count += 1,
                None => counts.push((host, 1)),
            }
        }
        rest = &rest[at + "https://".len()..];
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    counts.into_iter().map(|(host, _)| host).collect()
}

/// 并发探测候选，谁先 2xx 用谁；若先通的是低优先候选，再给排在前面的候选
/// [`PRIORITY_GRACE`] 的追赶窗口。`PROBE_BUDGET` 是**总**预算（从调用方开始解析时算）。
async fn probe_first(
    io: &Io,
    candidates: &[String],
    path: &str,
    started: Instant,
) -> Option<String> {
    let total = PROBE_BUDGET.saturating_sub(started.elapsed());
    if total.is_zero() {
        return None;
    }
    let each = PROBE_EACH.min(total);
    let io = io.clone();
    let mut set = tokio::task::JoinSet::new();
    for (index, base) in candidates.iter().enumerate() {
        let io = io.clone();
        let base = base.clone();
        let path = path.to_string();
        set.spawn(async move {
            let url = format!("{base}{path}");
            match (io.probe)(url, each).await {
                Ok(status) if (200..300).contains(&status) => Some((index, base)),
                Ok(status) => {
                    crate::netlog::net(&format!("[net] cdn {} http={status}", host_of(&base)));
                    None
                }
                Err(error) => {
                    crate::netlog::net(&format!("[net] cdn {} err={error}", host_of(&base)));
                    None
                }
            }
        });
    }
    let collect = async move {
        let mut best: Option<String> = None;
        let mut grace: Option<Instant> = None;
        loop {
            let joined = match grace {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(left, set.join_next()).await {
                        Ok(joined) => joined,
                        /* 追赶窗口到点：就用已经拿到的那个。 */
                        Err(_) => break,
                    }
                }
                None => set.join_next().await,
            };
            match joined {
                /* 第一候选通了：直接定案，不加延迟。 */
                Some(Ok(Some((0, base)))) => return Some(base),
                Some(Ok(Some((_, base)))) => {
                    if best.is_none() {
                        best = Some(base);
                        grace = Some(Instant::now() + PRIORITY_GRACE);
                    }
                }
                /* 这个任务失败、或者全部跑完。 */
                Some(_) => {}
                None => break,
            }
        }
        best
    };
    tokio::time::timeout(total, collect).await.ok().flatten()
}

/// 取一页 HTML（首页域名线索用）：只要 2xx，最多读 [`HTML_MAX_BYTES`]。
async fn fetch_html(url: String, budget: Duration) -> Option<String> {
    let mut response = crate::net::get(&url, budget, Some("text/html,application/xhtml+xml"), None)
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::with_capacity(64 * 1024);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() as u64 + chunk.len() as u64 > HTML_MAX_BYTES {
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    Some(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试用 Cdn：临时目录 + 假网络。
    struct Harness {
        cdn: Cdn,
        probes: Arc<Mutex<Vec<String>>>,
        dir: PathBuf,
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn harness(
        probe: impl Fn(String, Duration) -> Fut<Result<u16, String>> + Send + Sync + 'static,
        html: impl Fn(String, Duration) -> Fut<Option<String>> + Send + Sync + 'static,
    ) -> Harness {
        let dir = std::env::temp_dir().join(format!(
            "hguox-cdn-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let probes = Arc::new(Mutex::new(Vec::new()));
        let seen = probes.clone();
        let cdn = Cdn::new(Io::fake(
            move |url, budget| {
                seen.lock().unwrap().push(url.clone());
                probe(url, budget)
            },
            html,
        ));
        cdn.bind(&dir);
        Harness { cdn, probes, dir }
    }

    fn never_probed() -> impl Fn(String, Duration) -> Fut<Result<u16, String>> + Send + Sync + 'static
    {
        |_, _| Box::pin(async { panic!("不该探测：已经学到 / 无路径可探") })
    }

    fn html_none() -> impl Fn(String, Duration) -> Fut<Option<String>> + Send + Sync + 'static {
        |_, _| Box::pin(async { None })
    }

    fn all_probes_fail() -> impl Fn(String, Duration) -> Fut<Result<u16, String>> + Send + Sync + 'static
    {
        |_, _| Box::pin(async { Err("connect refused".to_string()) })
    }

    /// `/api/videos` 的真形状：cover / author.avatar 是带签名的绝对地址。
    fn feed_sample() -> Value {
        json!({
            "data": { "items": [
                { "id": 12,
                  "cover": "https://pic.hfdqcn.cn/upload_01/upload/20260924/a.jpg?auth_key=1797167204-0-0-abc",
                  "author": { "avatar": "https://pic.hfdqcn.cn/upload_01/upload/20261014/b.jpg?auth_key=1" } }
            ]}
        })
    }

    /* ① 响应里有绝对 cover → 学到当前 CDN，零探测 */

    #[tokio::test]
    async fn learns_host_from_api_response() {
        let h = harness(never_probed(), html_none());
        let base = h
            .cdn
            .resolve(&feed_sample(), "/upload_01/upload/20261212/banner.jpeg")
            .await;
        assert_eq!(base, "https://pic.hfdqcn.cn");
        assert!(h.probes.lock().unwrap().is_empty(), "学到的地址不该再探测");
        /* 落盘：下次冷启动直接命中。 */
        let saved = std::fs::read_to_string(h.dir.join("image_cdn.txt")).unwrap();
        assert_eq!(saved.trim(), "https://pic.hfdqcn.cn");
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn observe_then_resolve_uses_learned_host() {
        let h = harness(never_probed(), html_none());
        h.cdn.observe(&feed_sample());
        assert_eq!(h.cdn.resolved().as_deref(), Some("https://pic.hfdqcn.cn"));
        /* /api/home 自己的响应全是相对路径 —— 一条绝对地址也学不到 */
        let home = json!({ "banners": [{ "image": "/upload_01/upload/20261212/x.jpeg" }] });
        assert!(hosts_in(&home).is_empty());
        let base = h
            .cdn
            .resolve(&home, "/upload_01/upload/20261212/x.jpeg")
            .await;
        assert_eq!(base, "https://pic.hfdqcn.cn");
        assert!(h.probes.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    /* ② 响应里没有绝对地址（= /api/home）且种子全不通 → 首页 HTML 抽得到 */

    #[tokio::test]
    async fn falls_back_to_home_html_when_seeds_fail() {
        let page = r#"<html><script>
            var a = "https://new2.hfdqcn.cn/upload_01/idle.png";
            var b = "https://pic.hfdqcn.cn/upload_01/upload/20261212/2026121216082457607.jpeg";
            var c = "https://pic.hfdqcn.cn/upload_01/upload/20261212/2026121216082457608.jpeg";
        </script></html>"#;
        let h = harness(all_probes_fail(), move |_, _| {
            let page = page.to_string();
            Box::pin(async move { Some(page) })
        });
        let home = json!({ "banners": [{ "image": "/upload_01/upload/20261212/x.jpeg" }] });
        let base = h
            .cdn
            .resolve(&home, "/upload_01/upload/20261212/x.jpeg")
            .await;
        /* 出现次数多的那个（pic 2 次 vs new2 1 次）胜出 */
        assert_eq!(base, "https://pic.hfdqcn.cn");
        /* 24h 结论落盘 */
        let saved = std::fs::read_to_string(h.dir.join("image_cdn_html.txt")).unwrap();
        assert!(saved.starts_with("https://pic.hfdqcn.cn "), "{saved}");
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    /* ③ 全失败 → 回落 SEEDS 第一候选（pic.hfdqcn.cn），且进冷却 */

    #[tokio::test]
    async fn falls_back_to_first_seed_when_everything_fails() {
        let h = harness(all_probes_fail(), html_none());
        let home = json!({ "banners": [{ "image": "/upload_01/upload/x.jpeg" }] });
        let base = h.cdn.resolve(&home, "/upload_01/upload/x.jpeg").await;
        assert_eq!(base, "https://pic.hfdqcn.cn");
        assert_eq!(base, SEEDS[0]);
        assert!(h.cdn.cooling(), "全失败后要冷却，别每次刷新都白等");
        /* 冷却期内再来一次：不探测，直接给第一候选 */
        let before = h.probes.lock().unwrap().len();
        let again = h.cdn.resolve(&home, "/upload_01/upload/x.jpeg").await;
        assert_eq!(again, SEEDS[0]);
        assert_eq!(h.probes.lock().unwrap().len(), before, "冷却期不该再探测");
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    /* 探测并发 + 总预算 ≤1.2s：四个候选全挂 5 秒也不能把 hero 拖住 */

    #[tokio::test]
    async fn probe_budget_bounds_the_wait() {
        let h = harness(
            |_, _| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Err("timeout".to_string())
                })
            },
            html_none(),
        );
        let home = json!({ "banners": [{ "image": "/upload_01/upload/x.jpeg" }] });
        let started = Instant::now();
        let base = h.cdn.resolve(&home, "/upload_01/upload/x.jpeg").await;
        let elapsed = started.elapsed();
        assert_eq!(base, SEEDS[0]);
        assert!(
            elapsed <= PROBE_BUDGET + Duration::from_millis(250),
            "总预算超了：{elapsed:?}"
        );
        assert!(
            elapsed >= PROBE_BUDGET - Duration::from_millis(150),
            "应当吃满预算而不是提前放弃：{elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    /* 候选优先级：备选先通也要等第一候选一小会儿（文件集不全的镜像不能抢走 CDN） */

    #[tokio::test]
    async fn prefers_higher_priority_within_grace() {
        let h = harness(
            |url, _| {
                Box::pin(async move {
                    if url.contains("pic.hfdqcn.cn") {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        Ok(200)
                    } else if url.contains("new2.hfdqcn.cn") {
                        Ok(200)
                    } else {
                        Err("connect refused".to_string())
                    }
                })
            },
            html_none(),
        );
        let home = json!({ "banners": [{ "image": "/upload_01/upload/x.jpeg" }] });
        let base = h.cdn.resolve(&home, "/upload_01/upload/x.jpeg").await;
        assert_eq!(base, "https://pic.hfdqcn.cn", "第一候选在窗口内通了就该用第一候选");
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test]
    async fn takes_faster_backup_when_primary_is_slower_than_grace() {
        let h = harness(
            |url, _| {
                Box::pin(async move {
                    if url.contains("pic.hfdqcn.cn") {
                        tokio::time::sleep(Duration::from_millis(700)).await;
                        Ok(200)
                    } else if url.contains("new2.hfdqcn.cn") {
                        Ok(200)
                    } else {
                        Err("connect refused".to_string())
                    }
                })
            },
            html_none(),
        );
        let home = json!({ "banners": [{ "image": "/upload_01/upload/x.jpeg" }] });
        let started = Instant::now();
        let base = h.cdn.resolve(&home, "/upload_01/upload/x.jpeg").await;
        let elapsed = started.elapsed();
        assert_eq!(base, "https://new2.hfdqcn.cn");
        assert!(
            elapsed < Duration::from_millis(600),
            "不该等满第一候选：{elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    /* 自愈：网络层失败作废缓存（含落盘），HTTP 404 不动缓存 */

    #[tokio::test]
    async fn invalidate_clears_learned_cache_on_network_error() {
        let h = harness(never_probed(), html_none());
        h.cdn.observe(&feed_sample());
        assert_eq!(h.cdn.resolved().as_deref(), Some("https://pic.hfdqcn.cn"));

        /* 404 是单张图的问题，不动缓存 */
        h.cdn
            .invalidate("https://pic.hfdqcn.cn/upload_01/x.jpeg", "HTTP 404");
        assert_eq!(h.cdn.resolved().as_deref(), Some("https://pic.hfdqcn.cn"));

        /* 连不上 = 域名换了：缓存全清，下次重学 */
        h.cdn
            .invalidate("https://pic.hfdqcn.cn/upload_01/x.jpeg", "error dns");
        assert_eq!(h.cdn.resolved(), None);
        assert!(!h.dir.join("image_cdn.txt").exists());
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    /* 已有 learned 缓存时，别的合法主机不能把它带跑（避免两条响应来回跳） */

    #[tokio::test]
    async fn learned_host_does_not_flap_between_responses() {
        let h = harness(never_probed(), html_none());
        h.cdn.observe(&feed_sample());
        h.cdn.observe(&json!({
            "data": { "items": [{ "cover": "https://new2.hfdqcn.cn/upload_01/y.jpg?auth_key=1" }] }
        }));
        assert_eq!(h.cdn.resolved().as_deref(), Some("https://pic.hfdqcn.cn"));
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[test]
    fn html_hosts_ranked_by_frequency() {
        let html = r#"
            <img src="https://new2.hfdqcn.cn/upload_01/a.jpg">
            <img src="https://pic.hfdqcn.cn/upload_01/b.jpg">
            <img src="https://pic.hfdqcn.cn/upload_01/c.jpg">
            <a href="https://huangguoai.com/v/1">share</a>
        "#;
        assert_eq!(
            hosts_from_html(html),
            vec!["https://pic.hfdqcn.cn", "https://new2.hfdqcn.cn"]
        );
    }

    #[test]
    fn html_without_images_gives_nothing() {
        assert!(hosts_from_html("<html><body>no images</body></html>").is_empty());
        /* 页面链接（非 /upload 路径）不算图片 CDN */
        assert!(hosts_from_html(r#"<a href="https://huangguoai.com/v/1">x</a>"#).is_empty());
    }

    #[test]
    fn seeds_put_current_cdn_first() {
        assert_eq!(SEEDS[0], "https://pic.hfdqcn.cn");
        assert_eq!(SEEDS[1], "https://new2.hfdqcn.cn");
        assert_eq!(SEEDS.len(), 4);
    }

    #[test]
    fn absolute_urls_pass_through() {
        let url = "https://pic.hfdqcn.cn/upload_01/a.jpeg?auth_key=1";
        assert_eq!(absolute("https://pic.qnlycc.cn", url), url);
    }

    #[test]
    fn relative_paths_take_the_base() {
        assert_eq!(
            absolute("https://pic.hfdqcn.cn", " /upload_01/a.jpeg "),
            "https://pic.hfdqcn.cn/upload_01/a.jpeg"
        );
        assert_eq!(
            absolute("https://pic.hfdqcn.cn", "upload_01/a.jpeg"),
            "https://pic.hfdqcn.cn/upload_01/a.jpeg"
        );
    }

    #[test]
    fn hints_keep_image_hosts_only() {
        let value = json!({
            "banners": [{ "image": "/upload_01/a.jpeg" }],
            "cover": "https://pic.hfdqcn.cn/upload_01/b.jpg?auth_key=x",
            "share": "https://huangguoai.com/v/1",
        });
        assert_eq!(hosts_in(&value), vec!["https://pic.hfdqcn.cn".to_string()]);
    }

    #[test]
    fn origin_rejects_paths_and_plain_http() {
        assert_eq!(
            origin("https://pic.hfdqcn.cn"),
            Some("https://pic.hfdqcn.cn".to_string())
        );
        assert_eq!(origin("https://pic.hfdqcn.cn/a"), None);
        assert_eq!(origin("http://pic.hfdqcn.cn"), None);
        assert_eq!(origin("not a url"), None);
    }

    /* 真网络第二条（更接近线上首屏）：feed 接口先教、/api/home 再用。
       cargo test --lib -- --ignored --nocapture real_network */
    #[tokio::test]
    #[ignore = "真网络集成：手动在能直连上游的机器上跑"]
    async fn real_network_feed_teaches_home_banner() {
        let origin = "https://thu.wsaditmwl.cc";
        let feed = crate::net::get(
            &format!("{origin}/api/videos?page=1&size=2"),
            Duration::from_secs(20),
            None,
            None,
        )
        .await
        .expect("GET /api/videos");
        let feed: Value = feed.json().await.expect("feed json");
        let cover = feed["data"]["items"][0]["cover"]
            .as_str()
            .expect("cover")
            .to_string();
        println!("feed cover: {cover}");
        assert!(cover.starts_with("https://"), "cover 应是绝对地址");

        let dir = std::env::temp_dir().join(format!("hguox-cdn-real-feed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cdn = Cdn::new(Io::real());
        cdn.bind(&dir);
        /* 模拟 api_feed 返回后 edge 收口里的 observe */
        cdn.observe(&feed);
        let learned = cdn.resolved().expect("feed 应该教出 CDN 主机");
        println!("learned: {learned}");

        let home = crate::net::get(
            &format!("{origin}/api/home"),
            Duration::from_secs(20),
            None,
            None,
        )
        .await
        .expect("GET /api/home");
        let home: Value = home.json().await.expect("home json");
        let sample = home["data"]["banners"][0]["image"].as_str().unwrap().to_string();

        let started = Instant::now();
        let base = cdn.resolve(&home, &sample).await;
        let took = started.elapsed();
        println!("home resolve: base={base} took={took:?}");
        assert_eq!(base, learned, "/api/home 应该直接用学到的主机，不重新探测");
        assert!(took < Duration::from_millis(50), "学到的缓存应当零成本：{took:?}");

        let url = absolute(&base, &sample);
        let response = crate::net::get_range(&url, Duration::from_secs(15), 8192)
            .await
            .expect("GET banner");
        println!("banner: {url} -> {}", response.status());
        assert!(response.status().is_success());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /* 真网络（能直连上游的机器上手动跑）：
       cargo test --lib -- --ignored --nocapture real_network
       取证：/api/home 的 banner（相对路径）→ 拼 image_url → 必须 200。 */
    #[tokio::test]
    #[ignore = "真网络集成：手动在能直连上游的机器上跑"]
    async fn real_network_home_banner_is_200() {
        let origin = "https://thu.wsaditmwl.cc";
        let response = crate::net::get(
            &format!("{origin}/api/home"),
            Duration::from_secs(20),
            None,
            None,
        )
        .await
        .expect("GET /api/home");
        assert!(response.status().is_success());
        let home: Value = response.json().await.expect("home json");
        let sample = home["data"]["banners"][0]["image"]
            .as_str()
            .expect("banner image")
            .to_string();
        assert!(sample.starts_with("/upload"), "image 应是相对路径：{sample}");

        let dir = std::env::temp_dir().join(format!("hguox-cdn-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cdn = Cdn::new(Io::real());
        cdn.bind(&dir);

        let started = Instant::now();
        let base = cdn.resolve(&home, &sample).await;
        let took = started.elapsed();
        println!("resolve: base={base} took={took:?}");

        let url = absolute(&base, &sample);
        let response = crate::net::get_range(&url, Duration::from_secs(15), 8192)
            .await
            .expect("GET banner");
        println!("banner: {url} -> {}", response.status());
        assert!(response.status().is_success(), "拼出来的 image_url 必须 200");
        assert!(
            took <= PROBE_BUDGET + Duration::from_millis(400),
            "解析超预算：{took:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
