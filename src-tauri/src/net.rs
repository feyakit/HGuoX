//! 网络层：与上游站点对话。
//!
//! 站点把全部 `/api/**` 调用收敛成 `POST /api/edge/request` 的信封，
//! 我们只实现这一个入口，其余接口都是「填 path」。
//!
//! # 代理（用户反馈「浏览器能开、HGuoX 打不开」的根因就在这里）
//!
//! 客户端的流量**全部**走本文件的 reqwest，跟 WebView2 无关，所以它既不共享
//! 浏览器的代理设置，也不共享浏览器的证书库：
//!
//! * reqwest 只有开了 `system-proxy` feature 才会读 Windows 系统代理
//!   （`HKCU\...\Internet Settings` 的 `ProxyEnable`/`ProxyServer`/`ProxyOverride`）。
//!   本 crate 用 `default-features = false`，早先漏了这个 feature ⇒ 永远直连，
//!   只有 TUN/虚拟网卡这种网络层接管才「看起来能用」。
//! * macOS 的 `system-proxy` 会读取系统 HTTP/HTTPS 代理；iOS 没有对应的系统代理读取，
//!   仍由 VPN/TUN 接管流量，或通过 `HGUOX_PROXY` 显式指定代理。
//! * 即使开了 `system-proxy`，PAC（`AutoConfigURL`）也不被支持，只认固定代理。
//! * Android 没有注册表可读，系统「Wi-Fi 代理」同样不被 reqwest 采用；
//!   安卓上只有 VPN/TUN 模式（VpnService 抓全流量）才有效。
//!
//! 排查手段：环境变量 `HGUOX_PROXY=http://127.0.0.1:7897` 可强制指定代理，
//! 进程里的 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 由 reqwest `system-proxy` 读取；
//! Linux 桌面还会读 GNOME 的 `gsettings` 手动代理（http/socks），无需用户手动设置。
//! `net_diag` 命令会输出 DNS/HTTP/环境变量与探测到的代理（脱敏）快照。

use crate::network_policy;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// 默认上游（固定线路 1）。
pub const DEFAULT_BASE: &str = "https://huangguoai.com";

/// 国内实测这几个域名被 DNS 污染到**公网** Facebook/Dropbox 段（157.240.x / 108.160.x / 154.83.x），
/// 不是 127.0.0.1 也不是私网，所以旧的「私网才回退 DoH」判断救不到：TCP 会一直挂到超时。
/// 这几个域名把解析顺序反过来——先 DoH，失败再退回系统 DNS。
#[allow(dead_code)] // 保留：发布页/主站的「已知被污染」清单，诊断与说明用
const DOH_FIRST_HOSTS: [&str; 3] = [
    "huangguoai.com",
    "huangguoai.pages.dev",
    "huang-guo.pages.dev",
];

/// 3.0.14 真机结论（小米九 / 用户家宽带）：**镜像域名同样被污染**。
/// `thu.aqkmowihz.cc` 系统解析给 108.160.163.106（Dropbox 段）→ TCP 连不上；
/// 用 DoH 拿到真实 CloudFront IP（18.238.96.x）后同一个域名 TLS 通、接口 200。
/// 所以「先 DoH」不能只给三个固定域名开：默认所有域名都先 DoH，DoH 全挂才退回系统 DNS。
/// 代价是一次 DoH（缓存 5 分钟）+ 首次解析几十毫秒；收益是被污染网络里镜像真的能用。
fn doh_first(_host: &str) -> bool {
    true
}

/// 当前上游基址（不带结尾斜杠）。可在设置里切到固定线路 2 或镜像线路，运行时立即生效。
#[derive(Clone, Debug, PartialEq, Eq)]
struct LineConfig {
    base: String,
    custom: bool,
    /// 用户手动选定的线路（设置页点选）。自动换线**绝不动**它，见 [`is_manual_line`]。
    manual: bool,
}

impl Default for LineConfig {
    fn default() -> Self {
        Self { base: DEFAULT_BASE.to_string(), custom: false, manual: false }
    }
}

static BASE: Lazy<RwLock<LineConfig>> = Lazy::new(|| RwLock::new(LineConfig::default()));
/// 线路配置落盘位置（应用数据目录/line.json），由 [`bind_base`] 在启动时绑定。
static BASE_FILE: Lazy<RwLock<Option<PathBuf>>> = Lazy::new(|| RwLock::new(None));

/// 当前上游基址。
pub fn base() -> String {
    BASE.read()
        .map(|b| b.base.clone())
        .unwrap_or_else(|_| DEFAULT_BASE.to_string())
}

pub fn is_custom_line() -> bool {
    BASE.read().is_ok_and(|line| line.custom)
}

/// 用户手动选定的线路：自动换线/紧急换线都不得改动它（硬约束）。
pub fn is_manual_line() -> bool {
    BASE.read().is_ok_and(|line| line.manual || line.custom)
}

/// 线路必须是纯 HTTPS origin，不允许路径、认证、查询串或片段。
pub fn normalize_base(raw: &str) -> Option<String> {
    let parsed = network_policy::parse_target_with_mode(raw.trim(), true).ok()?;
    if parsed.scheme() != "https"
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// 哪些 origin 允许携带凭据：固定主站，加上发布页推荐过、且当前可能作为线路的镜像。
///
/// 国内网络连不上 `.com`，只能用镜像；镜像和主站是同一后端、同一个账号体系。
/// 自定义线路必须由用户显式保存；旧格式文件只恢复地址，不自动授予登录权限。
/// 会话仍绑定 origin；只有可信↔可信的切换会经 `SessionStore::rebase_if_trusted`
/// 改写 origin（见 `api::trusted_line_origin`）。
/// `huangguoai.ai` 只是导航站（`/api/*` 全 404），既不是线路也不授予凭据信任。
pub fn trusted_auth_origin(origin: &str) -> bool {
    origin == "https://huangguoai.com"
        || crate::lines::is_trusted_mirror(origin)
        || BASE.read().is_ok_and(|line| line.custom && line.base == origin)
}

fn persisted_base(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    normalize_base(value.get("base")?.as_str()?)
}

fn persisted_line(text: &str) -> Option<LineConfig> {
    let base = persisted_base(text)?;
    let value: Value = serde_json::from_str(text).ok()?;
    // Accept the fork's v2 format as well as legacy {base}. Only explicit v2
    // custom selections carry custom-origin consent across restarts.
    let version = value.get("v").and_then(Value::as_u64).unwrap_or(0);
    let marked_custom = value.get("custom").and_then(Value::as_bool).unwrap_or(false) && base != DEFAULT_BASE;
    /* v2 起 custom 才是有意为之的（v1 旧格式只有 base，不授予自定义线路的信任）。 */
    let custom = version >= 2 && marked_custom;
    /* v3 起记录「用户手动选定」：自动换线不再动它。旧 v2 文件没有这个字段，
       一律按自动线路处理（升级前手动选的线路会被自动选线接管一次，
       这比「因为一个不存在的字段就永远不换线」更安全）。 */
    let manual = version >= 3
        && value.get("manual").and_then(Value::as_bool).unwrap_or(false)
        && base != DEFAULT_BASE;
    Some(LineConfig { base, custom: custom || (manual && marked_custom), manual })
}

/// 启动时恢复旧线路，但本地文件本身不会授予镜像凭据权限。
pub fn bind_base(dir: &std::path::Path) {
    network_policy::bind_security(dir);
    crate::proxy::bind(dir);
    let path = dir.join("line.json");
    let restored = std::fs::read_to_string(&path).ok()
        .and_then(|text| persisted_line(&text)).unwrap_or_default();
    if let Ok(mut current) = BASE.write() {
        *current = restored;
    }
    if let Ok(mut f) = BASE_FILE.write() {
        *f = Some(path);
    }
    refresh_media_scope();
}

/// 切换线路并落盘，返回规整后的地址。**自动换线用**：不标记手动。
pub fn set_base(url: &str) -> Result<String, String> {
    apply_base(url, false, false)
}

/// 用户在设置页手动点选线路：以后自动换线不得再动它。
pub fn set_base_manual(url: &str) -> Result<String, String> {
    apply_base(url, false, true)
}

/// An explicit custom selection, separate from published/automatic candidates.
pub fn set_custom_base(url: &str) -> Result<String, String> {
    apply_base(url, true, true)
}

fn save_line(current: &mut LineConfig, next: LineConfig, path: Option<&std::path::Path>) -> Result<(), String> {
    if let Some(path) = path {
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, json!({ "v": 3, "base": next.base, "custom": next.custom, "manual": next.manual }).to_string())
            .and_then(|_| std::fs::rename(&temp, path))
            .map_err(|_| "线路保存失败，已保持原线路，请检查应用数据目录")?;
    }
    *current = next;
    Ok(())
}

fn apply_base(url: &str, custom: bool, manual: bool) -> Result<String, String> {
    let next = normalize_base(url)
        .ok_or_else(|| "线路地址无效（需要纯 HTTPS 站点地址，禁止内网）".to_string())?;
    if !custom
        && !crate::lines::is_fixed(&next)
        && !crate::lines::is_trusted_mirror(&next)
        && !crate::lines::is_cached_mirror(&next)
        /* 3.0.22：本次进程里**探活通过**的候选也允许（内置种子就在这一档）。
           只影响「能不能当线路用」，凭据信任仍只看 `trusted_auth_origin`。 */
        && !crate::lines::is_verified_candidate(&next)
    {
        return Err("线路不在固定线路或可信发布页清单中".into());
    }
    let mut current = BASE.write().map_err(|_| "线路设置锁失败")?;
    let previous = current.base.clone();
    let file = BASE_FILE.read().map_err(|_| "线路配置锁失败")?;
    save_line(&mut current, LineConfig { base: next.clone(), custom: custom && next != DEFAULT_BASE, manual: manual && next != DEFAULT_BASE }, file.as_deref())?;
    drop(current);
    if previous != next {
        crate::playback_log::record(
            "line.changed",
            json!({
                "previous_host": url::Url::parse(&previous).ok().and_then(|u| u.host_str().map(str::to_owned)),
                "line_host": url::Url::parse(&next).ok().and_then(|u| u.host_str().map(str::to_owned)),
            }),
        );
    }
    Ok(next)
}

pub const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 手动指定代理（排查 / 公司内网用）：`HGUOX_PROXY=http://127.0.0.1:7897`。
/// 不设时交给 reqwest 的 `system-proxy` 探测（注册表 + 环境变量）。
fn proxy_override() -> Option<String> {
    crate::env::var("PROXY")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 进程环境变量里有没有代理（reqwest 的 `system-proxy` 会自己读这些，不重复应用）。
fn env_proxy_set() -> bool {
    ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"]
        .iter()
        .any(|key| std::env::var(key).ok().is_some_and(|v| !v.trim().is_empty()))
}

/// 应用层最终采用的显式代理（不含环境变量——那部分交给 reqwest）。
/// 优先级：`HGUOX_PROXY` > 进程环境变量（reqwest 处理）> Linux GNOME gsettings。
fn system_explicit_proxy() -> Option<String> {
    if let Some(p) = proxy_override() {
        return Some(p);
    }
    if env_proxy_set() {
        return None;
    }
    gnome_proxy()
}

#[cfg(target_os = "linux")]
fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// 读 GNOME 系统代理配置（gsettings）。gsettings 不存在 / schema 缺失时返回 None。
#[cfg(target_os = "linux")]
fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    let out = std::process::Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(unquote(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(target_os = "linux")]
fn format_proxy_url(scheme: &str, host: &str, port: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    format!("{scheme}://{host}:{port}")
}

/// Linux 桌面（GNOME）的固定手动代理：`mode=manual` 时取 http，为空再试 socks。
/// PAC（mode=auto）不支持，返回 None。
#[cfg(target_os = "linux")]
fn gnome_proxy() -> Option<String> {
    if gsettings_get("org.gnome.system.proxy", "mode").as_deref() != Some("manual") {
        return None;
    }
    let http_host = gsettings_get("org.gnome.system.proxy.http", "host").unwrap_or_default();
    let http_port = gsettings_get("org.gnome.system.proxy.http", "port").unwrap_or_default();
    if !http_host.is_empty() && !http_port.is_empty() {
        return Some(format_proxy_url("http", &http_host, &http_port));
    }
    let socks_host = gsettings_get("org.gnome.system.proxy.socks", "host").unwrap_or_default();
    let socks_port = gsettings_get("org.gnome.system.proxy.socks", "port").unwrap_or_default();
    if !socks_host.is_empty() && !socks_port.is_empty() {
        return Some(format_proxy_url("socks5", &socks_host, &socks_port));
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn gnome_proxy() -> Option<String> {
    None
}

/// Windows 系统代理：读 `HKCU\...\Internet Settings`，`ProxyEnable=1` 且 `ProxyServer`
/// 非空即视为已启用。reqwest 已开 `system-proxy` 会自动按注册表走，这里只返回 bool。
#[cfg(target_os = "windows")]
fn windows_proxy_enabled() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
    else {
        return false;
    };
    let enabled: u32 = match key.get_value("ProxyEnable") {
        Ok(v) => v,
        Err(_) => return false,
    };
    if enabled != 1 {
        return false;
    }
    key.get_value::<String, _>("ProxyServer")
        .is_ok_and(|server| !server.trim().is_empty())
}

#[cfg(not(target_os = "windows"))]
fn windows_proxy_enabled() -> bool {
    false
}

/// macOS 系统代理：`scutil --proxy` 输出里 HTTP/HTTPS/SOCKS 任一项 Enable=1 即视为已启用。
#[cfg(target_os = "macos")]
fn macos_proxy_enabled() -> bool {
    let Ok(out) = std::process::Command::new("scutil").arg("--proxy").output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    ["HTTPEnable", "HTTPSEnable", "SOCKSEnable"]
        .iter()
        .any(|key| {
            text.lines().any(|line| {
                let mut parts = line.splitn(2, ':');
                parts.next().map(str::trim) == Some(*key)
                    && parts.next().map(|value| value.trim() == "1").unwrap_or(false)
            })
        })
}

#[cfg(not(target_os = "macos"))]
fn macos_proxy_enabled() -> bool {
    false
}

/// 操作系统级系统代理是否已启用（Windows 注册表 / macOS scutil / Linux GNOME），只报 bool。
fn system_proxy_enabled() -> bool {
    windows_proxy_enabled() || macos_proxy_enabled() || gnome_proxy().is_some()
}

/// 按**当前**系统代理设置新建一个客户端。
///
/// 注意：reqwest 的 `system-proxy` 只在构建时读一次注册表 / 环境变量。代理软件被关掉后，
/// 旧客户端仍会往 `127.0.0.1:7897` 建隧道，症状是满屏 `tunnel error: failed to create
/// underlying connection`（浏览器却是通的，因为它每次都重读系统代理）。所以这里允许重建。
fn build_client(host: &str, addrs: &[SocketAddr], route: &ProxyRoute) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .gzip(true)
        .brotli(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90));
    if !addrs.is_empty() {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    if route.mode == crate::proxy::Mode::Off {
        builder = builder.no_proxy();
    } else if let Some(proxy) = &route.explicit {
        let proxy = reqwest::Proxy::all(proxy).map_err(|_| "代理配置无效（已隐藏原始值）")?;
        builder = builder.no_proxy().proxy(proxy);
    }
    builder.build().map_err(|_| "无法创建 HTTP 客户端".to_string())
}

/// One immutable selection is used for DNS, cache identity and client creation.
/// An in-flight request may finish on its old route; it cannot populate the new
/// configuration's cache entry after the user saves a different proxy.
struct ProxyRoute {
    mode: crate::proxy::Mode,
    explicit: Option<String>,
    active: bool,
    generation: u64,
}

impl ProxyRoute {
    fn for_config(config: &crate::proxy::Config, target: &url::Url) -> Self {
        use crate::proxy::Mode;
        let explicit = match config.mode {
            Mode::Off => None,
            Mode::Custom => Some(config.url.clone()),
            Mode::System => system_explicit_proxy(),
        };
        let active = match config.mode {
            Mode::Off => false,
            Mode::Custom => true,
            Mode::System => explicit.is_some() || system_proxy_routes_target(target),
        };
        Self { mode: config.mode, explicit, active, generation: CLIENT_GENERATION.load(Ordering::Acquire) }
    }

    fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.mode.hash(&mut hash);
        self.explicit.hash(&mut hash);
        hash.finish()
    }

    fn label(&self) -> String {
        if self.mode == crate::proxy::Mode::Off {
            "direct".into()
        } else if let Some(proxy) = &self.explicit {
            redact_proxy(proxy)
        } else if self.active {
            "system".into()
        } else {
            "direct".into()
        }
    }
}

static CLIENT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
// Rebuilding HTTP clients for a probe does not change the media transport.
// Only a different effective configuration invalidates completed media caches.
static MEDIA_CONFIG_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MEDIA_CONFIG_FINGERPRINT: Lazy<Mutex<Option<u64>>> = Lazy::new(|| Mutex::new(None));
const CLIENT_TTL: Duration = Duration::from_secs(300);
type ClientCache = HashMap<String, (Instant, Arc<reqwest::Client>)>;
static CLIENTS: Lazy<Mutex<ClientCache>> = Lazy::new(|| Mutex::new(HashMap::new()));
static MEDIA_DNS_ROUTES: Lazy<Mutex<crate::media_dns::Routes>> =
    Lazy::new(|| Mutex::new(crate::media_dns::Routes::default()));

/// Immutable transport identity captured when a media single-flight starts.
///
/// Only an effective line/proxy/security change increments `generation`.
/// Routine connection/DNS refreshes leave completed media caches usable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RequestScope {
    pub(crate) strict: bool,
    pub(crate) generation: u64,
}

pub(crate) fn request_scope() -> RequestScope {
    RequestScope {
        strict: network_policy::strict_security(),
        generation: MEDIA_CONFIG_GENERATION.load(Ordering::Acquire),
    }
}

fn media_config_fingerprint(
    origin: &str,
    strict: bool,
    config: &crate::proxy::Config,
    system_proxy: u64,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    origin.hash(&mut hash);
    strict.hash(&mut hash);
    config.mode.hash(&mut hash);
    match config.mode {
        crate::proxy::Mode::Custom => config.url.hash(&mut hash),
        crate::proxy::Mode::System => system_proxy.hash(&mut hash),
        crate::proxy::Mode::Off => {}
    }
    hash.finish()
}

/// Snapshot system settings only when rebuilding clients, never per segment.
/// Values (including proxy credentials) are hashed in memory and never logged.
fn system_proxy_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    proxy_override().hash(&mut hash);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
        name.hash(&mut hash);
        std::env::var_os(name).hash(&mut hash);
    }
    #[cfg(target_os = "linux")]
    system_explicit_proxy().hash(&mut hash);
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    format!("{:?}", hyper_util::client::proxy::matcher::Matcher::from_system()).hash(&mut hash);
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        {
            key.get_value::<u32, _>("ProxyEnable").ok().hash(&mut hash);
            key.get_value::<String, _>("ProxyServer").ok().hash(&mut hash);
            key.get_value::<String, _>("ProxyOverride").ok().hash(&mut hash);
        }
    }
    hash.finish()
}

fn update_media_generation(
    previous: &mut Option<u64>,
    fingerprint: u64,
    generation: &std::sync::atomic::AtomicU64,
) {
    if *previous != Some(fingerprint) {
        *previous = Some(fingerprint);
        generation.fetch_add(1, Ordering::AcqRel);
    }
}

fn refresh_media_scope() {
    if let Ok(mut previous) = MEDIA_CONFIG_FINGERPRINT.lock() {
        let config = crate::proxy::snapshot();
        let system_proxy = if config.mode == crate::proxy::Mode::System {
            system_proxy_fingerprint()
        } else {
            0
        };
        let fingerprint = media_config_fingerprint(&base(), network_policy::strict_security(), &config, system_proxy);
        update_media_generation(&mut previous, fingerprint, &MEDIA_CONFIG_GENERATION);
    }
}

fn cached_client(cache: &ClientCache, key: &str, now: Instant) -> Option<Arc<reqwest::Client>> {
    cache
        .get(key)
        .filter(|(expires, _)| now < *expires)
        .map(|(_, http)| http.clone())
}

/// 缓存按模式、主机和端口隔离；有效期内仅复用已经检查并固定地址的客户端。
/// 到期后重新检查全部 DNS 答案，不使用旧连接绕过新的目标检查。
async fn client_for(raw: &str) -> Result<(url::Url, Arc<reqwest::Client>), String> {
    client_for_dns(raw, false).await
}

/// Keep Apple's existing per-target NO_PROXY/per-scheme/system matching.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn system_proxy_routes_target(target: &url::Url) -> bool {
    crate::apple_proxy::routes_target(
        &hyper_util::client::proxy::matcher::Matcher::from_system(),
        target.as_str(),
    )
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn system_proxy_routes_target(_target: &url::Url) -> bool {
    env_proxy_set() || windows_proxy_enabled()
}

fn proxy_active(target: &url::Url) -> bool {
    ProxyRoute::for_config(&crate::proxy::snapshot(), target).active
}

fn client_key(strict: bool, host: &str, port: u16, public_dns: bool, route: &ProxyRoute) -> String {
    format!("{strict}:{host}:{port}:{public_dns}:{}:{:x}:{}", route.active, route.fingerprint(), route.generation)
}

async fn resolve_doh_fallback(
    host: &str,
    port: u16,
    route: &ProxyRoute,
    strict: bool,
) -> Result<(crate::media_dns::Resolution, &'static str), String> {
    /* 5 分钟内的 DoH 结果直接复用：被污染的网络里每次解析都是一次赌，
       缓存住正确地址，一个页面十几个请求就不用反复赌。 */
    if let Some(addrs) = crate::media_dns::cache_get(host, port) {
        return Ok((
            crate::media_dns::Resolution { addresses: addrs, ttl: Duration::from_secs(300) },
            "doh-cache",
        ));
    }
    let mut last_error: String;
    let ali = build_client(crate::media_dns::HOST, &crate::media_dns::BOOTSTRAP, route)?;
    match crate::media_dns::resolve(&ali, host, port).await {
        Ok(resolution) if network_policy::check_addresses_with_mode(&resolution.addresses, strict).is_ok() => {
            crate::media_dns::cache_put(host, port, &resolution.addresses);
            return Ok((resolution, "doh-ali"));
        }
        Ok(_) => last_error = "阿里 DoH 返回内网/保留地址".into(),
        Err(error) => last_error = error,
    }
    /* 腾讯 DoH：和阿里不在一条链路上，阿里被拦时常常还能用。 */
    if let Ok(pubdns) = build_client(crate::media_dns::PUB_HOST, &crate::media_dns::PUB_BOOTSTRAP, route) {
        match crate::media_dns::resolve_pub(&pubdns, host, port).await {
            Ok(resolution) if network_policy::check_addresses_with_mode(&resolution.addresses, strict).is_ok() => {
                crate::media_dns::cache_put(host, port, &resolution.addresses);
                return Ok((resolution, "doh-pub"));
            }
            Ok(_) => last_error = "腾讯 DoH 返回内网/保留地址".into(),
            Err(error) => last_error = error,
        }
    }
    let cf = build_client(crate::media_dns::CF_HOST, &crate::media_dns::CF_BOOTSTRAP, route)?;
    match crate::media_dns::resolve_cloudflare(&cf, host, port).await {
        Ok(resolution) => {
            network_policy::check_addresses_with_mode(&resolution.addresses, strict)?;
            crate::media_dns::cache_put(host, port, &resolution.addresses);
            Ok((resolution, "doh-cf"))
        }
        Err(error) => Err(if last_error.is_empty() { error } else { format!("{last_error}；{error}") }),
    }
}

/// 最近一次给某个 host 定下的「最终连接地址」与来源，诊断用（不含查询内容）。
static RESOLUTION_SOURCE: Lazy<Mutex<HashMap<String, (Instant, &'static str, Vec<SocketAddr>)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn remember_resolution(host: &str, source: &'static str, addrs: &[SocketAddr]) {
    let Ok(mut map) = RESOLUTION_SOURCE.lock() else { return };
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(host.to_string(), (Instant::now(), source, addrs.to_vec()));
}

/// 某个 host 上一次实际使用的解析结果：`{ source, addrs, age_ms }`。
pub fn resolution_source(host: &str) -> Value {
    let Ok(map) = RESOLUTION_SOURCE.lock() else { return Value::Null };
    match map.get(host) {
        Some((at, source, addrs)) => json!({
            "source": source,
            "addrs": addrs.iter().map(|addr| addr.ip().to_string()).collect::<Vec<_>>(),
            "age_ms": at.elapsed().as_millis() as u64,
        }),
        None => json!({}),
    }
}

async fn client_for_dns(raw: &str, public_dns: bool) -> Result<(url::Url, Arc<reqwest::Client>), String> {
    let strict = network_policy::strict_security();
    let target = network_policy::parse_target_with_mode(raw, strict)?;
    let host = target.host_str().ok_or("目标缺少主机名")?;
    let port = target.port_or_known_default().ok_or("目标端口无效")?;
    let route = ProxyRoute::for_config(&crate::proxy::snapshot(), &target);
    let proxy = route.active;
    let key = client_key(strict, host, port, public_dns, &route);
    {
        let cache = CLIENTS.lock().map_err(|_| "HTTP 客户端锁失败")?;
        if let Some(http) = cached_client(&cache, &key, Instant::now()) {
            return Ok((target, http));
        }
    }
    let (addrs, ttl, dns_source) = if proxy {
        // 有代理：跳过本地解析与 IP 校验，addrs 留空，域名交给代理。
        (Vec::new(), CLIENT_TTL, "proxy")
    } else if public_dns {
        let (resolution, source) = resolve_doh_fallback(host, port, &route, strict).await?;
        (resolution.addresses, CLIENT_TTL.min(resolution.ttl), source)
    } else if strict {
        if doh_first(host) {
            /* 先 DoH：小米九实测，镜像域名被污染到 Dropbox 段时，只有 DoH 才拿得到
               CloudFront 真地址；拿到真地址后同一个域名是通的。 */
            match resolve_doh_fallback(host, port, &route, strict).await {
                Ok((resolution, source)) => (resolution.addresses, CLIENT_TTL.min(resolution.ttl), source),
                Err(_) => match network_policy::resolve_target(&target, strict).await {
                    Ok(addrs) => (addrs, CLIENT_TTL, "system"),
                    Err(err) => return Err(err),
                },
            }
        } else {
            match network_policy::resolve_target(&target, strict).await {
                Ok(addrs) => (addrs, CLIENT_TTL, "system"),
                Err(err)
                    if target.scheme() == "https"
                        && matches!(target.host(), Some(url::Host::Domain(_))) =>
                {
                    // 系统 DNS 超时、失败或被运营商/路由器污染为 127.0.0.1 / 0.0.0.0 / 私网黑洞地址时，
                    // 自动回退加密 DoH（阿里 + 腾讯 + Cloudflare）获取真实公网地址；DoH 结果仍经过严格公网 IP 校验。
                    match resolve_doh_fallback(host, port, &route, strict).await {
                        Ok((resolution, source)) => (resolution.addresses, CLIENT_TTL.min(resolution.ttl), source),
                        Err(_) => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            }
        }
    } else {
        (Vec::new(), CLIENT_TTL, "relaxed")
    };
    remember_resolution(host, dns_source, &addrs);
    let http = Arc::new(build_client(host, &addrs, &route)?);
    let now = Instant::now();
    let mut cache = CLIENTS.lock().map_err(|_| "HTTP 客户端锁失败")?;
    // 同时到达的请求可能已完成解析；不延长已有结果的有效期。
    let http = cached_client(&cache, &key, now).unwrap_or(http);
    if !cache.get(&key).is_some_and(|(expires, _)| now < *expires) {
        cache.retain(|_, (expires, _)| now < *expires);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, (now + ttl, http.clone()));
    }
    Ok((target, http))
}

pub fn refresh_client() {
    // A periodic main-site probe can rebuild clients without changing proxy or
    // line. Preserve KEY/SEG caches unless the actual configuration changed.
    refresh_media_scope();
    // Builders still resolving DNS must not repopulate the new generation.
    CLIENT_GENERATION.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut cache) = CLIENTS.lock() {
        cache.clear();
    }
    if let Ok(mut routes) = MEDIA_DNS_ROUTES.lock() {
        *routes = crate::media_dns::Routes::default();
    }
    /* 换代理/换线路之后，5 分钟内的 DoH 缓存也该作废：新路径可能走另一张网络。 */
    crate::media_dns::cache_clear();
}

/// 不可信 GET 的统一入口；自动重定向被关闭，每一跳重新检查 URL、DNS 并固定解析地址。
pub async fn get(
    raw: &str,
    timeout: Duration,
    accept: Option<&str>,
    referer: Option<&str>,
) -> Result<reqwest::Response, String> {
    get_with_dns(raw, timeout, accept, referer, false, None).await
}

/// 同 [`get`]，但强制走加密 DoH 解析。
/// 发布页域名在国内会被污染成**公网** Facebook 段，系统 DNS 的答案看起来「合法」，
/// 只有 DoH 才拿得到真地址。
pub async fn get_public_dns(
    raw: &str,
    timeout: Duration,
    accept: Option<&str>,
    referer: Option<&str>,
) -> Result<reqwest::Response, String> {
    get_with_dns(raw, timeout, accept, referer, true, None).await
}

/// 同 [`get`]，但只取前 `bytes` 字节（`Range: bytes=0-(bytes-1)`）。
///
/// 给「这个域名通不通」这类探测用：判断可达性不必下载整张图。
pub async fn get_range(raw: &str, timeout: Duration, bytes: u64) -> Result<reqwest::Response, String> {
    let range = format!("bytes=0-{}", bytes.saturating_sub(1));
    get_with_dns(raw, timeout, None, None, false, Some(range.as_str())).await
}

async fn get_with_dns(
    raw: &str,
    timeout: Duration,
    accept: Option<&str>,
    referer: Option<&str>,
    public_dns: bool,
    range: Option<&str>,
) -> Result<reqwest::Response, String> {
    tokio::time::timeout(timeout, async {
        let policy_error = |phase: &str, error: String| {
            crate::playback_log::record("network.target_failed", json!({"resource": crate::playback_log::resource_id(raw), "phase": phase, "error_kind": crate::playback_log::error_kind(&error)}));
            error
        };
        let mut next = network_policy::parse_target(raw).map_err(|e| policy_error("parse", e))?;
        for hop in 0..=5 {
            let resolving = Instant::now();
            let (target, http) = client_for_dns(next.as_str(), public_dns).await.map_err(|e| policy_error("dns_or_client", e))?;
            crate::playback_log::record("network.target_ready", json!({"resource": crate::playback_log::resource_id(raw), "target_resource": crate::playback_log::resource_id(target.as_str()), "dns_or_client_ms": resolving.elapsed().as_millis() as u64, "hop": hop}));
            let mut request = http.get(target.clone()).timeout(timeout);
            if let Some(value) = accept {
                request = request.header("Accept", value);
            }
            if let Some(value) = referer {
                request = request.header("Referer", value);
            }
            if let Some(value) = range {
                // 分片透传：只要客户端的这一段，别让客户端库擅自解压后再算偏移。
                request = request.header("Range", value).header("Accept-Encoding", "identity");
            }
            let response = request.send().await.map_err(|e| err_text(&e))?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            if hop == 5 {
                return Err("重定向次数超过限制".into());
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or("重定向缺少有效 Location")?;
            next = network_policy::redirect_target(&target, location).map_err(|e| policy_error("redirect", e))?;
            crate::playback_log::record("network.redirect", json!({"resource": crate::playback_log::resource_id(raw), "from": crate::playback_log::resource_id(target.as_str()), "to": crate::playback_log::resource_id(next.as_str()), "status": response.status().as_u16(), "hop": hop + 1}));
        }
        Err("重定向次数超过限制".into())
    })
    .await
    .map_err(|_| "请求超时".to_string())?
}

/// 只返回代理的协议/主机/端口；解析失败时隐藏整个值，绝不回传认证或查询参数。
pub fn redact_proxy(raw: &str) -> String {
    let parsed = url::Url::parse(raw.trim())
        .ok()
        .filter(|u| u.host_str().is_some());
    match parsed {
        Some(url) => {
            let mut safe = format!("{}://{}", url.scheme(), url.host_str().unwrap());
            if let Some(port) = url.port() {
                safe.push_str(&format!(":{port}"));
            }
            safe
        }
        None => "[已配置，原始值已隐藏]".into(),
    }
}

/// 看起来像代理 / 隧道问题（而不是目标站点本身不可达）。
pub fn is_proxy_error(e: &str) -> bool {
    let e = e.to_ascii_lowercase();
    e.contains("tunnel") || e.contains("proxy")
}

static LAST_HEAL: Lazy<std::sync::Mutex<Option<Instant>>> =
    Lazy::new(|| std::sync::Mutex::new(None));

/// 请求失败后按需重建客户端：代理隧道错误、连接被拒 / 超时都算「网络环境可能变了」。
/// 3 秒内只重建一次，批量探测不会反复重建。
pub fn heal_client(reason: &str) {
    let connectish = reason.contains("Connect")
        || reason.contains("timed out")
        || reason.contains("refused")
        || reason.contains("dns");
    if !is_proxy_error(reason) && !connectish {
        return;
    }
    let mut last = match LAST_HEAL.lock() {
        Ok(l) => l,
        Err(_) => return,
    };
    if let Some(t) = *last {
        if t.elapsed() < Duration::from_secs(3) {
            return;
        }
    }
    *last = Some(Instant::now());
    drop(last);
    refresh_client();
}

/// reqwest 的 `Display` 只有「error sending request for url (...)」，
/// 真正的原因（dns error / connection refused / invalid peer certificate）
/// 藏在 `source()` 链里。展开成一行，界面和 debug.log 才有排查价值。
pub fn err_text(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        let t = s.to_string();
        if !t.is_empty() && !out.contains(&t) {
            out.push_str(" ← ");
            out.push_str(&t);
        }
        src = s.source();
    }
    redact_error_proxy_auth(&out)
}

/// Transport source chains are not guaranteed to redact proxy userinfo or signed
/// query parameters. Remove userinfo and query strings from embedded URLs while
/// keeping hosts, paths and useful failure details.
///
/// 上游 5ecfaee 的加固点：CDN 播放地址常带签名（`?token=...&expires=...`），
/// 报错文本一旦原样进日志/剪贴板就等于把签名泄出去；这里连 query 和 fragment 一起砍掉。
fn redact_error_proxy_auth(message: &str) -> String {
    let mut output = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(separator) = rest.find("://") {
        let authority_start = separator + 3;
        output.push_str(&rest[..authority_start]);
        rest = &rest[authority_start..];
        let authority_end = rest.find(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '?' | '#' | '\'' | '"' | '<' | '>' | ')' | ';'))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at) = authority.rfind('@') {
            output.push_str("[redacted]@");
            output.push_str(&authority[at + 1..]);
        } else {
            output.push_str(authority);
        }
        rest = &rest[authority_end..];
        let url_end = rest.find(|ch: char| ch.is_whitespace() || matches!(ch, '\'' | '"' | '<' | '>' | ')' | ';')).unwrap_or(rest.len());
        let tail = &rest[..url_end];
        output.push_str(tail.split(['?', '#']).next().unwrap_or(tail));
        rest = &rest[url_end..];
    }
    output.push_str(rest);
    output
}

#[cfg(test)]
fn dns_summary(addrs: impl IntoIterator<Item = SocketAddr>) -> Value {
    let mut ips: Vec<_> = addrs.into_iter().map(|addr| addr.ip()).collect();
    ips.sort_unstable();
    ips.dedup();
    let has_fake_ip = ips.iter().copied().any(network_policy::is_fake_ip);
    json!({ "count": ips.len(), "has_fake_ip": has_fake_ip })
}

/// IPv4 地址分类。诊断要能回答「解析到的是正常公网，还是被投毒/被接管」。
fn ipv4_kind(o: [u8; 4]) -> &'static str {
    let v4 = std::net::Ipv4Addr::from(o);
    if v4.is_loopback() {
        "loopback"
    } else if o == [0, 0, 0, 0] {
        "unspecified"
    } else if network_policy::is_fake_ip(std::net::IpAddr::V4(v4)) {
        // Clash / Surge / Shadowrocket 系 TUN 的 fake-ip 网段：TUN 一关这个地址就不可路由。
        "fake_ip"
    } else if v4.is_private() {
        "private"
    } else if v4.is_link_local() {
        "link_local"
    } else if v4.is_broadcast() {
        "broadcast"
    } else {
        "public"
    }
}

fn ip_kind(ip: std::net::IpAddr) -> &'static str {
    match ip {
        std::net::IpAddr::V4(v4) => ipv4_kind(v4.octets()),
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() {
                "loopback"
            } else if v6.is_unspecified() {
                "unspecified"
            } else if network_policy::is_fake_ip(std::net::IpAddr::V6(v6)) {
                "fake_ip"
            } else if let Some(v4) = v6.to_ipv4_mapped() {
                ipv4_kind(v4.octets())
            } else {
                "public"
            }
        }
    }
}

/// DNS 报告：数量 / 耗时 / 地址种类 / 是否 fake-ip。
///
/// **只把可疑地址原样列出**（回环、内网、保留段、fake-ip），公网答案只给数量——
/// 贴到公开 issue 里也不必泄露完整解析结果，但「被投毒到 127.0.0.1」这类
/// 一眼就能看见。
fn dns_report(addrs: &[SocketAddr], ms: u128) -> Value {
    let mut ips: Vec<std::net::IpAddr> = addrs.iter().map(|a| a.ip()).collect();
    ips.sort_unstable();
    ips.dedup();
    let mut kinds: Vec<&str> = ips.iter().map(|ip| ip_kind(*ip)).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let suspicious: Vec<String> = ips
        .iter()
        .filter(|ip| ip_kind(**ip) != "public")
        .map(|ip| ip.to_string())
        .collect();
    json!({
        "ms": ms as u64,
        "count": ips.len(),
        "has_fake_ip": kinds.contains(&"fake_ip"),
        "kinds": kinds,
        "suspicious": suspicious,
    })
}

/// 独立 TCP socket 探测不使用应用层 HTTP 代理；内核 VPN/TUN 仍可能接管它。
async fn tcp_probe(addr: Option<SocketAddr>, timeout: Duration) -> Value {
    let Some(addr) = addr else {
        return json!({
            "mode": "direct_socket",
            "proxy_bypassed": true,
            "skipped": true,
            "reason": "没有可用的解析结果",
        });
    };
    let started = Instant::now();
    let family = if addr.is_ipv4() { "IPv4" } else { "IPv6" };
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
        Ok(Ok(_)) => json!({
            "mode": "direct_socket",
            "proxy_bypassed": true,
            "family": family,
            "addr": addr.to_string(),
            "ok": true,
            "ms": started.elapsed().as_millis() as u64,
        }),
        Ok(Err(e)) => json!({
            "mode": "direct_socket",
            "proxy_bypassed": true,
            "family": family,
            "addr": addr.to_string(),
            "ok": false,
            "ms": started.elapsed().as_millis() as u64,
            "error": e.to_string(),
        }),
        Err(_) => json!({
            "mode": "direct_socket",
            "proxy_bypassed": true,
            "family": family,
            "addr": addr.to_string(),
            "ok": false,
            "timeout": true,
            "ms": timeout.as_millis() as u64,
            "error": "连接超时（SYN 无响应）",
        }),
    }
}

/// HTTP 探测反映 App 实际请求路径；TCP 探测是独立 socket，不能据此覆盖 HTTP 结果。
fn verdict(dns: &Value, tcp: &Value, http: &Value) -> (&'static str, String, Vec<String>) {
    let dns_err = dns.get("error").and_then(|v| v.as_str());
    let fake = dns.get("has_fake_ip").and_then(|v| v.as_bool()).unwrap_or(false);
    let kinds = dns.get("kinds").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let suspicious = dns.get("suspicious").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let status = http.get("status").and_then(|v| v.as_u64());
    let http_err = http.get("error").and_then(|v| v.as_str()).unwrap_or("");
    let tcp_ok = tcp.get("ok").and_then(|v| v.as_bool());
    let proxy_configured = http
        .get("proxy_configured")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    // 实际 HTTP 响应优先；TCP 探测可能走不同路径（例如应用请求经 GNOME 代理）。
    if let Some(code @ 200..=399) = status {
        if dns_err.is_some() {
            return (
                "dns_false_alarm",
                format!("DNS 探测异常，但应用 HTTP 请求已成功（HTTP {code}）"),
                vec![],
            );
        }
        if fake {
            return (
                "ok_proxy",
                format!("DNS 由代理/TUN 接管，应用 HTTP 请求正常（HTTP {code}）"),
                vec![],
            );
        }
        if proxy_configured || tcp_ok == Some(false) {
            let direct_note = if tcp_ok == Some(false) {
                "；独立直连 TCP 探测失败，不影响这次成功的请求"
            } else {
                ""
            };
            return (
                "ok_proxy",
                format!("应用 HTTP 请求已成功（HTTP {code}{direct_note}）"),
                vec![],
            );
        }
        if kinds.iter().any(|kind| {
            matches!(kind.as_str(), Some("loopback" | "unspecified" | "private"))
        }) {
            return (
                "dns_hijack",
                format!("DNS 返回了非公网地址，但应用 HTTP 请求已成功（HTTP {code}）"),
                vec!["检查本机 DNS、VPN/TUN 和代理设置是否符合预期".into()],
            );
        }
        return (
            "ok",
            format!("连通正常（HTTP {code}），线路可用"),
            vec![],
        );
    }

    // 收到 HTTP 错误状态也表示请求路径已到达 HTTP 服务，不能归因于直连 TCP 探测。
    if let Some(code) = status {
        return (
            "http_status",
            format!("应用 HTTP 请求收到服务端状态码 {code}"),
            vec!["确认账号或内容权限；若持续出现，请稍后重试".into()],
        );
    }

    // DNS 失败且没有可用的 HTTP 响应时再判 DNS 故障。
    if let Some(e) = dns_err.filter(|_| http_err.is_empty()) {
        if proxy_configured {
            return (
                "proxy_fail",
                format!("代理请求失败，且本机 DNS 探测也失败：{e}。无法仅凭这两项确定上游故障位置"),
                vec![
                    "确认本机代理服务正在运行，并检查当前代理节点".into(),
                    "连接代理后重试，或换网络对照".into(),
                ],
            );
        }
        return (
            "dns_fail",
            format!("域名解析失败：{e}"),
            vec![
                "关掉代理 / 加速器 / VPN 的 TUN 模式后重试（最常见的元凶）".into(),
                "换网络对比：Wi-Fi 与流量互切".into(),
                "安卓「私有 DNS」改为自动，或填 223.5.5.5 / 1.1.1.1".into(),
            ],
        );
    }
    if fake && http_err.is_empty() {
        return (
            "fake_ip",
            format!(
                "解析到 fake-ip（{}），DNS 流量被代理/TUN 接管；代理一断开这个地址不可路由",
                suspicious
                    .first()
                    .and_then(|v| v.as_str())
                    .unwrap_or("198.18.x.x")
            ),
            vec![
                "关掉 Clash / Surge 等代理的 TUN（增强）模式，或直接退出代理".into(),
                "若必须用代理，请保证代理常驻且节点稳定后再开 App".into(),
            ],
        );
    }
    if http_err.is_empty()
        && kinds
        .iter()
        .any(|k| matches!(k.as_str(), Some("loopback" | "unspecified" | "private")))
    {
        return (
            "dns_hijack",
            "解析结果落在回环 / 内网 / 保留地址，DNS 被劫持或线路被污染".into(),
            vec![
                "换一个 DNS（223.5.5.5、1.1.1.1）后重启 App".into(),
                "关闭省电模式或系统的「网络加速」类功能".into(),
            ],
        );
    }
    if !http_err.is_empty() {
        let lower = http_err.to_lowercase();
        if proxy_configured {
            let direct_note = if tcp_ok == Some(false) {
                "; 独立直连 TCP 探测也失败，但它绕过了应用 HTTP 代理"
            } else {
                ""
            };
            return (
                "proxy_fail",
                format!("应用 HTTP 请求经已配置代理失败：{http_err}{direct_note}"),
                vec![
                    "确认本机代理服务正在运行，并检查当前代理节点".into(),
                    "关闭代理的 HTTPS 解密功能后重试，或切换代理节点".into(),
                ],
            );
        }
        let certificate = lower.contains("certificate");
        let handshake = lower.contains("tls")
            || lower.contains("ssl")
            || lower.contains("handshake");
        return (
            if certificate {
                "tls_intercept"
            } else if handshake {
                "tls_fail"
            } else {
                "http_fail"
            },
            if certificate {
                format!("TLS 证书校验失败：{http_err}")
            } else if handshake {
                format!("HTTP TLS 握手失败：{http_err}；可能发生在代理、目标站点或中间网络，不能仅凭握手错误判定中间人拦截")
            } else if tcp_ok == Some(false) {
                format!("应用 HTTP 请求失败：{http_err}；独立直连 TCP 探测也失败，需要对照网络和代理路径继续定位")
            } else {
                format!("HTTP 请求失败：{http_err}")
            },
            if certificate {
                vec![
                    "检查代理的 HTTPS 解密设置和系统时间".into(),
                    "换一个网络或代理节点对照".into(),
                ]
            } else if handshake {
                vec![
                    "确认系统代理或 VPN/TUN 正常，并尝试更换代理节点".into(),
                    "换网络重试，区分目标站、代理和中间网络故障".into(),
                ]
            } else if tcp_ok == Some(false) {
                vec![
                    "检查路由器、VPN/TUN 和防火墙，再换网络对照".into(),
                    "不要仅凭直连 TCP 超时判断运营商阻断".into(),
                ]
            } else {
                vec!["稍后重试，或检查当前网络和代理设置".into()]
            },
        );
    }
    if tcp_ok == Some(false) {
        let timeout = tcp.get("timeout").and_then(|v| v.as_bool()).unwrap_or(false);
        return (
            if timeout { "tcp_timeout" } else { "tcp_refused" },
            if timeout {
                "DNS 正常，但独立直连 TCP socket 探测超时；这不能单独证明运营商或防火墙阻断".to_string()
            } else {
                format!(
                    "DNS 正常，但独立直连 TCP socket 探测失败：{}",
                    tcp.get("error").and_then(|v| v.as_str()).unwrap_or("未知原因")
                )
            },
            vec![
                "检查默认路由、VPN/TUN 和防火墙设置".into(),
                "换网络对照；TCP 探测不经过应用层 HTTP 代理".into(),
            ],
        );
    }
    ("unknown", "信息不足：HTTP 请求和 TCP 探测均未给出可归类结果".into(), vec![])
}

/// Editable URL is returned only to the settings form; effective is always redacted.
pub fn proxy_state() -> Value {
    let config = crate::proxy::snapshot();
    let target = url::Url::parse(&base()).expect("validated base");
    let route = ProxyRoute::for_config(&config, &target);
    let effective = if !route.active {
        None
    } else if let Some(explicit) = &route.explicit {
        Some(redact_proxy(explicit))
    } else {
        ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
            .iter().find_map(|key| std::env::var(key).ok().filter(|value| !value.trim().is_empty()))
            .map(|value| redact_proxy(&value))
            .or_else(|| Some("system".to_owned()))
    };
    json!({
        "mode": config.mode.as_str(), "url": config.url, "effective": effective,
        "system_proxy": system_proxy_enabled(), "env_proxy": env_proxy_set(),
    })
}

fn healthy_proxy_response(status: u16, body: &[u8]) -> bool {
    if status != 200 { return false; }
    serde_json::from_slice::<Value>(body).is_ok_and(|value| {
        value.get("status").and_then(Value::as_i64) == Some(1)
            && value.get("data").is_some_and(crate::lines::healthy_video_data)
    })
}

/// Probe the same anonymous edge envelope as line health, using an unsaved route.
/// A draft never mutates app settings or cached clients. Bound the whole request,
/// including DNS, redirects and body, and do not echo untrusted response text.
pub async fn test_proxy(mode: &str, url: &str) -> Value {
    let config = match crate::proxy::Config::for_test(mode, url) {
        Ok(config) => config,
        Err(error) => return json!({"ok": false, "ms": 0, "error": error}),
    };
    let origin = base();
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(8),
        probe_proxy_origin(&origin, &config, network_policy::strict_security())).await;
    let mut value = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => json!({"ok": false, "error": error}),
        Err(_) => json!({"ok": false, "error": "代理连通性测试超时（8 秒）"}),
    };
    value["ms"] = json!(started.elapsed().as_millis() as u64);
    value
}

async fn probe_proxy_origin(origin: &str, config: &crate::proxy::Config, strict: bool) -> Result<Value, String> {
    let mut next = network_policy::parse_target_with_mode(&format!("{origin}/api/public/request"), strict)?;
    let envelope = json!({ "method": "GET", "path": "/api/videos?page=1&size=1", "body": "", "content_type": "" });
    for hop in 0..=5 {
        let route = ProxyRoute::for_config(config, &next);
        let addresses = if strict && !route.active { network_policy::resolve_target(&next, strict).await? } else { Vec::new() };
        let client = build_client(next.host_str().ok_or("目标缺少主机名")?, &addresses, &route)?;
        let response = client.post(next.clone())
            .header("Accept", "application/json")
            .header("X-HG-Public-JSON", "1")
            .header("Referer", format!("{origin}/"))
            .json(&envelope).send().await.map_err(proxy_probe_error)?;
        let status = response.status().as_u16();
        if response.status().is_redirection() {
            if hop == 5 { return Err("重定向次数超过限制".into()) }
            let location = response.headers().get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok()).ok_or("重定向缺少有效 Location")?;
            next = edge_redirect_target(&next, status, location, true)?;
            continue;
        }
        if status != 200 {
            return Ok(json!({"ok": false, "status": status, "via": route.label(), "error": "视频接口返回错误状态码"}));
        }
        let mut response = response;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(proxy_probe_error)? {
            if body.len() + chunk.len() > 1024 * 1024 { return Err("视频接口响应超过测试大小限制".into()) }
            body.extend_from_slice(&chunk);
        }
        let ok = healthy_proxy_response(status, &body);
        return Ok(if ok {
            json!({"ok": true, "status": status, "via": route.label()})
        } else {
            json!({"ok": false, "status": status, "via": route.label(), "error": "接口未返回有效视频列表数据"})
        });
    }
    Err("重定向次数超过限制".into())
}

fn proxy_probe_error(error: reqwest::Error) -> String {
    // reqwest's nested transport errors can contain the configured proxy URL.
    // Report the useful category without copying a credential-bearing address.
    if error.is_timeout() { "代理连通性测试超时" }
    else if error.is_connect() { "代理或目标连接失败，请检查地址、认证信息和网络" }
    else if error.is_body() || error.is_decode() { "视频接口响应读取失败" }
    else { "代理连通性测试请求失败" }.into()
}

/// 网络自检：DNS / TCP / HTTP / 代理环境变量，用于远程定位「打不开」。
///
/// 结论直接给在 `verdict` / `summary` / `advice` 里，用户复制出去就能看懂。
pub async fn diagnose() -> Value {
    let cur = base();
    let host = url::Url::parse(&cur)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();

    // DNS：必须和真实请求走同一条解析路径（tokio lookup_host），
    // 否则会出现「诊断报解析失败、实际却打得开」的假阴性。
    let dns_started = Instant::now();
    let mut first_addr: Option<SocketAddr> = None;
    let mut system_ips: Vec<String> = Vec::new();
    let dns = if host.is_empty() {
        json!({ "error": "当前线路没有主机名" })
    } else {
        match tokio::time::timeout(
            Duration::from_secs(6),
            tokio::net::lookup_host((host.as_str(), 443u16)),
        )
        .await
        {
            Ok(Ok(iter)) => {
                let addrs: Vec<SocketAddr> = iter.collect();
                let ms = dns_started.elapsed().as_millis();
                first_addr = addrs.first().copied();
                system_ips = addrs.iter().map(|addr| addr.ip().to_string()).take(8).collect();
                dns_report(&addrs, ms)
            }
            Ok(Err(e)) => json!({
                "error": "DNS 解析失败",
                "detail": e.to_string(),
                "ms": dns_started.elapsed().as_millis() as u64,
            }),
            Err(_) => json!({
                "error": "DNS 解析超时",
                "timeout": true,
                "ms": 6000,
            }),
        }
    };

    // TCP 探测绕过应用 HTTP 代理；它的结果只表示 socket 直连路径，不代表 HTTP 路径。
    let tcp = tcp_probe(first_addr, Duration::from_secs(5)).await;

    let started = Instant::now();
    let proxy_configured = url::Url::parse(&cur)
        .ok()
        .is_some_and(|target| proxy_active(&target));
    let http = match get(&format!("{cur}/"), Duration::from_secs(20), None, None).await {
        Ok(r) => json!({
            "status": r.status().as_u16(),
            "proxy_configured": proxy_configured,
            "ms": started.elapsed().as_millis() as u64,
        }),
        Err(e) => json!({
            "kind": crate::playback_log::error_kind(&e),
            "error": e,
            "proxy_configured": proxy_configured,
            "ms": started.elapsed().as_millis() as u64,
        }),
    };

    let (code, summary, advice) = verdict(&dns, &tcp, &http);

    /* DoH 对照（3.0.14 B 节）：系统解析 vs 加密 DoH vs 实际连接地址。
       三者写进诊断报告，被污染的网络上一眼能看出「系统 DNS 说 A、DoH 说 B、我们用了 B」。 */
    let doh = if host.is_empty() {
        json!({})
    } else {
        match url::Url::parse(&format!("{cur}/")) {
            Ok(target) => {
                let route = ProxyRoute::for_config(&crate::proxy::snapshot(), &target);
                let strict_flag = network_policy::strict_security();
                match resolve_doh_fallback(&host, 443, &route, strict_flag).await {
                    Ok((resolution, source)) => {
                        let ips: Vec<String> = resolution
                            .addresses
                            .iter()
                            .map(|addr| addr.ip().to_string())
                            .take(8)
                            .collect();
                        let mismatch = !system_ips.is_empty()
                            && ips.iter().any(|ip| !system_ips.contains(ip));
                        json!({
                            "ok": true, "source": source, "addrs": ips,
                            "system_addrs": system_ips, "mismatch": mismatch,
                        })
                    }
                    Err(error) => json!({ "ok": false, "error": error, "system_addrs": system_ips }),
                }
            }
            Err(_) => json!({ "error": "当前线路地址无效" }),
        }
    };

    json!({
        "verdict": code,
        "summary": summary,
        "advice": advice,
        "base": cur,
        "host": host,
        "dns": dns,
        "doh": doh,
        "connect": resolution_source(&host),
        "line_health": crate::line_health::snapshot(),
        "failover_probe": crate::line_health::probe_log(),
        "tcp": tcp,
        "http": http,
        "env": {
            "HTTP_PROXY": std::env::var("HTTP_PROXY").ok().map(|p| redact_proxy(&p)),
            "HTTPS_PROXY": std::env::var("HTTPS_PROXY").ok().map(|p| redact_proxy(&p)),
            "ALL_PROXY": std::env::var("ALL_PROXY").ok().map(|p| redact_proxy(&p)),
            "NO_PROXY": std::env::var("NO_PROXY").ok().map(|_| "[已配置，列表已隐藏]"),
            "HGUOX_PROXY": proxy_override().map(|p| redact_proxy(&p)),
            "GNOME_PROXY": gnome_proxy().map(|p| redact_proxy(&p)),
            "system_proxy": system_proxy_enabled(),
            "app_proxy_mode": crate::proxy::mode().as_str(),
            "app_proxy": crate::proxy::custom_url().as_deref().map(redact_proxy),
        },
        "runtime": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "ver": env!("CARGO_PKG_VERSION"),
        },
    })
}

fn retryable_error(error: &str) -> bool {
    if error == "401" {
        return false;
    }
    if let Some(status) = error
        .strip_prefix("HTTP ")
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse::<u16>().ok())
    {
        return matches!(status, 408 | 425 | 429 | 500..=599);
    }
    !matches!(
        crate::playback_log::error_kind(error),
        "https_downgrade_denied"
            | "private_address_denied"
            | "target_policy_denied"
            | "redirect_error"
    )
}

/// 只重试可能恢复的错误；404/权限错误/安全拒绝直接结束，避免无效等待。
/// 站点偶发 TLS 抖动；碰上代理隧道错误就先重建客户端再试
/// （代理软件开关后旧客户端会一直卡在 tunnel error 上）。
async fn with_retry<F, Fut, T>(retry: bool, mut f: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut last = String::from("network error");
    let attempts = if retry { 3 } else { 1 };
    for attempt in 0..attempts {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                if !retryable_error(&last) {
                    return Err(last);
                }
                heal_client(&last);
                if attempt + 1 < attempts {
                    tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
                }
            }
        }
    }
    Err(last)
}

// 只记录固定的操作类型，不写搜索词、账号、内容 ID 或查询参数。
fn edge_operation(path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or("");
    if path.starts_with("/api/videos/category/") {
        "category"
    } else if path.starts_with("/api/videos/") && path.ends_with("/play") {
        "play"
    } else if path == "/api/videos" {
        "feed"
    } else if path.starts_with("/api/videos/") {
        "video"
    } else if path == "/api/posts" {
        "posts"
    } else if path.starts_with("/api/posts/") {
        "post"
    } else if path.starts_with("/api/ranks/") {
        "rank"
    } else if path == "/api/search" {
        "search"
    } else if path.starts_with("/api/account/") {
        "account"
    } else {
        "other"
    }
}

/// 仅无请求体、无凭据的逻辑 GET 可以迁移网关；信封本身仍使用 POST。
fn edge_redirect_target(
    current: &url::Url,
    status: u16,
    location: &str,
    guest_get: bool,
) -> Result<url::Url, String> {
    if !guest_get || !matches!(status, 301 | 302 | 303) {
        return Err("业务接口重定向已拒绝".into());
    }
    network_policy::redirect_target(current, location)
}

/// 链路层失败的统一前缀。前端看到它就换线重试；`HTTP 4xx/5xx` 与业务错误不带。
pub const NETWORK_ERROR_PREFIX: &str = "NET:";

/* ── 冷启动首屏预算（3.0.20） ─────────────────────────────
 *
 * 真机事实（小米九 / 被墙网络）：首页请求打在被墙的主域上时，一次逻辑请求的 12 秒
 * 预算是「白白等满 12 秒」，而这段时间里用户只看到骨架 —— 5 次冷启动里有 4 次
 * 是靠后面的换线才拿到内容。
 *
 * 所以冷启动头几秒把单次请求的预算收紧（默认 4.5 秒）：被墙的线路尽快露馅，
 * 由前端「换线重试一次」接手；真实内容出现后前端立刻放开，恢复平时的 12 秒，
 * 免得 4G/弱网下单条慢请求被误判成线路挂了。
 */
static BOOT_BUDGET_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 平时（内容出现后）的单次逻辑请求预算。
const NORMAL_BUDGET_MS: u64 = 12_000;
/// 「首次连接」（冷启动期、还没成功过的 origin）预算的**下限 / 上限**。
///
/// 3.0.21/3.0.22 这里是一个固定值 1.5s（理由是「被墙的 huangguoai.com 是 TLS 级 RST，
/// 0.2s 就断」）。真机（小米九 / 2026-11-28 / W115）证明这个前提不成立：
/// 被墙的主域确实快失败，但**唯一能用的线路**在 CloudFront LAX 边缘上跑，
/// 单请求实测 0.78 / 2.10 / 3.05 秒（同族探活成功那次 1462ms）——
/// 1.5s 固定预算把能用的线路一起误杀，B 组同一 origin 连出
/// `ms=1501 err=timeout`、`ms=1501 err=timeout`、`ms=1340 ok`。
///
/// 所以改成**按实测 RTT 自适应**：`min(2 × RTT, 上限)`，下限 3s、上限 6s。
/// 快速失败（refused / TLS RST）本来就在 0.3s 内返回，短预算对它们没意义；
/// 需要保护的是「慢但能用」的那条线路。
const FIRST_CONNECT_FLOOR_MS: u64 = 3_000;
const FIRST_CONNECT_CEIL_MS: u64 = 6_000;
/// 预算 = RTT × 这个倍数（一次完整的信封请求 ≈ 2 个 RTT 量级，留一点余量）。
const FIRST_CONNECT_RTT_FACTOR: u64 = 2;

/// **探活**对「从没成功过」的 origin 用的固定短预算（3.0.22-c，需求区间 1.2–1.5s）。
///
/// 真机根因（小米九 / c6768be / 清数据冷启 ×5，首屏中位 6.22s）：自适应把首枪预算
/// 抬到 3–6 秒之后，**从没成功过的死族也吃这份长预算** —— 黑洞 origin 一次尝试挂满
/// 3–6 秒 ×2 次重试，4 条并发槽被死族占满，真正可用的族（`*.wsaditmwl.cc` /
/// `*.hvgbwwrxd.cc`）的探活只能排队。
///
/// 探活要回答的是「谁通」而不是「把内容拉回来」，死族 1.5 秒判死就够；
/// 长预算（自适应 3–6s）只留给**内容请求**（见 [`request_budget_for`]）。
/// 快失败（refused / TLS RST，0.1–0.3s）本来就不受这条约束影响。
const PROBE_NEVER_BUDGET_MS: u64 = 1_500;

/// 最近观察到的「成功请求耗时」（毫秒，进程内；0 = 还没有样本）。
///
/// 只记**成功**的请求：被墙线路的失败耗时（0.09–0.15s 的 refused）会把 RTT 估得虚低。
/// 更新规则是「移动最大值」：新样本取 max，历史值每次衰减 25% ——
/// 网络变快时预算能慢慢降回来，不会被历史上的一个慢样本永久钉在 6 秒。
static OBSERVED_RTT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 上次打日志时用的生效预算（`u64::MAX` = 还没打过）：只在值变化时写一行，避免刷屏。
static LOGGED_FIRST_BUDGET_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);

/// 记一次成功请求的耗时（`edge_inner` 收口时调用）。
fn note_observed_rtt(elapsed_ms: u64) {
    let prev = OBSERVED_RTT_MS.load(Ordering::Relaxed);
    OBSERVED_RTT_MS.store(moving_max(prev, elapsed_ms), Ordering::Relaxed);
}

/// 「移动最大值」：新样本与衰减 25% 的历史值取大（纯函数，便于钉住这条策略）。
fn moving_max(prev: u64, sample: u64) -> u64 {
    let decayed = prev - prev / 4;
    sample.max(decayed).min(60_000)
}

/// 当前观察到的 RTT（毫秒；0 = 还没有成功样本）。真机取证要读它。
pub fn observed_rtt_ms() -> u64 {
    OBSERVED_RTT_MS.load(Ordering::Relaxed)
}

/// 「首次连接」预算的实际生效值（毫秒）：`clamp(2 × RTT, 3s, 6s)`，无样本时取 3s。
pub fn first_connect_ms() -> u64 {
    first_connect_for(observed_rtt_ms())
}

/// RTT → 首屏预算（纯函数，单测钉这条换算）。
fn first_connect_for(rtt_ms: u64) -> u64 {
    if rtt_ms == 0 {
        return FIRST_CONNECT_FLOOR_MS;
    }
    rtt_ms
        .saturating_mul(FIRST_CONNECT_RTT_FACTOR)
        .clamp(FIRST_CONNECT_FLOOR_MS, FIRST_CONNECT_CEIL_MS)
}

/// 预算生效值变化时写一行 `[net] first budget=3000ms rtt=1462ms`（3.0.22-b）。
fn log_first_budget(ms: u64) {
    if LOGGED_FIRST_BUDGET_MS.swap(ms, Ordering::Relaxed) == ms {
        return;
    }
    crate::netlog::first_budget(ms, observed_rtt_ms());
}

/// 冷启动首屏预算（毫秒）；传 0 表示恢复常规预算。返回设置后的值。
pub fn set_boot_budget(ms: u64) -> u64 {
    BOOT_BUDGET_MS.store(ms.min(30_000), Ordering::Relaxed);
    ms.min(30_000)
}

pub fn boot_budget_ms() -> u64 {
    BOOT_BUDGET_MS.load(Ordering::Relaxed)
}

/// 单个 origin 的预算：冷启动期对「从没成功过」的 origin 压到自适应首屏预算，其余照旧。
pub fn request_budget_for(origin: &str) -> Duration {
    let ms = boot_budget_ms();
    if ms == 0 {
        return Duration::from_millis(NORMAL_BUDGET_MS);
    }
    let first = first_connect_ms();
    let capped = if crate::line_health::ever_succeeded(origin) {
        ms
    } else {
        log_first_budget(first);
        ms.min(first)
    };
    Duration::from_millis(capped)
}

/// 已经打过 `probe budget` 的 origin（每个 origin 每次进程只打一行，避免刷屏）。
static LOGGED_PROBE_BUDGET: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
    std::sync::Mutex::new(None);

/// 探活「从没成功过」的 origin 时打一行：`[net] probe budget=1500 reason=never-succeeded`。
fn log_probe_budget(origin: &str) {
    let first = {
        let mut slot = match LOGGED_PROBE_BUDGET.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.get_or_insert_with(std::collections::HashSet::new)
            .insert(origin.to_string())
    };
    if first {
        crate::netlog::probe_budget(PROBE_NEVER_BUDGET_MS, "never-succeeded");
    }
}

/// **探活**请求的预算（3.0.22-c）：从没成功过的 origin 固定短预算快速判死。
///
/// 与 [`request_budget_for`]（内容请求）分开是这次修复的核心：预算自适应到 3–6 秒
/// 保护的是「慢但能用」的线路，而死族（从没成功过的 origin）只需要确定它不通。
/// 两者共用一个值的结果就是死族把并发槽按 3–6 秒占满，可用族排队到 6 秒以上。
///
/// 成功过的 origin（本进程成功过，或磁盘上的 last_good）仍走自适应预算 ——
/// 它就是那条「慢但能用」的线路，不能用短预算把它误杀（W115 的教训）。
pub fn probe_budget_for(origin: &str) -> Duration {
    if crate::line_health::ever_succeeded(origin) {
        return request_budget_for(origin);
    }
    log_probe_budget(origin);
    Duration::from_millis(PROBE_NEVER_BUDGET_MS)
}

/* ── 首屏首枪的落点（3.0.22-c 第三刀） ─────────────────────
 *
 * 真机（`v3022b/n2.log`）：首屏第一条 `api_feed` 打在被墙的固定主域上，**等满 3000ms**
 * 才轮到换线；而同一时间内置种子的探活只要 1.4–2.0s 就能给出可用线路。
 * 前两刀（探活短预算 + 保留并发槽）把「死族占槽、种子排队」修掉之后，剩下的 3 秒
 * 就全花在这个首枪上，所以第三刀把它挪开：
 *   ① 首枪优先打到**已知可用候选**（探活成功过的 origin → 新鲜 last_good → 内置种子）；
 *   ② 没有候选时才打主域，且首枪只给 1.5s（不吃自适应 3–6s）。
 * 只在冷启动期（`net_boot_budget != 0`）、请求的是**固定主域**、且主域**从没成功过**时生效。
 */

/// 首屏首枪的落点决策结果（纯函数 [`first_shot_decision`] 的返回）。
#[derive(Debug, PartialEq, Eq)]
enum FirstShot {
    /// 不动：不是主域 / 主域成功过 / 不是首枪。
    Keep,
    /// 改道到这条候选。
    Redirect(String),
    /// 没有候选，只能打主域（首枪给短预算）。
    OnlyCandidate,
}

/// 首屏首枪怎么打（纯函数，单测钉住这条决策）。
fn first_shot_decision(
    main_requested: bool,
    main_known: bool,
    candidate: Option<String>,
) -> FirstShot {
    if !main_requested || main_known {
        return FirstShot::Keep;
    }
    match candidate {
        Some(candidate) => FirstShot::Redirect(candidate),
        None => FirstShot::OnlyCandidate,
    }
}

/// 已经试过并失败的「首枪候选」：别再拿同一条去浪费首屏时间。
static FIRST_SHOT_TRIED: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);
/// 上次打过的 `[net] first origin=…` 决策（只在变化时写一行）。
static LOGGED_FIRST_ORIGIN: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn first_shot_tried() -> Vec<String> {
    match FIRST_SHOT_TRIED.lock() {
        Ok(slot) => slot.clone().unwrap_or_default(),
        Err(poisoned) => poisoned.into_inner().clone().unwrap_or_default(),
    }
}

fn remember_first_shot_failed(origin: &str) {
    let mut slot = match FIRST_SHOT_TRIED.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    let tried = slot.get_or_insert_with(Vec::new);
    if tried.len() < 16 && !tried.iter().any(|value| value == origin) {
        tried.push(origin.to_string());
    }
}

fn log_first_origin(origin: &str, reason: &str) {
    let host = url::Url::parse(origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| origin.trim_start_matches("https://").to_string());
    let key = format!("{host}|{reason}");
    let changed = {
        let mut slot = match LOGGED_FIRST_ORIGIN.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.as_deref() == Some(key.as_str()) {
            false
        } else {
            *slot = Some(key);
            true
        }
    };
    if changed {
        crate::netlog::first_origin(&host, reason);
    }
}

/// 首枪只能打主域时的短预算判定：冷启动期 + 固定主域 + 主域从没成功过。
fn first_shot_short_budget(origin: &str) -> bool {
    boot_budget_ms() != 0
        && normalize_base(origin).as_deref() == Some(DEFAULT_BASE)
        && !crate::line_health::ever_succeeded(origin)
}

/// 首枪打哪：返回这次请求真正要用的 origin（多数情况就是原样）。
///
/// `guest_get` = 无 body、无 token 的 GET —— 只有这种请求能改道：带 token 的请求
/// 走主域是为了凭据信任（`trusted_auth_origin` 不认镜像），POST 则可能是登录/注册写入。
fn first_shot_target(
    origin: &str,
    probe: bool,
    budget_ms: Option<u64>,
    guest_get: bool,
) -> String {
    /* 只认「游客 GET + 冷启动期 + 固定主域 + 主域从没成功过」这一种情况；
       探活、首屏首枪自带预算的调用、以及已经切到候选之后，全部原样放行。 */
    let eligible = guest_get && !probe && budget_ms.is_none() && first_shot_short_budget(origin);
    if !eligible {
        return origin.to_string();
    }
    /* 首枪最多试两条候选：都挂了就老老实实打主域（1.5s 短预算），别把首屏耗在换线上。 */
    let candidate = if first_shot_tried().len() >= 2 {
        None
    } else {
        crate::lines::first_shot_candidate(&first_shot_tried())
    };
    match first_shot_decision(true, false, candidate) {
        FirstShot::Keep => origin.to_string(),
        FirstShot::Redirect(candidate) => {
            log_first_origin(&candidate, "prefer-good");
            candidate
        }
        FirstShot::OnlyCandidate => {
            log_first_origin(origin, "only-candidate");
            origin.to_string()
        }
    }
}

/// 首枪改道成功后把它认成当前线路（后续请求与自动选线都跟着走这条路）。
fn adopt_first_shot(origin: &str, target: &str) {
    if target == origin {
        return;
    }
    crate::line_health::note_success(target);
    crate::lines::remember_verified(target);
    if let Err(error) = set_base(target) {
        crate::netlog::net(&format!(
            "[net] first adopt failed: {}",
            error.replace('\n', " ")
        ));
    } else {
        crate::netlog::switched(&crate::netlog::host_of_str(target), "first-shot");
    }
}

/// 日志里的 `cmd=`：与前端 invoke 的命令名对齐（真机取证时要能一眼对上代码）。
/// 认不出的路径记 `other`；查询串不参与判断也不进日志（搜索词等隐私字段不外泄）。
fn cmd_label(method: &str, path: &str) -> &'static str {
    let p = path.split('?').next().unwrap_or("");
    let get = method.eq_ignore_ascii_case("GET");
    match p {
        "/api/videos" if get => {
            /* 探活打的也是这个路径（Auto probe = page=1&size=1），日志里单独标出来，
               免得把探活流量算进「首屏 feed 打了几次」 */
            if path.contains("is_original=1") {
                "api_original_videos"
            } else if path == "/api/videos?page=1&size=1" {
                "probe"
            } else {
                "api_feed"
            }
        }
        "/api/home" => "api_home",
        "/api/topics" => "api_topics",
        "/api/tags" => "api_tags",
        "/api/posts" => "api_posts",
        "/api/search" => "api_search",
        "/api/account/me" => "api_me",
        "/api/rank" | "/api/ranks" => "api_rank",
        _ if p.starts_with("/api/videos/category/") => "api_category",
        _ if p.starts_with("/api/videos/") && p.ends_with("/playback") => "api_play",
        _ if p.starts_with("/api/videos/") && p.ends_with("/play") => "api_play",
        _ if p.starts_with("/api/videos/") => "api_video",
        _ if p.starts_with("/api/topics/") => "api_topic",
        _ if p.starts_with("/api/posts/") => "api_post",
        _ => "other",
    }
}

/// 日志里的错误分类：链路层用 line_health 同一套判定，HTTP 用状态码，其余算业务错误。
fn log_error_kind(error: &str) -> String {
    if let Some(kind) = crate::line_health::fault_kind(error) {
        return kind.to_string();
    }
    if let Some(kind) = error.strip_prefix(NETWORK_ERROR_PREFIX).and_then(|rest| rest.split('·').next()) {
        let kind = kind.trim();
        if !kind.is_empty() {
            return kind.to_string();
        }
    }
    if let Some(rest) = error.strip_prefix("HTTP ") {
        let code = rest.split(':').next().unwrap_or("").trim();
        return format!("http{code}");
    }
    if error == "401" || error == "403" {
        return format!("http{error}");
    }
    "biz".to_string()
}

/// 一行 `[net] req …`（release 包也能在 logcat 里取到）。
fn log_net_req(origin: &str, method: &str, full_path: &str, via: &str, ms: u128, result: &Result<Value, String>) {
    let host = url::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| origin.trim_start_matches("https://").to_string());
    let path = full_path.split('?').next().unwrap_or(full_path);
    let kind = result.as_ref().err().map(|e| log_error_kind(e)).unwrap_or_default();
    crate::netlog::req(
        cmd_label(method, full_path),
        &host,
        path,
        via,
        ms,
        if result.is_ok() { None } else { Some(kind.as_str()) },
    );
}


/// 业务请求：走边缘信封。
pub async fn edge(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    edge_inner(origin, method, path, body, token, true, None, false).await
}

/// 带「单次请求预算」的 [`edge`]（3.0.22 首屏首枪用）。
///
/// 为什么需要显式传：冷启动的短预算（`net_boot_budget`）是**进程级开关**，
/// 首屏一旦失败重试超过 20 秒兜底就自动放开回 12 秒；真机日志里 `api_feed` 就是这么
/// 在 46 秒处又等满 `ms=12001 err=timeout` 的。首屏第一个请求必须自带预算，
/// 「谁来释放全局开关」都不影响它。
pub async fn edge_with_budget(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
    budget_ms: Option<u64>,
) -> Result<Value, String> {
    edge_inner(origin, method, path, body, token, true, budget_ms, false).await
}

/// 单次探测用边缘信封：不做 3 次重试与退避等待，避免死线路拖慢自动选线。
///
/// 3.0.22-c：**内容**路径用（首页 hero 补全等），预算走 [`request_budget_for`]。
/// 探活不要用它 —— 探活用 [`edge_probe`]，从没成功过的 origin 只给 1.5 秒。
pub async fn edge_once(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    edge_inner(origin, method, path, body, token, false, None, false).await
}

/// 探活专用边缘信封（3.0.22-c）：与 [`edge_once`] 一样不重试，但预算走
/// [`probe_budget_for`] —— 从没成功过的 origin 固定 1.2–1.5 秒快速判死，
/// 成功过的（含磁盘 last_good）仍用自适应 3–6 秒，不误杀「慢但能用」的那条。
pub async fn edge_probe(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    edge_inner(origin, method, path, body, token, false, None, true).await
}

async fn edge_inner(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
    allow_retry: bool,
    budget_ms: Option<u64>,
    probe: bool,
) -> Result<Value, String> {
    /* 一行 `[net] req …` 在这里收口：所有出口（信封 / 直连 / 登录策略拒绝）都过它，
       真机上就能把「这次到底走了哪条路、花了多久」一次看清。 */
    let started = Instant::now();
    /* 3.0.22-c 第三刀：首屏首枪优先打到已知可用候选上（主域只在没有候选时才上）。 */
    let guest_get = token.is_none() && body.is_none() && method.eq_ignore_ascii_case("GET");
    let target = first_shot_target(origin, probe, budget_ms, guest_get);
    let (result, via) = edge_route(&target, method, path, body, token, allow_retry, budget_ms, probe).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    /* 3.0.22-b：用「成功请求的真实耗时」当 RTT 样本，首屏预算按它自适应
       （见 first_connect_ms）。失败的耗时（被墙线路 0.09–0.15s 的 refused）不能进样本。 */
    if result.is_ok() {
        note_observed_rtt(elapsed_ms);
        adopt_first_shot(origin, &target);
    } else if target != origin {
        remember_first_shot_failed(&target);
    }
    log_net_req(&target, method, path, via, elapsed_ms as u128, &result);
    /* 图片 CDN 域名学习（3.2.0）：/api/home 只给相对路径，域名要从**别的**接口的绝对图片
       地址里学（`/api/videos` 的 cover、`/api/videos/{id}` 的 cover）。所有 API JSON 都在
       这里收口，所以顺手喂一次：学到就落盘，hero 不用再靠写死的域名。 */
    if let Ok(value) = &result {
        crate::image_cdn::observe(value);
    }
    result
}

async fn edge_route(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
    allow_retry: bool,
    budget_ms: Option<u64>,
    probe: bool,
) -> (Result<Value, String>, &'static str) {
    let cur = match normalize_base(origin) {
        Some(cur) => cur,
        None => return (Err("业务请求必须使用安全 HTTPS 线路".into()), "envelope"),
    };
    if network_policy::strict_security()
        && (token.is_some()
            || matches!(
                path,
                "/api/account/loginByPassword" | "/api/account/registerByPassword"
            ))
        && !trusted_auth_origin(&cur)
    {
        if cur != base() || crate::lines::verify_published_origin(&cur).await.is_err() {
            return (Err("镜像线路仅供游客浏览；登录/注册请切换到固定线路或重新加载发布页验证镜像".into()), "envelope");
        }
    }
    /* 已经知道信封停了（10 分钟内）：直接走 REST，别再每个请求都撞一次。 */
    if envelope_disabled() {
        return (direct_rest(&cur, method, path, body.as_ref(), token.as_deref()).await, "direct");
    }
    let (encoded, ctype) = match &body {
        Some(v) => match serde_json::to_vec(v) {
            Ok(bytes) => (B64.encode(bytes), "application/json"),
            Err(e) => return (Err(e.to_string()), "envelope"),
        },
        None => (String::new(), ""),
    };
    let envelope = json!({
        "method": method,
        "path": path,
        "body": encoded,
        "content_type": ctype,
    });

    let scope = crate::edge_crypto::scope_for(method, path);
    let scope_url = format!("{cur}{}", scope.endpoint_path());
    let legacy_url = format!("{cur}/api/edge/request");
    let public_envelope = if scope == crate::edge_crypto::EdgeScope::Public {
        json!({
            "method": method,
            "path": crate::edge_crypto::sort_public_path(path),
            "body": encoded,
            "content_type": ctype,
        })
    } else {
        envelope.clone()
    };
    let referer = format!("{cur}/");
    let token = token.map(|s| s.to_string());

    static NEXT_EDGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let request = NEXT_EDGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let line_host = url::Url::parse(&cur)
        .unwrap()
        .host_str()
        .unwrap()
        .to_string();
    let operation = edge_operation(path);
    let mut attempt = 0;
    let guest_get = method.eq_ignore_ascii_case("GET") && body.is_none() && token.is_none();
    let can_retry = allow_retry && method.eq_ignore_ascii_case("GET") && body.is_none();
    /* 总预算（3.0.14 真机）：被墙的 IP 常常是「黑洞丢包」而不是 RST —— 一次尝试会一直
       挂到客户端的 20 秒超时，3 次重试就是 60 秒，首页 50 秒还在转圈。
       这里给整个逻辑请求封顶，超时按链路层失败返回，让前端立刻换线重试。 */
    let budget = match budget_ms {
        /* 3.0.22：首屏首枪自带预算（真机 1.5s 就够露馅），且只跟「全局预算」取小 —— 不会因为
           全局开关被放开就退回 12 秒。下界 300ms 防止调用方传 0 把请求直接掐死。 */
        Some(ms) => request_budget_for(&cur).min(Duration::from_millis(ms.clamp(300, 30_000))),
        /* 3.0.22-c：探活的预算是单独一条通道 —— 从没成功过的 origin 只给 1.5 秒，
           不然死族会按 3–6 秒把并发槽占满（见 probe_budget_for）。 */
        None if probe => probe_budget_for(&cur),
        /* 3.0.22-c 第三刀：首枪只能打「从没成功过的固定主域」时也只给 1.5 秒 ——
           主域是黑洞就不该按自适应 3–6 秒白等（前面还有改道这一层兜着）。 */
        None if first_shot_short_budget(&cur) => Duration::from_millis(PROBE_NEVER_BUDGET_MS),
        None => request_budget_for(&cur),
    };
    let value = match tokio::time::timeout(budget, with_retry(can_retry, || {
        attempt += 1;
        let attempt = attempt;
        let cur = cur.clone();
        let envelope = envelope.clone();
        let public_envelope = public_envelope.clone();
        let token = token.clone();
        let scope_url = scope_url.clone();
        let legacy_url = legacy_url.clone();
        let referer = referer.clone();
        let line_host = line_host.clone();
        async move {
            let started = Instant::now();
            crate::playback_log::record("api.begin", json!({"request": request, "attempt": attempt, "operation": operation, "method": method, "line_host": line_host}));
            let mut status_code = None;
            let mut headers_ms = None;
            let mut target_host = line_host.clone();
            let mut response_kind = "unknown";
            let mut gateway = "other";
            let result = async {
                let mut reply = None;
                let mut need_legacy = false;
                if scope == crate::edge_crypto::EdgeScope::Public {
                    let r = post_edge_json(&scope_url, &referer, &public_envelope, None, true, guest_get, started).await?;
                    if matches!(r.status, 404 | 405) {
                        need_legacy = true;
                    } else if !crate::edge_crypto::should_fallback_public_json_to_crypto(r.status, r.public_json, &r.text) {
                        reply = Some(r);
                    }
                }
                if reply.is_none() && !need_legacy {
                    match crate::edge_crypto::call_encrypted(&cur, scope, method, &envelope, token.as_deref(), |payload| {
                        let scope_url = scope_url.clone();
                        let referer = referer.clone();
                        async move { post_edge_json(&scope_url, &referer, &payload, None, false, guest_get, started).await }
                    }).await {
                        Ok(r) | Err(crate::edge_crypto::CryptoCallError::Outer(r)) => reply = Some(r),
                        Err(crate::edge_crypto::CryptoCallError::LegacyFallback) => {}
                        Err(crate::edge_crypto::CryptoCallError::Transport(err)) => return Err(err),
                    }
                }
                let reply = match reply {
                    Some(r) => r,
                    None => post_edge_json(&legacy_url, &referer, &envelope, token.as_deref(), false, guest_get, started).await?,
                };
                status_code = Some(reply.status);
                headers_ms = Some(reply.headers_ms);
                target_host = reply.target_host;
                gateway = reply.gateway;
                response_kind = if reply.ctype.contains("json") { "json" } else if reply.ctype.contains("html") { "html" } else { "other" };
                /* 上游 0c13ceb：403 不再冒充 401。403 常见于区域限制/风控/WAF，
                   把它当成「登录态失效」会让前端去重登（重登也没用），
                   也会把「线路被拦」误判成「账号问题」。 */
                if reply.status == 401 {
                    return Err("401".to_string());
                }
                if reply.status == 403 {
                    return Err("403".to_string());
                }
                if !(200..300).contains(&reply.status) {
                    return Err(format!(
                        "HTTP {}: {}",
                        reply.status,
                        reply.text.chars().take(160).collect::<String>()
                    ));
                }
                if reply.text.trim().is_empty() {
                    return Ok(Value::Null);
                }
                serde_json::from_str::<Value>(&reply.text)
                    .map_err(|e| format!("{e}: {}", reply.text.chars().take(160).collect::<String>()))
            }.await;
            crate::playback_log::record("api.end", json!({
                "request": request, "attempt": attempt, "operation": operation, "method": method,
                "line_host": line_host, "target_host": target_host, "status": status_code,
                "headers_ms": headers_ms, "elapsed_ms": started.elapsed().as_millis() as u64,
                "response_kind": response_kind, "gateway": gateway,
                "business_status": result.as_ref().ok().and_then(|v: &Value| v.get("status")).and_then(Value::as_i64),
                "error_kind": result.as_ref().err().map(|e: &String| crate::playback_log::error_kind(e)),
                "retryable": can_retry && result.as_ref().err().is_some_and(|e| retryable_error(e)),
            }));
            result
        }
    }))
    .await
    {
        Ok(value) => value,
        Err(_) => Err(format!(
            "deadline has elapsed（请求总时长超过 {} 毫秒）",
            budget.as_millis()
        )),
    };

    /* 线路健康（3.0.14 A 节）：只有链路层硬错误才计数/进黑名单；HTTP 与业务错误不算。
       失败样本除了黑名单，还写一行 playback.log，便于用「origin + 错误类型」复盘。 */
    let value = match value {
        Ok(value) => {
            crate::line_health::note_success(&cur);
            value
        }
        /* 上游停用信封时回的是 HTTP 503/404 + body「接口已停用」，走的是错误分支，
           以前在这里直接返回，永远轮不到下面的 JSON 判定 —— 真机上就是卡在这。 */
        Err(error) if error.contains("停用") || error.contains("禁用") || error.contains("下线") => {
            mark_envelope_disabled();
            crate::playback_log::record("api.envelope_disabled", json!({ "operation": operation }));
            return (direct_rest(&cur, method, path, body.as_ref(), token.as_deref()).await, "direct");
        }
        Err(error) => match crate::line_health::note_transport_failure(&cur, &error) {
            Some(kind) => {
                crate::playback_log::record(
                    "line.fault",
                    json!({ "line_host": line_host, "kind": kind, "operation": operation,
                        "blacklisted": crate::line_health::blacklisted(&cur) }),
                );
                /* 类型化返回（3.0.14 A 节真机补丁）：前端只看文案猜「这是不是网络层失败」
                   会漏 —— 真机上 `tcp connect error` / `deadline has elapsed` 都没命中
                   前端那份正则，于是既没换线、也把英文原文直接甩给用户。
                   这里用后端同一套判定加前缀，前端按前缀处理，不再猜。 */
                return (Err(format!("{NETWORK_ERROR_PREFIX}{kind} · {}", error.trim())), "envelope");
            }
            None => return (Err(error), "envelope"),
        },
    };

    if value.is_null() {
        return (Ok(Value::Null), "envelope");
    }

    let business_status = value.get("status").and_then(|v| v.as_i64());
    let message = value
        .get("msg")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if business_status == Some(1) {
        return (Ok(value.get("data").cloned().unwrap_or(Value::Null)), "envelope");
    }
    /* 上游 2026-11-25 起把边缘信封 `/api/edge/request` 停了（返回「接口已停用」），
       而 App 所有接口都走它 —— 于是「网络明明是通的也打不开首页」。
       这里认出这句话就整体切到直连 REST（同一个 path 直接请求），并记住一段时间，
       别每个请求都先撞一次信封。 */
    if envelope_disabled_message(&message) {
        mark_envelope_disabled();
        crate::playback_log::record("api.envelope_disabled", json!({ "operation": operation }));
        return (direct_rest(&cur, method, path, body.as_ref(), token.as_deref()).await, "direct");
    }
    (
        Err(if message.is_empty() { "接口返回失败".to_string() } else { message }),
        "envelope",
    )
}

/// 信封被停用的几种说法（都见过）。
fn envelope_disabled_message(message: &str) -> bool {
    ["停用", "禁用", "下线", "deprecated", "disabled", "not found"]
        .iter()
        .any(|needle| message.contains(needle))
}

static ENVELOPE_OFF_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn envelope_disabled() -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    ENVELOPE_OFF_UNTIL.load(Ordering::Relaxed) > now
}

fn mark_envelope_disabled() {
    let until = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
        + 10 * 60;
    ENVELOPE_OFF_UNTIL.store(until, Ordering::Relaxed);
}

/// 探活用：绕过信封，直接打 REST 看这家镜像到底有没有真数据。
/// 返回 Ok(true) 表示拿到了有效的视频列表（items + pagination）。
pub async fn probe_direct(origin: &str) -> Result<bool, String> {
    let url = format!("{}/api/videos?page=1&size=1", origin.trim_end_matches('/'));
    let (target, http) = client_for(&url).await?;
    let response = http
        .get(target)
        .header("Accept", "application/json")
        .header("Referer", format!("{}/", origin.trim_end_matches('/')))
        .send()
        .await
        .map_err(|error| err_text(&error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let text = response.text().await.map_err(|error| err_text(&error))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| format!("返回的不是 JSON（{} 字节）", text.len()))?;
    let data = value.get("data").cloned().unwrap_or(value);
    Ok(data.get("items").and_then(Value::as_array).is_some_and(|items| !items.is_empty())
        && data.get("pagination").and_then(Value::as_object).is_some())
}

/// 直连 REST：与信封拿的是同一个 `path`，只是不再套 `/api/edge/request`。
/// 返回结构与信封一致（`{status, data, msg}`），所以上层解析不用改。
async fn direct_rest(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    let url = format!("{}{}", origin.trim_end_matches('/'), path);
    let referer = format!("{origin}/");
    let (target, http) = client_for(&url).await?;
    let mut request = match method.to_ascii_uppercase().as_str() {
        "POST" => http.post(target.clone()),
        "PUT" => http.put(target.clone()),
        "DELETE" => http.delete(target.clone()),
        _ => http.get(target.clone()),
    }
    .header("Accept", "application/json")
    .header("Referer", &referer);
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = match body {
        Some(body) if !body.is_null() => request.json(body),
        _ => request,
    }
    .send()
    .await
    .map_err(|error| err_text(&error))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| err_text(&error))?;
    if status.as_u16() == 401 {
        return Err("401".into());
    }
    if status.as_u16() == 403 {
        return Err("403".into());
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}: {}", text.chars().take(160).collect::<String>()));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{error}: {}", text.chars().take(160).collect::<String>()))?;
    if value.get("status").and_then(Value::as_i64) == Some(1) {
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(value
            .get("msg")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .unwrap_or("接口返回失败")
            .to_string())
    }
}

async fn post_edge_json(
    url: &str,
    referer: &str,
    payload: &Value,
    token: Option<&str>,
    public_json: bool,
    guest_get: bool,
    started: Instant,
) -> Result<crate::edge_crypto::HttpReply, String> {
    let mut next = network_policy::parse_target(url)?;
    for hop in 0..=5 {
        let (target, client) = client_for(next.as_str()).await?;
        let target_host = target.host_str().unwrap_or("").to_string();
        let mut req = client
            .post(target.clone())
            .header("Accept", "application/json")
            .header("Referer", referer)
            .json(payload);
        if public_json {
            req = req.header("X-HG-Public-JSON", "1");
        }
        if let Some(t) = token.filter(|t| !t.is_empty()) {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.map_err(|e| err_text(&e))?;
        let status = resp.status();
        let headers_ms = started.elapsed().as_millis() as u64;
        if status.is_redirection() {
            if hop == 5 {
                return Err("重定向次数超过限制".into());
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or("重定向缺少有效 Location")?;
            next = edge_redirect_target(&target, status.as_u16(), location, guest_get)?;
            continue;
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let gateway = if resp.headers().contains_key("x-amz-cf-id") {
            "cloudfront"
        } else if resp.headers().contains_key("cf-ray") {
            "cloudflare"
        } else {
            "other"
        };
        let has_pub_hdr = resp
            .headers()
            .get("X-HG-Public-JSON")
            .and_then(|v| v.to_str().ok())
            == Some("1");
        let text = resp.text().await.map_err(|e| err_text(&e))?;
        return Ok(crate::edge_crypto::HttpReply {
            status: status.as_u16(),
            ctype,
            gateway,
            public_json: has_pub_hdr,
            target_host,
            headers_ms,
            text,
        });
    }
    Err("重定向次数超过限制".into())
}

/// 拉原始字节（图片 / m3u8 / 分片）。
pub async fn fetch_bytes(url: &str) -> Result<(Option<String>, Vec<u8>), String> {
    let (_, ctype, bytes) = fetch_bytes_with_url(url).await?;
    Ok((ctype, bytes))
}

/// 同 [`fetch_bytes`]，但一并返回**重定向后的最终地址**。
///
/// m3u8 里的相对地址必须以最终地址为基准拼：上游 CDN 常常 302 到子目录，
/// 用请求前的地址当基准会让所有分片 / key 路径错位（黑屏或 404）。
pub async fn fetch_bytes_with_url(url: &str) -> Result<(String, Option<String>, Vec<u8>), String> {
    let raw = fetch_bytes_impl(url, None).await?;
    Ok((raw.final_url, raw.ctype, raw.bytes))
}

/// 带单段 `Range` 的字节请求。206（上游给了片段）与 416（起点越过末尾）都按成功返回，
/// 由媒体层决定是原样转给 WebView，还是整段回退再本地切片。
pub async fn fetch_bytes_range(url: &str, range: &str) -> Result<RawBytes, String> {
    fetch_bytes_impl(url, Some(range)).await
}

/// 一次原始请求的结果。[`RawBytes::status`] 是上游状态码：200 = 不认 Range，
/// 206 = 认了并只返回请求的那一段，媒体层据此选择路径。
pub struct RawBytes {
    pub final_url: String,
    pub status: u16,
    pub ctype: Option<String>,
    pub content_range: Option<String>,
    pub bytes: Vec<u8>,
}

async fn fetch_bytes_impl(url: &str, range: Option<&str>) -> Result<RawBytes, String> {
    static NEXT_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let request = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let resource = crate::playback_log::resource_id(url);
    let mut attempt = 0;
    let url = url.to_string();
    let target = url::Url::parse(&url).ok();
    let host = target.as_ref().and_then(|target| target.host_str()).unwrap_or("").to_string();
    let public_dns = AtomicBool::new(MEDIA_DNS_ROUTES.lock().ok()
        .is_some_and(|routes| routes.prefers_public(&host, Instant::now())));
    let referer = format!("{}/", base());
    with_retry(true, || {
        attempt += 1;
        let attempt = attempt;
        let resource = resource.clone();
        let url = url.clone();
        let referer = referer.clone();
        let host = &host;
        let target = &target;
        let public_dns = &public_dns;
        async move {
            let using_public_dns = public_dns.load(Ordering::Relaxed);
            let started = Instant::now();
            crate::playback_log::record("network.begin", json!({"request": request, "resource": resource, "attempt": attempt}));
            let mut status = None;
            let mut headers_ms = None;
            let result = async {
                let resp = get_with_dns(&url, Duration::from_secs(20), None, Some(&referer), using_public_dns, range).await?;
                status = Some(resp.status().as_u16());
                headers_ms = Some(started.elapsed().as_millis() as u64);
                let code = resp.status().as_u16();
                // 带 Range 时 416 是「起点越过末尾」，要如实转给播放器；其它非 2xx 仍算失败。
                if !resp.status().is_success() && !(code == 416 && range.is_some()) {
                    return Err(format!("HTTP {}", resp.status()));
                }
                // 重定向后的地址必须在 resp 被消费前取出来：m3u8 相对路径以它为准。
                let final_url = resp.url().to_string();
                let ctype = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let content_range = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                if code == 416 {
                    // 416 没有 body；Content-Range 是播放器重新定位的唯一依据。
                    return Ok(RawBytes { final_url, status: code, ctype, content_range, bytes: Vec::new() });
                }
                // 206 若被中间层压过，解压后的字节与 Content-Range 已经对不上，不能当片段用。
                let compressed = resp
                    .headers()
                    .get(reqwest::header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|value| !value.eq_ignore_ascii_case("identity"));
                if compressed && code == 206 {
                    return Err("上游对分片 Range 响应做了压缩".to_string());
                }
                let bytes = resp.bytes().await.map_err(|e| err_text(&e))?.to_vec();
                Ok(RawBytes { final_url, status: code, ctype, content_range, bytes })
            }.await;
            if using_public_dns {
                if let Ok(mut routes) = MEDIA_DNS_ROUTES.lock() {
                    if result.is_ok() {
                        routes.remember(host, Instant::now());
                    } else {
                        routes.forget(host);
                    }
                }
            }
            if let Err(error) = &result {
                if target.as_ref().is_some_and(|target| crate::media_dns::eligible(target, error)) {
                    public_dns.store(!using_public_dns, Ordering::Relaxed);
                    crate::playback_log::record("network.dns_fallback", json!({"resource": resource, "attempt": attempt, "public_dns": !using_public_dns, "error_kind": crate::playback_log::error_kind(error)}));
                }
            }
            crate::playback_log::record("network.end", json!({"request": request, "resource": resource, "attempt": attempt, "public_dns": using_public_dns, "status": status, "range": range, "headers_ms": headers_ms, "elapsed_ms": started.elapsed().as_millis() as u64, "bytes": result.as_ref().ok().map(|raw| raw.bytes.len()), "error_kind": result.as_ref().err().map(|e: &String| crate::playback_log::error_kind(e))}));
            result
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /* 3.0.22-b：首屏「首次连接」预算 = clamp(2 × RTT, 3s, 6s)。
       真机（小米九）可用线路单请求 0.78–3.05s；旧的固定 1.5s 会把它们全部判死
       （同一 origin 连出 `ms=1501 err=timeout` → `ms=1501 err=timeout` → `ms=1340 ok`）。 */
    #[test]
    fn first_connect_budget_follows_rtt_between_floor_and_ceiling() {
        assert_eq!(first_connect_for(0), 3_000, "还没有成功样本时取下限");
        assert_eq!(first_connect_for(178), 3_000, "LAX 边缘 178ms 仍取下限 3s");
        assert_eq!(first_connect_for(1_462), 3_000, "实测探活 1462ms（2×1462 < 3s）→ 仍取下限 3s");
        assert_eq!(first_connect_for(2_100), 4_200, "2 × RTT 落区间内时按 RTT 走");
        assert_eq!(first_connect_for(3_050), 6_000, "3.05s 的线路 → 封顶 6s");
        assert_eq!(first_connect_for(60_000), 6_000, "再慢也不许超过上限");
    }

    /* 3.0.22-c：探活预算与内容预算分开。
       从没成功过的 origin 探活只给 1.2–1.5s（快速判死），成功过的（含磁盘 last_good）
       仍走自适应 3–6s —— 不能把「慢但能用」的那条一起误杀（W115 的教训）。 */
    #[test]
    fn probe_budget_stays_short_for_never_succeeded_origins() {
        let _guard = crate::line_health::test_state_lock();
        let dir = std::env::temp_dir().join(format!("hguox-probe-budget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        bind_base(&dir);
        crate::line_health::bind(&dir);

        let dead = "https://never.example.invalid";
        let good = "https://thu.wsaditmwl.cc";
        crate::line_health::note_success(good);

        /* 冷启动期：内容请求按自适应走（≥3s），探活对从没成功过的只给 1.2–1.5s */
        set_boot_budget(4_500);
        let probe_dead = probe_budget_for(dead);
        assert!(probe_dead <= Duration::from_millis(1_500), "死族探活必须 ≤1.5s，实际 {probe_dead:?}");
        assert!(probe_dead >= Duration::from_millis(1_200), "死族探活预算不低于 1.2s，实际 {probe_dead:?}");
        assert!(
            request_budget_for(dead) >= Duration::from_millis(3_000),
            "内容请求仍是自适应 3–6s，实际 {:?}",
            request_budget_for(dead)
        );
        assert!(
            probe_budget_for(good) >= Duration::from_millis(3_000),
            "成功过的 origin 不许被短预算误杀"
        );

        /* 内容出现后（boot 预算放开）：内容请求回到 12s，探活仍是短预算快速判死 */
        set_boot_budget(0);
        assert_eq!(request_budget_for(dead), Duration::from_millis(NORMAL_BUDGET_MS));
        assert!(
            probe_budget_for(dead) <= Duration::from_millis(1_500),
            "内容出现后探活仍然是 1.2–1.5s 快速判死"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /* 3.0.22-c 第三刀：首枪决策 —— 主域从没成功过时优先打候选，没候选才打主域。 */
    #[test]
    fn first_shot_prefers_a_good_candidate_over_the_main_domain() {
        let seed = "https://thu.wsaditmwl.cc";
        assert_eq!(
            first_shot_decision(false, false, Some(seed.to_string())),
            FirstShot::Keep,
            "不是固定主域就别改道"
        );
        assert_eq!(
            first_shot_decision(true, true, Some(seed.to_string())),
            FirstShot::Keep,
            "主域成功过就别改道（它自己就是好线路）"
        );
        assert_eq!(
            first_shot_decision(true, false, Some(seed.to_string())),
            FirstShot::Redirect(seed.to_string()),
            "主域从没成功过 + 有候选 → 改道"
        );
        assert_eq!(
            first_shot_decision(true, false, None),
            FirstShot::OnlyCandidate,
            "一条候选都没有时才让主域当首枪"
        );
    }

    /* 移动最大值：慢样本要留得住，网络变快后要能降回来（历史值每次衰减 25%）。 */
    #[test]
    fn observed_rtt_moving_max_decays_towards_faster_samples() {
        let mut prev = 0u64;
        prev = moving_max(prev, 1_200);
        assert_eq!(prev, 1_200);
        prev = moving_max(prev, 3_000);
        assert_eq!(prev, 3_000, "更慢的样本直接接管");
        prev = moving_max(prev, 200);
        assert_eq!(prev, 2_250, "快样本不会把预算立刻拉低（3s × 0.75）");
        for _ in 0..12 {
            prev = moving_max(prev, 200);
        }
        assert_eq!(prev, 200, "连续快样本最终收敛到新的真实水平");
        assert_eq!(moving_max(0, 5_000), 5_000);
    }

    #[test]
    fn media_generation_survives_repeated_refreshes_of_same_configuration() {
        let config = crate::proxy::Config::for_test("system", "").unwrap();
        let fingerprint = media_config_fingerprint(DEFAULT_BASE, true, &config, 17);
        let generation = std::sync::atomic::AtomicU64::new(0);
        let mut previous = None;
        update_media_generation(&mut previous, fingerprint, &generation);
        for _ in 0..8 {
            update_media_generation(&mut previous, fingerprint, &generation);
        }
        assert_eq!(generation.load(Ordering::Acquire), 1);
        let changed = media_config_fingerprint(DEFAULT_BASE, true, &config, 18);
        update_media_generation(&mut previous, changed, &generation);
        assert_eq!(generation.load(Ordering::Acquire), 2);
        // Returning to a previous configuration is a new epoch too: an old
        // in-flight response must not repopulate the newly selected scope.
        update_media_generation(&mut previous, fingerprint, &generation);
        assert_eq!(generation.load(Ordering::Acquire), 3);
    }

    #[test]
    fn media_fingerprint_changes_with_active_transport_configuration() {
        let system = crate::proxy::Config::for_test("system", "").unwrap();
        let direct = crate::proxy::Config::for_test("off", "").unwrap();
        let custom = crate::proxy::Config::for_test("custom", "http://127.0.0.1:7897").unwrap();
        let other_custom = crate::proxy::Config::for_test("custom", "http://127.0.0.1:7898").unwrap();
        let initial = media_config_fingerprint(DEFAULT_BASE, true, &system, 17);
        // The origin participates even when media URLs happen to be identical.
        assert_ne!(initial, media_config_fingerprint("https://huangguoai.ai", true, &system, 17));
        assert_ne!(initial, media_config_fingerprint(DEFAULT_BASE, false, &system, 17));
        assert_ne!(initial, media_config_fingerprint(DEFAULT_BASE, true, &system, 18));
        assert_ne!(initial, media_config_fingerprint(DEFAULT_BASE, true, &direct, 17));
        assert_ne!(initial, media_config_fingerprint(DEFAULT_BASE, true, &custom, 17));
        assert_ne!(
            media_config_fingerprint(DEFAULT_BASE, true, &custom, 17),
            media_config_fingerprint(DEFAULT_BASE, true, &other_custom, 17),
        );
    }

    #[test]
    fn media_fingerprint_ignores_inactive_proxy_preferences() {
        let direct = crate::proxy::Config::for_test("off", "").unwrap();
        let dormant_custom = crate::proxy::Config {
            mode: crate::proxy::Mode::Off,
            url: "http://127.0.0.1:7897".into(),
        };
        // Switching an OS proxy or retaining the previous custom address while
        // direct mode is selected does not alter the active transport.
        assert_eq!(
            media_config_fingerprint(DEFAULT_BASE, true, &direct, 17),
            media_config_fingerprint(DEFAULT_BASE, true, &dormant_custom, 18),
        );
        let custom = crate::proxy::Config::for_test("custom", "http://127.0.0.1:7897").unwrap();
        assert_eq!(
            media_config_fingerprint(DEFAULT_BASE, true, &custom, 17),
            media_config_fingerprint(DEFAULT_BASE, true, &custom, 18),
        );
        let system = crate::proxy::Config::for_test("system", "").unwrap();
        let dormant_custom = crate::proxy::Config {
            mode: crate::proxy::Mode::System,
            url: "http://127.0.0.1:7897".into(),
        };
        assert_eq!(
            media_config_fingerprint(DEFAULT_BASE, true, &system, 17),
            media_config_fingerprint(DEFAULT_BASE, true, &dormant_custom, 17),
        );
    }

    #[test]
    fn transport_errors_redact_proxy_auth_without_hiding_failure_category() {
        let raw = "error sending request for url (https://example.com/) ← proxy http://demo:secret@[::1]:7897 refused; socks5h://name:token@proxy.example:1080/path";
        let safe = redact_error_proxy_auth(raw);
        assert!(!safe.contains("demo") && !safe.contains("secret") && !safe.contains("name:token"));
        assert!(safe.contains("https://example.com/") && safe.contains("[::1]:7897 refused"));
        assert!(safe.contains("socks5h://[redacted]@proxy.example:1080/path"));
        assert_eq!(redact_error_proxy_auth("tls handshake eof"), "tls handshake eof");
    }

    #[test]
    fn transport_errors_drop_signed_query_and_fragment() {
        // 上游 5ecfaee：CDN 签名在 query 里，报错文本进日志/剪贴板前必须砍掉。
        let raw = "error sending request for url (https://cdn.example/a.m3u8?token=SECRET&expires=999#frag)";
        let safe = redact_error_proxy_auth(raw);
        assert!(!safe.contains("SECRET") && !safe.contains("expires") && !safe.contains("frag"), "{safe}");
        assert!(safe.contains("https://cdn.example/a.m3u8"), "{safe}");
        // 括号/分号结尾的地址也要正确截断，别把后面的失败原因一起吃掉。
        assert_eq!(
            redact_error_proxy_auth("failed (https://cdn.example/x?t=1); retry"),
            "failed (https://cdn.example/x); retry"
        );
    }

    #[test]
    fn proxy_probe_checks_feed_envelope_instead_of_http_status_only() {
        let valid = json!({"status": 1, "data": {"items": [{"id": 1, "title": "fixture"}], "pagination": {"page": 1, "size": 1, "pages": 1, "total": 1}}});
        assert!(healthy_proxy_response(200, valid.to_string().as_bytes()));
        assert!(!healthy_proxy_response(403, valid.to_string().as_bytes()));
        for body in [b"<html>homepage</html>".as_slice(), br#"{"status":0,"data":{}}"#, br#"{"status":1,"data":[]}"#, br#"{"status":1,"data":{"items":[],"pagination":{}}}"#] {
            assert!(!healthy_proxy_response(200, body));
        }
    }

    #[test]
    fn proxy_cache_identity_changes_with_mode_and_address_without_exposing_secrets() {
        let target = url::Url::parse("https://example.com/").unwrap();
        let custom = crate::proxy::Config::for_test("custom", "http://name:{{PASSWORD_pp0rajep}}@127.0.0.1:7897").unwrap();
        let route = ProxyRoute::for_config(&custom, &target);
        let first = client_key(true, "example.com", 443, false, &route);
        assert!(!first.contains("{{PASSWORD_pp0rajep}}"));
        assert_eq!(route.label(), "http://127.0.0.1:7897");
        for config in [crate::proxy::Config::for_test("off", "").unwrap(), crate::proxy::Config::for_test("custom", "http://127.0.0.1:7898").unwrap()] {
            let changed = ProxyRoute::for_config(&config, &target);
            assert_ne!(first, client_key(true, "example.com", 443, false, &changed));
        }
        assert!(!ProxyRoute::for_config(&crate::proxy::Config::for_test("off", "").unwrap(), &target).active);
    }

    #[tokio::test]
    async fn proxy_probe_uses_post_envelope_and_does_not_save_draft() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new(); reader.read_line(&mut request).unwrap();
            let mut length = 0; let mut auth = false;
            loop {
                let mut line = String::new(); reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() { break; }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") { length = value.trim().parse::<usize>().unwrap(); }
                if line.to_ascii_lowercase().starts_with("authorization:") { auth = true; }
            }
            let mut body = vec![0; length]; reader.read_exact(&mut body).unwrap();
            let data = json!({"status":1,"data":{"items":[],"pagination":{"page":1,"size":1,"pages":0,"total":0}}}).to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).unwrap();
            (request, serde_json::from_slice::<Value>(&body).unwrap(), auth)
        });
        let before = crate::proxy::snapshot();
        let config = crate::proxy::Config::for_test("custom", &format!("http://{address}")).unwrap();
        // Host has no DNS record; only the explicitly supplied HTTP proxy can answer.
        let result = probe_proxy_origin("http://unresolved.fixture.invalid", &config, false).await.unwrap();
        assert_eq!(result["ok"], true);
        let (request, body, auth) = serving.join().unwrap();
        assert!(request.starts_with("POST http://unresolved.fixture.invalid/api/public/request HTTP/1.1"));
        assert_eq!(body, json!({"method":"GET","path":"/api/videos?page=1&size=1","body":"","content_type":""}));
        assert!(!auth);
        assert!(crate::proxy::snapshot() == before);
    }

    #[tokio::test]
    #[ignore = "联网测试：需要 HGUOX_TEST_MEDIA_URL 为当前有效的媒体地址"]
    async fn media_recovers_from_failed_system_dns() {
        let raw = crate::env::var("TEST_MEDIA_URL").expect("HGUOX_TEST_MEDIA_URL");
        let target = url::Url::parse(&raw).unwrap();
        let host = target.host_str().unwrap();
        let port = target.port_or_known_default().unwrap();
        let failed_client = reqwest::Client::builder()
            .no_proxy()
            .resolve_to_addrs(host, &["127.0.0.1:9".parse().unwrap()])
            .connect_timeout(Duration::from_millis(100))
            .build()
            .unwrap();
        refresh_client();
        CLIENTS.lock().unwrap().insert(
            client_key(network_policy::strict_security(), host, port, false, &ProxyRoute::for_config(&crate::proxy::snapshot(), &target)),
            (Instant::now() + CLIENT_TTL, Arc::new(failed_client)),
        );
        let (_, bytes) = fetch_bytes(&raw).await.expect("备用 DNS 应恢复真实媒体下载");
        assert!(!bytes.is_empty());
        assert!(MEDIA_DNS_ROUTES.lock().unwrap().prefers_public(host, Instant::now()));
        let (_, again) = fetch_bytes(&raw).await.expect("后续请求应复用恢复的路径");
        if bytes.starts_with(b"#EXTM3U") {
            assert!(again.starts_with(b"#EXTM3U"));
        } else {
            assert_eq!(bytes, again);
        }
        if let Some(path) = crate::env::var("TEST_MEDIA_OUTPUT") {
            std::fs::write(path, bytes).unwrap();
        }
    }

    #[tokio::test]
    async fn terminal_errors_do_not_retry_but_transient_failures_can_recover() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for error in [
            "HTTP 404 Not Found: <html>nginx</html>",
            "HTTP 403 Forbidden",
            "401",
            "禁止访问内网",
            "重定向次数超过限制",
        ] {
            let calls = AtomicUsize::new(0);
            assert!(with_retry(true, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(error.to_string())
            })
            .await
            .is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{error}");
        }
        for error in ["HTTP 503 Service Unavailable", "请求超时"] {
            let calls = AtomicUsize::new(0);
            let value = with_retry(true, || {
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err(error.to_string())
                    } else {
                        Ok(42)
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(value, 42);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    #[test]
    fn api_operation_labels_exclude_user_input() {
        for (path, expected) in [
            ("/api/videos?page=1&size=10", "feed"),
            ("/api/videos/category/private?x=secret", "category"),
            ("/api/videos/42/play?ep=1", "play"),
            ("/api/search?q=private-search", "search"),
            ("/api/account/loginByPassword", "account"),
            ("/unknown/private", "other"),
        ] {
            assert_eq!(edge_operation(path), expected);
        }
    }

    #[tokio::test]
    async fn non_idempotent_operations_are_attempted_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (retry, expected) in [(false, 1), (true, 3)] {
            let calls = AtomicUsize::new(0);
            let result = with_retry(retry, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>("rejected".to_string())
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), expected);
        }
    }

    #[test]
    fn dns_diagnostics_only_expose_counts_and_fake_ip_presence() {
        let addrs: Vec<SocketAddr> = ["10.0.0.1:443", "198.18.0.2:443", "[::ffff:198.18.0.3]:443"]
            .into_iter()
            .map(|raw| raw.parse().unwrap())
            .collect();
        let summary = dns_summary(addrs);
        assert_eq!(summary, json!({"count": 3, "has_fake_ip": true}));
        assert!(!summary.to_string().contains("10.0.0.1"));
        assert!(!summary.to_string().contains("198.18"));
        assert_eq!(
            dns_summary(Vec::<SocketAddr>::new()),
            json!({"count":0,"has_fake_ip":false})
        );
    }

    #[test]
    fn diagnostic_http_success_overrides_a_failed_direct_tcp_probe() {
        let dns = json!({
            "count": 2,
            "has_fake_ip": false,
            "kinds": ["public"],
        });
        let tcp = json!({
            "mode": "direct_socket",
            "proxy_bypassed": true,
            "family": "IPv6",
            "ok": false,
            "timeout": true,
            "error": "连接超时（SYN 无响应）",
        });
        let http = json!({ "status": 200, "proxy_configured": true });

        let (code, summary, advice) = verdict(&dns, &tcp, &http);
        assert_eq!(code, "ok_proxy");
        assert!(summary.contains("HTTP 200"));
        assert!(summary.contains("独立直连 TCP 探测失败"));
        assert!(advice.is_empty());
    }

    #[test]
    fn diagnostic_proxy_handshake_failure_does_not_blame_the_direct_route() {
        let dns = json!({
            "count": 2,
            "has_fake_ip": false,
            "kinds": ["public"],
        });
        let tcp = json!({
            "mode": "direct_socket",
            "proxy_bypassed": true,
            "family": "IPv6",
            "ok": false,
            "timeout": true,
            "error": "连接超时（SYN 无响应）",
        });
        let http = json!({
            "proxy_configured": true,
            "kind": "transport_error",
            "error": "error sending request ← tls handshake eof",
        });

        let (code, summary, advice) = verdict(&dns, &tcp, &http);
        assert_eq!(code, "proxy_fail");
        assert!(summary.contains("应用 HTTP 请求经已配置代理失败"));
        assert!(summary.contains("绕过了应用 HTTP 代理"));
        assert!(!summary.contains("运营商"));
        assert!(advice.iter().any(|item| item.contains("代理节点")));
    }

    #[test]
    fn direct_tcp_failure_alone_is_not_reported_as_operator_blocking() {
        let dns = json!({
            "count": 1,
            "has_fake_ip": false,
            "kinds": ["public"],
        });
        let tcp = json!({ "ok": false, "timeout": true });
        let http = json!({
            "proxy_configured": false,
            "kind": "transport_error",
            "error": "connection timeout",
        });

        let (code, summary, _) = verdict(&dns, &tcp, &http);
        assert_eq!(code, "http_fail");
        assert!(summary.contains("独立直连 TCP 探测也失败"));
        assert!(!summary.contains("运营商"));
    }

    #[test]
    fn diagnostic_http_error_status_is_not_overridden_by_direct_tcp_failure() {
        let dns = json!({ "count": 1, "has_fake_ip": false, "kinds": ["public"] });
        let tcp = json!({ "ok": false, "timeout": true });
        let http = json!({ "status": 503, "proxy_configured": true });

        let (code, summary, _) = verdict(&dns, &tcp, &http);
        assert_eq!(code, "http_status");
        assert!(summary.contains("503"));
    }

    #[test]
    fn pinned_clients_expire_without_extending_the_dns_ttl() {
        let now = Instant::now();
        let client = Arc::new(reqwest::Client::new());
        let mut cache = ClientCache::new();
        cache.insert(
            "true:example.com:443".into(),
            (now + CLIENT_TTL, client.clone()),
        );
        assert!(Arc::ptr_eq(
            &cached_client(
                &cache,
                "true:example.com:443",
                now + Duration::from_secs(29)
            )
            .unwrap(),
            &client
        ));
        assert!(cached_client(&cache, "true:example.com:443", now + CLIENT_TTL).is_none());
        assert!(cached_client(&cache, "false:example.com:443", now).is_none());
        assert!(cached_client(&cache, "true:example.com:8443", now).is_none());
    }

    #[test]
    fn edge_redirects_only_replay_anonymous_reads() {
        let current = url::Url::parse("https://huangguoai.ai/api/edge/request").unwrap();
        assert_eq!(
            edge_redirect_target(
                &current,
                301,
                "https://huangguoai.com/api/edge/request",
                true
            )
            .unwrap()
            .host_str(),
            Some("huangguoai.com")
        );
        assert!(edge_redirect_target(&current, 302, "/next", true).is_ok());
        for status in [301, 302, 303, 307, 308] {
            assert!(edge_redirect_target(&current, status, "/next", false).is_err());
        }
        for status in [307, 308] {
            assert!(edge_redirect_target(&current, status, "/next", true).is_err());
        }
        assert!(edge_redirect_target(&current, 301, "http://example.com/", true).is_err());
        assert!(edge_redirect_target(&current, 301, "https://127.0.0.1/", true).is_err());
    }

    #[test]
    fn proxy_credentials_and_query_are_redacted() {
        assert_eq!(
            redact_proxy("http://alice:p%40ss@127.0.0.1:7897/path?token=secret#hidden"),
            "http://127.0.0.1:7897"
        );
        assert_eq!(
            redact_proxy("socks5://alice:secret@[::1]:1080"),
            "socks5://[::1]:1080"
        );
        for raw in ["alice:secret@127.0.0.1:7897", "not a url secret", ""] {
            assert_eq!(redact_proxy(raw), "[已配置，原始值已隐藏]");
        }
    }

    #[test]
    fn base_requires_https_origin_and_auth_trust_is_static() {
        assert_eq!(
            normalize_base("https://HUANGGUOAI.COM:443/"),
            Some(DEFAULT_BASE.into())
        );
        for raw in [
            "http://huangguoai.com",
            "https://user:pass@huangguoai.com",
            "https://huangguoai.com/path",
            "https://huangguoai.com/?secret=1",
            "https://huangguoai.com/#fragment",
            "https://192.168.1.1",
        ] {
            assert_eq!(normalize_base(raw), None, "{raw}");
        }
        assert!(trusted_auth_origin(DEFAULT_BASE));
        assert!(!trusted_auth_origin("https://huangguoai.ai"));
        assert!(!trusted_auth_origin("https://mirror.example"));
        assert!(!trusted_auth_origin("https://huangguoai.com.evil.example"));
    }

    #[test]
    fn saved_line_is_restored_without_granting_credential_trust() {
        assert_eq!(
            persisted_base(r#"{"base":"https://legacy-mirror.invalid/"}"#),
            Some("https://legacy-mirror.invalid".into())
        );
        assert!(!trusted_auth_origin("https://legacy-mirror.invalid"));
        assert_eq!(persisted_base(r#"{"base":"https://huangguoai.com/"}"#), Some(DEFAULT_BASE.into()));
        for raw in [
            "invalid",
            r#"{"base":123}"#,
            r#"{"base":"http://example.com"}"#,
            r#"{"base":"https://localhost"}"#,
            r#"{"base":"https://192.168.1.1"}"#,
            r#"{"base":"https://example.com/path"}"#,
        ] {
            assert_eq!(persisted_base(raw), None, "{raw}");
        }
    }

    #[test]
    fn custom_line_consent_only_survives_explicit_v2_configuration() {
        for raw in [
            r#"{"base":"https://mirror.fixture.invalid","custom":true}"#,
            r#"{"v":1,"base":"https://mirror.fixture.invalid","custom":true}"#,
            r#"{"v":2,"base":"https://mirror.fixture.invalid"}"#,
            r#"{"v":2,"base":"https://mirror.fixture.invalid","custom":false}"#,
        ] {
            let config = persisted_line(raw).unwrap();
            assert_eq!(config.base, "https://mirror.fixture.invalid");
            assert!(!config.custom);
        }
        assert!(persisted_line(r#"{"v":2,"base":"https://mirror.fixture.invalid/","custom":true}"#).unwrap().custom);
        assert!(!persisted_line(r#"{"v":2,"base":"https://huangguoai.com","custom":true}"#).unwrap().custom);
    }

    #[test]
    fn custom_line_round_trip_and_failed_save_preserve_previous_selection() {
        let dir = std::env::temp_dir().join(format!("hguox-line-save-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("line.json");
        let next = LineConfig { base: "https://mirror.fixture.invalid".into(), custom: true, manual: false };
        let mut current = LineConfig::default();
        save_line(&mut current, next.clone(), Some(&path)).unwrap();
        assert_eq!(persisted_line(&std::fs::read_to_string(&path).unwrap()), Some(next.clone()));
        let failed_path = dir.join("missing").join("line.json");
        assert!(save_line(&mut current, LineConfig::default(), Some(&failed_path)).is_err());
        assert_eq!(current, next);
        assert_eq!(persisted_line(&std::fs::read_to_string(&path).unwrap()), Some(next));
        save_line(&mut current, LineConfig::default(), Some(&path)).unwrap();
        assert_eq!(persisted_line(&std::fs::read_to_string(&path).unwrap()), Some(LineConfig::default()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn untrusted_origins_reject_credentials_before_network() {
        for (path, body, token) in [
            (
                "/api/account/loginByPassword",
                Some(json!({"password":"secret"})),
                None,
            ),
            (
                "/api/account/registerByPassword",
                Some(json!({"password":"secret"})),
                None,
            ),
            ("/api/videos", None, Some("secret-token")),
        ] {
            let err = edge("https://mirror.invalid", "POST", path, body, token)
                .await
                .unwrap_err();
            assert!(err.contains("镜像线路仅供游客浏览"));
        }
    }

    #[tokio::test]
    async fn private_get_is_rejected_before_network() {
        let err = get(
            "http://127.0.0.1:1/private",
            Duration::from_secs(1),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("禁止访问"));
    }

    /// 手动跑：`cargo test --lib -- --ignored net::tests::diag -- --nocapture`
    /// 关掉 TUN、只留系统代理时跑一遍，能直接看出客户端有没有走代理。
    #[tokio::test]
    #[ignore = "联网测试：请求上游做网络自检，手动用 --ignored 运行"]
    async fn diag() {
        println!(
            "{}",
            serde_json::to_string_pretty(&diagnose().await).expect("json")
        );
    }
}
