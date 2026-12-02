package com.dusk.player

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.core.content.FileProvider
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File

/**
 * 应用内升级的「最后一米」：把 Rust 下好的 APK 交给系统安装器。
 *
 * 为什么不是 Rust 里的裸 JNI：与 OrientationPlugin 同一个理由 —— JNI 抛出的 Java 异常
 * 没人 check/clear 会把进程带走；走 Tauri 插件通道，失败只是 Rust 侧的 Err。
 *
 * 三个关键点：
 *  1. 安卓 8.0（API 26）起装包要先拿到「安装未知应用」授权，否则 startActivity 直接
 *     SecurityException。没授权时不硬装，先跳 `ACTION_MANAGE_UNKNOWN_APP_SOURCES`，
 *     并把 `need_permission` 回给前端，前端提示「允许后回来再点一次」。
 *  2. 文件必须经 FileProvider 授出（私有目录的 file:// 从 API 24 起会被系统拒绝）。
 *     authority 与 manifest 里 `android:authorities="${applicationId}.fileprovider"` 一致，
 *     路径白名单在 `res/xml/file_paths.xml`（只放 cacheDir/updates 与 filesDir/updates）。
 *     FileProvider 自己会拒绝白名单外的路径 —— 前端就算传了个别的路径也装不了。
 *  3. 只发 ACTION_VIEW + application/vnd.android.package-archive，让系统安装器接管：
 *     签名校验、覆盖升级、失败原因提示都是系统在说，比我们自绘界面更可靠。
 *
 * 仓库内被跟踪的位置：src-tauri/android/com/dusk/player/UpdaterPlugin.kt，
 * 由 scripts/inject-android-plugin.mjs 注入 src-tauri/gen/android（gen 是 gitignore 的生成目录）。
 */
@InvokeArg
class InstallApkArgs {
    /** Rust 侧 `update_download` 返回的绝对路径（应用私有 cacheDir/updates 下的 .apk）。 */
    var path: String = ""
}

@TauriPlugin
class UpdaterPlugin(private val activity: Activity) : Plugin(activity) {

    /** 是否已允许「安装未知应用」。API < 26 没有这个开关，恒 true。 */
    private fun canInstall(): Boolean =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            activity.packageManager.canRequestPackageInstalls()
        } else {
            true
        }

    /** 跳系统「安装未知应用」授权页（本应用那一条）。 */
    private fun openInstallSettings() {
        val intent = Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES)
            .setData(Uri.parse("package:" + activity.packageName))
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        activity.startActivity(intent)
    }

    @Command
    fun installPermission(invoke: Invoke) {
        try {
            invoke.resolve(JSObject().apply { put("granted", canInstall()) })
        } catch (error: Throwable) {
            invoke.reject(error.message ?: "installPermission failed")
        }
    }

    @Command
    fun installApk(invoke: Invoke) {
        activity.runOnUiThread {
            try {
                val args = invoke.parseArgs(InstallApkArgs::class.java)
                val file = File(args.path)
                if (!file.isFile || file.length() <= 0L) {
                    invoke.reject("apk_missing: 安装包不存在或为空")
                    return@runOnUiThread
                }
                /* 没授权 → 只引导，不装。用户从设置页回来后前端再调一次。 */
                if (!canInstall()) {
                    try {
                        openInstallSettings()
                    } catch (error: Throwable) {
                        invoke.reject("open_settings_failed: " + (error.message ?: ""))
                        return@runOnUiThread
                    }
                    invoke.resolve(JSObject().apply { put("status", "need_permission") })
                    return@runOnUiThread
                }
                val uri = FileProvider.getUriForFile(
                    activity,
                    activity.packageName + ".fileprovider",
                    file,
                )
                val intent = Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uri, "application/vnd.android.package-archive")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                activity.startActivity(intent)
                invoke.resolve(JSObject().apply { put("status", "launched") })
            } catch (error: Throwable) {
                /* 任何异常都只 reject：抛出去会让 WebView 那条链跟着崩。 */
                invoke.reject(error.message ?: "installApk failed")
            }
        }
    }
}
