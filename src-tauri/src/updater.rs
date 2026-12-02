//! 安卓应用内升级（3.1.1）：下载 APK → 校验 → 拉起系统安装器。
//!
//! 3.1.0 及以前：`check_update` 拿到 `html_url`，前端 `open_url` 跳浏览器，用户在浏览器里
//! 自己下载、自己点安装。中途要过一堆网页与浏览器的下载提示，安卓上尤其容易断在
//! 「浏览器下载完成但找不到文件」。现在改成应用内一条链：
//!
//! 1. 本文件流式下载到应用私有 `cacheDir/updates/`（不落公共目录，不需要存储权限）；
//!    每 200ms 通过 `hg:update-progress` 事件回报「已下 / 总字节」，`update_cancel` 可中止；
//! 2. 结束前校验：字节数与 Release asset 的 `size` 一致；asset 带 `digest`
//!    （`sha256:…`）时再比对一次 SHA-256；不一致就删文件并拒绝安装；
//! 3. 安装交给 Kotlin 插件（`UpdaterPlugin.kt`）：
//!    `canRequestPackageInstalls()` 为 false 时先跳 `ACTION_MANAGE_UNKNOWN_APP_SOURCES`
//!    并把 `need_permission` 回给前端，授权回来后前端再点一次即可；
//!    授权了就走 `FileProvider` + `ACTION_VIEW`（`application/vnd.android.package-archive`），
//!    由系统安装器接管（它自己做签名校验与覆盖安装）；
//! 4. 清理：失败 / 取消 / 校验不过立刻删；装完的包留到**下次启动**再删
//!    （系统安装器还在读它），见 `purge_cache` 在 `lib.rs` 的 setup 里调用。
//!
//! 为什么不用 `PackageInstaller` 的 Session API：那要自己处理 Session 回调、结果码与
//! 重试，且同样绕不过「安装未知应用」授权；`ACTION_VIEW` 一条 intent，用户看到的是
//! 熟悉的系统安装界面，失败原因也由系统直接说。
//!
//! 平台边界：只有 Android 走这条路。桌面 / iOS 上这些命令一律回
//! `unsupported_platform`，前端在调用前就已经按平台分流（iOS 保持「提示 + 打开下载页」）。
//!
//! Kotlin 源在 `src-tauri/android/com/dusk/player/UpdaterPlugin.kt`（被跟踪），
//! 由 `scripts/inject-android-plugin.mjs` 注入 `src-tauri/gen/android`；
//! manifest 的 `REQUEST_INSTALL_PACKAGES` 与 provider 由 `scripts/patch-android-manifest.mjs`
//! 补进生成工程，`res/xml/file_paths.xml` 由注入脚本一起拷。
//!
//! 不引新依赖：网络用已有的 reqwest，摘要用已有的 ring，路径用 tauri 自带的 path 解析。

use serde_json::Value;
#[cfg(target_os = "android")]
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Manager;
#[cfg(target_os = "android")]
use tauri::Emitter;
#[cfg(target_os = "android")]
use std::io::Write;
#[cfg(target_os = "android")]
use std::time::{Duration, Instant};

/// 进度事件名（前端 `UPDATE_PROGRESS_EVENT` 必须与此一致）。
/// desktop 上没人 emit，但常量与单测要走同一份真值，所以不 cfg 掉。
#[allow(dead_code)]
pub const PROGRESS_EVENT: &str = "hg:update-progress";
/// 安卓 Kotlin 插件名（与 `UpdaterPlugin` 类名推导一致）。
pub const PLUGIN_NAME: &str = "updater";
/// 非 Android 平台的统一拒绝码：前端据此回退到旧逻辑（打开下载页）。
/// 安卓上所有命令都走真实现，这个常量就没有引用（cfg 分支的关系），不是漏用。
#[allow(dead_code)]
const UNSUPPORTED: &str = "unsupported_platform: 应用内安装只在 Android 上可用";
/// 单块最大写入量：4MiB 的网络分片一次落盘，别一条一条写。
#[cfg(target_os = "android")]
const PROGRESS_THROTTLE_MS: u128 = 200;
/// 多久没收到新数据就算卡死（弱网下 30s 一个字节都没有，基本就是断了）。
#[cfg(target_os = "android")]
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// 取消标志：一次只允许一个下载在跑（设置页同一时刻也只可能有一个）。
static CANCEL: AtomicBool = AtomicBool::new(false);

/// Kotlin 插件句柄。必须包一层 newtype：`PluginHandle<R>` 已经被
/// orientation 插件 `manage` 过，同类型二次 manage 会 panic。
#[cfg(target_os = "android")]
pub struct MobileHandle<R: tauri::Runtime>(pub tauri::plugin::PluginHandle<R>);

/// 注册插件（desktop / iOS 上是空插件，不占任何钩子）。
pub fn plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::<R, ()>::new(PLUGIN_NAME)
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            {
                match api.register_android_plugin("com.dusk.player", "UpdaterPlugin") {
                    Ok(handle) => {
                        app.manage(MobileHandle(handle));
                        eprintln!("[updater] Kotlin 插件注册成功");
                    }
                    Err(error) => {
                        /* 注册不上不影响「检查更新 / 打开下载页」，只是不能应用内安装。 */
                        eprintln!("[updater] Kotlin 插件注册失败（应用内安装不可用）：{error}");
                    }
                }
            }
            #[cfg(not(target_os = "android"))]
            let _ = (&app, &api);
            Ok(())
        })
        .build()
}

/* ── 路径与清理 ───────────────────────────────────────── */

/// 下载目录：`cacheDir/updates`（Tauri 的 `app_cache_dir` 在安卓上就是 `Context.getCacheDir()`）。
/// 用 cacheDir 而不是 filesDir：系统空间紧张时可以整目录回收，且卸载即清。
fn updates_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_cache_dir()
        .or_else(|_| app.path().app_local_data_dir())
        .map_err(|e| format!("update_path: 拿不到应用私有目录（{e}）"))?;
    let dir = base.join("updates");
    std::fs::create_dir_all(&dir).map_err(|e| format!("update_path: 建目录失败（{e}）"))?;
    Ok(dir)
}

/// 删掉 `updates/` 下所有文件（启动时 / 安装包用完之后）。
pub fn purge_cache(app: &tauri::AppHandle) {
    let Ok(dir) = updates_dir(app) else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// 文件名只留安全字符：URL 里的最后一段，不以 `.apk` 结尾就退回固定名。
/// （只有 Android 的下载路径用得到；host 上靠单测覆盖，故 allow dead_code。）
#[allow(dead_code)]
fn apk_name(url: &str) -> String {
    let last = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .unwrap_or("");
    let cleaned: String = last
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    if cleaned.to_ascii_lowercase().ends_with(".apk") && cleaned.len() > 4 && !cleaned.contains("..") && !cleaned.starts_with('.') {
        cleaned
    } else {
        "HGuoX-update.apk".to_string()
    }
}

#[allow(dead_code)]
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 归一化 Release asset 的 digest：`sha256:AB…` / `AB…` 都接受，其它算法一律忽略
/// （只认 sha256，别的我们也算不出来）。
pub fn normalize_sha256(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    let value = match raw.split_once(':') {
        Some((kind, hex)) => {
            if !kind.eq_ignore_ascii_case("sha256") {
                return None;
            }
            hex
        }
        None => raw,
    };
    let value = value.trim().to_ascii_lowercase();
    if value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(value)
    } else {
        None
    }
}

#[cfg(target_os = "android")]
fn emit_progress(app: &tauri::AppHandle, downloaded: u64, total: u64, done: bool) {
    let _ = app.emit(
        PROGRESS_EVENT,
        json!({ "downloaded": downloaded, "total": total, "done": done }),
    );
}

/* ── 命令 ─────────────────────────────────────────────── */

/// 流式下载 APK 到应用私有目录。返回 `{ path, bytes, sha256 }`。
///
/// `size` / `sha256` 来自 Release asset（`check_update` 里的 `asset.size` / `asset.sha256`），
/// 可以缺；缺了就只能做「下载完整 + 文件是 zip」这类弱校验，前端仍会允许安装。
#[tauri::command]
pub async fn update_download(
    app: tauri::AppHandle,
    url: String,
    size: Option<u64>,
    sha256: Option<String>,
) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (&app, &url, &size, &sha256);
        Err(UNSUPPORTED.to_string())
    }
    #[cfg(target_os = "android")]
    {
        download_impl(app, url, size, sha256).await
    }
}

/// 取消正在进行的下载：下一次分片检查时生效，半成品文件会被删掉。
#[tauri::command]
pub async fn update_cancel() -> Result<(), String> {
    CANCEL.store(true, Ordering::SeqCst);
    Ok(())
}

/// 清理 `updates/` 下的残包（前端在「安装已拉起」之后再调一次也无害）。
#[tauri::command]
pub async fn update_cleanup(app: tauri::AppHandle) -> Result<(), String> {
    purge_cache(&app);
    Ok(())
}

/// 拉起系统安装器。返回 `{ status: "launched" | "need_permission" }`。
#[tauri::command]
pub async fn update_install(app: tauri::AppHandle, path: String) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (&app, &path);
        Err(UNSUPPORTED.to_string())
    }
    #[cfg(target_os = "android")]
    {
        if !std::path::Path::new(&path).is_file() {
            return Err(format!("update_missing: 安装包不存在（{path}）"));
        }
        let handle = app
            .try_state::<MobileHandle<tauri::Wry>>()
            .ok_or_else(|| "updater 插件未注册".to_string())?;
        handle
            .0
            .run_mobile_plugin_async::<Value>("installApk", json!({ "path": path }))
            .await
            .map_err(|error| format!("installApk 失败：{error}"))
    }
}

/// 是否已允许「安装未知应用」（Android 8+ 才有这个概念，低版本恒 true）。
#[tauri::command]
pub async fn update_install_permission(app: tauri::AppHandle) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = &app;
        Err(UNSUPPORTED.to_string())
    }
    #[cfg(target_os = "android")]
    {
        let handle = app
            .try_state::<MobileHandle<tauri::Wry>>()
            .ok_or_else(|| "updater 插件未注册".to_string())?;
        handle
            .0
            .run_mobile_plugin_async::<Value>("installPermission", json!({}))
            .await
            .map_err(|error| format!("installPermission 失败：{error}"))
    }
}

/* ── 实现（仅 Android 编进包里） ───────────────────────── */

#[cfg(target_os = "android")]
async fn download_impl(
    app: tauri::AppHandle,
    url: String,
    size: Option<u64>,
    sha256: Option<String>,
) -> Result<Value, String> {
    use ring::digest::{Context, SHA256};

    if !url.starts_with("https://") {
        return Err("update_bad_url: 下载地址必须是 https".to_string());
    }
    let expected_size = size.filter(|n| *n > 0);
    let expected_hash = normalize_sha256(sha256.as_deref());

    let dir = updates_dir(&app)?;
    /* 上一次的残包先清掉：同一个文件名不覆盖会让「大小一致」的校验假通过。 */
    purge_cache(&app);
    let final_path = dir.join(apk_name(&url));
    let part_path = dir.join(format!("{}.part", apk_name(&url)));

    CANCEL.store(false, Ordering::SeqCst);

    let client = reqwest::Client::builder()
        .user_agent(concat!("HGuoX/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        /* 不压缩：APK 本身是 zip，开了 gzip 会让 content-length 与实际落盘字节对不上。 */
        .no_gzip()
        .no_brotli()
        .redirect(reqwest::redirect::Policy::limited(6))
        .build()
        .map_err(|e| format!("update_network: 无法创建下载客户端（{e}）"))?;

    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("update_network: 连不上下载地址（{e}）"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("update_http: 下载地址返回 HTTP {status}"));
    }
    let total = response.content_length().or(expected_size).unwrap_or(0);
    /* 服务器声明的长度与 Release 声明不一致：一个字节都不用下。 */
    if let (Some(expect), Some(remote)) = (expected_size, response.content_length()) {
        if expect != remote {
            return Err(format!(
                "update_size_mismatch: 服务器 {remote} 字节 ≠ Release 声明 {expect} 字节"
            ));
        }
    }

    emit_progress(&app, 0, total, false);

    let mut response = response;
    let mut file = std::fs::File::create(&part_path)
        .map_err(|e| format!("update_path: 建临时文件失败（{e}）"))?;
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, &mut file);
    let mut hasher = Context::new(&SHA256);
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();

    loop {
        if CANCEL.load(Ordering::SeqCst) {
            drop(writer);
            let _ = std::fs::remove_file(&part_path);
            emit_progress(&app, downloaded, total, true);
            return Err("update_cancelled: 已取消下载".to_string());
        }
        let chunk = match tokio::time::timeout(STALL_TIMEOUT, response.chunk()).await {
            Err(_) => {
                drop(writer);
                let _ = std::fs::remove_file(&part_path);
                return Err("update_network: 下载中断（30 秒没有新数据）".to_string());
            }
            Ok(Err(error)) => {
                drop(writer);
                let _ = std::fs::remove_file(&part_path);
                return Err(format!("update_network: 下载中断（{error}）"));
            }
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => chunk,
        };
        hasher.update(&chunk);
        writer
            .write_all(&chunk)
            .map_err(|e| {
                let _ = std::fs::remove_file(&part_path);
                format!("update_path: 写入失败（{e}）")
            })?;
        downloaded += chunk.len() as u64;
        if last_emit.elapsed().as_millis() >= PROGRESS_THROTTLE_MS {
            last_emit = Instant::now();
            emit_progress(&app, downloaded, total, false);
        }
    }
    writer
        .flush()
        .map_err(|e| format!("update_path: 落盘失败（{e}）"))?;
    drop(writer);
    drop(file);

    /* ── 校验：先大小、再指纹。任何一项不过都删文件，绝不留半成品 ── */
    if let Some(expect) = expected_size {
        if downloaded != expect {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "update_size_mismatch: 实际下载 {downloaded} 字节 ≠ Release 声明 {expect} 字节"
            ));
        }
    }
    let actual_hash = hex(hasher.finish().as_ref());
    if let Some(expect) = &expected_hash {
        if !actual_hash.eq_ignore_ascii_case(expect) {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "update_sha256_mismatch: 指纹 {actual_hash} ≠ Release 声明 {expect}"
            ));
        }
    }
    /* 至少得是个 APK：zip 头 `PK\x03\x04`，防的是「下载地址返回了一个 HTML 错误页」。 */
    {
        use std::io::Read;
        let mut head = [0u8; 4];
        if let Ok(mut probe) = std::fs::File::open(&part_path) {
            if probe.read_exact(&mut head).is_err() || &head[..2] != b"PK" {
                let _ = std::fs::remove_file(&part_path);
                return Err("update_not_apk: 下载到的不是安装包（可能被拦截页替换）".to_string());
            }
        }
    }

    std::fs::rename(&part_path, &final_path)
        .map_err(|e| format!("update_path: 重命名安装包失败（{e}）"))?;
    emit_progress(&app, downloaded, total.max(downloaded), true);
    eprintln!(
        "[updater] 下载完成 {} 字节 → {}（sha256 {}）",
        downloaded,
        final_path.display(),
        actual_hash
    );
    Ok(json!({
        "path": final_path.to_string_lossy(),
        "bytes": downloaded,
        "sha256": actual_hash,
    }))
}

/* ── 单测（3.1.1 验收：校验与文件名解析） ───────────────
 * 下载本身要在真机上跑（网络 + 应用私有目录），这里只钉住「不需要设备就能判」的纯逻辑：
 * digest 归一化（Release 的 `digest` 有多种写法）、文件名安全化、十六进制摘要。
 * 跑法：cargo test --lib updater
 */
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_accepts_github_digest_format() {
        let raw = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789ABCDEF";
        assert_eq!(
            normalize_sha256(Some(raw)).as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn sha256_accepts_bare_hex() {
        let raw = "ABCDEF0123456789abcdef0123456789ABCDEF0123456789abcdef0123456789";
        assert_eq!(
            normalize_sha256(Some(raw)).as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
    }

    #[test]
    fn sha256_rejects_other_algorithms_and_short_values() {
        assert_eq!(normalize_sha256(Some("md5:0123456789abcdef")), None);
        assert_eq!(normalize_sha256(Some("sha256:deadbeef")), None);
        assert_eq!(normalize_sha256(Some("")), None);
        assert_eq!(normalize_sha256(None), None);
    }

    #[test]
    fn apk_name_from_release_url() {
        assert_eq!(
            apk_name("https://github.com/feyakit/HGuoX/releases/download/v3.1.1/HGuoX-3.1.1-arm64.apk"),
            "HGuoX-3.1.1-arm64.apk"
        );
        /* 查询串不能进文件名 */
        assert_eq!(apk_name("https://example.com/a/HGuoX.apk?token=1#x"), "HGuoX.apk");
        /* 不是 apk 就退回固定名，避免装到别的东西 */
        assert_eq!(apk_name("https://example.com/a/setup.exe"), "HGuoX-update.apk");
        /* 路径穿越字符被替换 */
        assert_eq!(apk_name("https://example.com/a/b..%2F..%2Fx.apk"), "HGuoX-update.apk");
    }

    #[test]
    fn hex_is_lowercase_pairs() {
        assert_eq!(hex(&[0x00, 0x0f, 0xff]), "000fff");
    }

    #[test]
    fn progress_event_name_is_stable() {
        /* 前端 `UPDATE_PROGRESS_EVENT` 与 `listen()` 必须同名，改名是破坏性变更。 */
        assert_eq!(PROGRESS_EVENT, "hg:update-progress");
        assert_eq!(PLUGIN_NAME, "updater");
    }
}
