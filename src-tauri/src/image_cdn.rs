//! 图片 CDN 地址解析（3.1.4）。
//!
//! 官网 `/api/home` 的 banner 只给站内相对路径（`/upload_01/...`），真正的文件在图片 CDN 上。
//! 3.0.14 起这里把域名写死成 `pic.qnlycc.cn`；上游 2026-12 把 CDN 换成 `pic.adjykj.com` 之后，
//! 首页 hero 的 8 张图全部取不到（接口数据本身是好的，`/api/home` 200、banners 8 条）。
//!
//! 现在的规则（不写死域名）：
//!
//! * 接口给的地址若已带 `http(s)://`，原样使用；
//! * 相对路径则用候选表探测一次，**成功就缓存**（内存 + 应用数据目录 `image_cdn.txt`）；
//! * 候选顺序：接口响应里出现过的图片域名（`/upload…` 路径的绝对地址）→ 内置候选（新域名在前）；
//! * 探测走 [`crate::net::get_range`]，只取前 1KB，单次总预算 [`PROBE_BUDGET`]，谁先通就用谁；
//! * 全失败时退回第一个候选并冷却 [`RETRY_COOL`]，离线/被墙不会每次刷新都白等；
//! * 每个候选的结果都写一行 `hguox-net` 日志（`adb logcat -s hguox-net | grep cdn`）。
//!
//! 冷启动只在**没有缓存**时探测（新装/升级后第一次），之后零成本。

use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 内置候选。上游 2026-12 换到 `pic.adjykj.com`；老域名留在后面——万一上游回滚，探测仍能找回能用的那个。
const SEEDS: [&str; 2] = ["https://pic.adjykj.com", "https://pic.qnlycc.cn"];

/// 单次探测的总预算：首屏在等这个结果，宁可退回第一个候选，也不让 hero 多等一秒以上。
const PROBE_BUDGET: Duration = Duration::from_millis(1200);

/// 探测全失败后的冷却：这段时间内不再探测，直接用第一个候选（离线、被墙时不反复白等）。
const RETRY_COOL: Duration = Duration::from_secs(30);

struct CdnState {
    /// 已确认可用的 CDN origin（不带结尾斜杠）。
    resolved: Option<String>,
    /// 上一次探测全失败的时刻。
    failed_at: Option<Instant>,
    /// 磁盘缓存位置，启动时由 [`bind`] 绑定。
    file: Option<PathBuf>,
}

static STATE: Lazy<Mutex<CdnState>> = Lazy::new(|| Mutex::new(CdnState {
    resolved: None,
    failed_at: None,
    file: None,
}));

/// 启动时绑定应用数据目录，并恢复上次命中的域名（所以只有新装/升级后的第一次冷启动需要探测）。
pub fn bind(dir: &Path) {
    let file = dir.join("image_cdn.txt");
    let restored = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| origin(text.trim()));
    if let Ok(mut state) = STATE.lock() {
        state.file = Some(file);
        if state.resolved.is_none() {
            state.resolved = restored;
        }
    }
}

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

fn cached() -> Option<String> {
    STATE.lock().ok().and_then(|state| state.resolved.clone())
}

fn remember(base: &str) {
    let file = match STATE.lock() {
        Ok(mut state) => {
            state.resolved = Some(base.to_string());
            state.failed_at = None;
            state.file.clone()
        }
        Err(_) => None,
    };
    if let Some(path) = file {
        let temp = path.with_extension("txt.tmp");
        if std::fs::write(&temp, base)
            .and_then(|_| std::fs::rename(&temp, &path))
            .is_err()
        {
            crate::netlog::net("[net] cdn cache write failed");
        }
    }
}

/// 图片下载失败时调用：只有**网络层失败**（TLS/DNS/连不上/超时）才作废缓存的 CDN；
/// HTTP 4xx/5xx 是单张图的问题，不动缓存。作废后下一次 `api_home` 会重新探测——
/// 上游再换域名时 hero 能自己恢复，不必等新版本。
pub fn invalidate(url: &str, error: &str) {
    if error.starts_with("HTTP ") {
        return;
    }
    let Some(host) = image_origin(url) else {
        return;
    };
    let file = match STATE.lock() {
        Ok(mut state) => {
            if state.resolved.as_deref() != Some(host.as_str()) {
                return;
            }
            state.resolved = None;
            state.failed_at = None;
            state.file.clone()
        }
        Err(_) => return,
    };
    if let Some(path) = file {
        let _ = std::fs::remove_file(path);
    }
    crate::netlog::net(&format!("[net] cdn invalidated {host}"));
}

/// 解析本次要用的图片 CDN origin。顺序：缓存 → 接口里的图片域名 → 内置候选。
///
/// `sample` 是第一条相对图片路径（用它探测真实文件）；`hints` 是这次接口响应的原始 JSON。
pub async fn resolve(hints: &Value, sample: &str) -> String {
    if let Some(base) = cached() {
        return base;
    }
    let mut candidates: Vec<String> = Vec::new();
    walk(hints, 0, &mut candidates);
    for seed in SEEDS {
        if !candidates.iter().any(|candidate| candidate == seed) {
            candidates.push(seed.to_string());
        }
    }
    let cooling = STATE
        .lock()
        .ok()
        .is_some_and(|state| state.failed_at.is_some_and(|at| at.elapsed() < RETRY_COOL));
    let fallback = candidates
        .first()
        .cloned()
        .unwrap_or_else(|| SEEDS[0].to_string());
    let sample = sample.trim();
    /* 这次没有任何相对图片路径（首页 banners 为空）：没东西可探测，也别为首屏白等。 */
    if sample.is_empty() || cooling {
        return fallback;
    }
    let path = sample;
    let started = Instant::now();
    match probe_first(&candidates, path).await {
        Some(base) => {
            let ms = started.elapsed().as_millis() as u64;
            crate::netlog::net(&format!("[net] cdn resolved {base} ms={ms}"));
            crate::playback_log::record(
                "network.image_cdn",
                json!({ "base": base, "ms": ms, "candidates": candidates.len(), "source": "probe" }),
            );
            remember(&base);
            base
        }
        None => {
            if let Ok(mut state) = STATE.lock() {
                state.failed_at = Some(Instant::now());
            }
            crate::netlog::net(&format!(
                "[net] cdn probe failed n={} ms={} fallback={fallback}",
                candidates.len(),
                started.elapsed().as_millis()
            ));
            fallback
        }
    }
}

/// 并发探测所有候选，谁先给出 2xx 就用谁；每个候选单次预算 [`PROBE_BUDGET`]。
async fn probe_first(candidates: &[String], path: &str) -> Option<String> {
    let mut set = tokio::task::JoinSet::new();
    for base in candidates {
        let base = base.clone();
        let path = path.to_string();
        set.spawn(async move {
            let url = format!("{base}{path}");
            match crate::net::get_range(&url, PROBE_BUDGET, 1024).await {
                Ok(response) if response.status().is_success() => Some(base),
                Ok(response) => {
                    crate::netlog::net(&format!("[net] cdn {base} http={}", response.status().as_u16()));
                    None
                }
                Err(error) => {
                    crate::netlog::net(&format!("[net] cdn {base} err={error}"));
                    None
                }
            }
        });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok(Some(base)) = joined {
            set.abort_all();
            return Some(base);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn absolute_urls_pass_through() {
        let url = "https://pic.adjykj.com/upload_01/a.jpeg?auth_key=1";
        assert_eq!(absolute("https://pic.qnlycc.cn", url), url);
    }

    #[test]
    fn relative_paths_take_the_base() {
        assert_eq!(
            absolute("https://pic.adjykj.com", " /upload_01/a.jpeg "),
            "https://pic.adjykj.com/upload_01/a.jpeg"
        );
        assert_eq!(
            absolute("https://pic.adjykj.com", "upload_01/a.jpeg"),
            "https://pic.adjykj.com/upload_01/a.jpeg"
        );
    }

    #[test]
    fn hints_keep_image_hosts_only() {
        let value = json!({
            "banners": [{ "image": "/upload_01/a.jpeg" }],
            "cover": "https://pic.adjykj.com/upload_01/b.jpg?auth_key=x",
            "share": "https://huangguoai.com/v/1",
        });
        let mut hosts = Vec::new();
        walk(&value, 0, &mut hosts);
        assert_eq!(hosts, vec!["https://pic.adjykj.com".to_string()]);
    }

    #[test]
    fn origin_rejects_paths_and_plain_http() {
        assert_eq!(
            origin("https://pic.adjykj.com"),
            Some("https://pic.adjykj.com".to_string())
        );
        assert_eq!(origin("https://pic.adjykj.com/a"), None);
        assert_eq!(origin("http://pic.adjykj.com"), None);
        assert_eq!(origin("not a url"), None);
    }
}
