// >>> hguox-wry-native-patches
// 本段由 scripts/patch-android-wry.mjs 幂等写入 src-tauri/gen/android/app/build.gradle.kts，请勿手改。
//
// 为什么要有这段：wry 0.57.1 在 cargo 构建期把 src/android/kotlin/*.kt 写进 gen 目录
// （tauri-cli 把 WRY_ANDROID_KOTLIN_FILES_OUT_DIR 指到 app/src/main/java/<identifier>/generated），
// 而 gen/ 在 .gitignore 里、每次 `tauri android init` 重建，所以那两份 Kotlin 只能在构建期改写。
// 里面有两处原生缺陷：上游 #597（多线程并发写非线程安全字段）与 #647（未处理渲染进程死亡）。
// 具体替换规则全部在 scripts/patch-android-wry.mjs，这里只负责在正确的时机把它叫起来。
val hguoxWryPatchScript = file("../../../../scripts/patch-android-wry.mjs")
val hguoxWryJavaDir = layout.projectDirectory.dir("src/main/java").asFile
val hguoxPatchWryTask = tasks.register("patchWryWebViewClient") {
    group = "hguox"
    description = "改写 wry 生成的 RustWebViewClient.kt / WryActivity.kt（上游 #597 并发、#647 渲染进程恢复）"
    // 生成目录里的 Kotlin 是 wry 的 build.rs 在 rustBuild* 里写出来的，必须排在它后面。
    mustRunAfter(tasks.matching { it.name.startsWith("rustBuild") })
    doLast {
        if (!hguoxWryPatchScript.isFile) {
            throw GradleException(
                "[hguox-wry-patch] 找不到补丁脚本：" + hguoxWryPatchScript.absolutePath + "\n" +
                    "  预期仓库根有 scripts/patch-android-wry.mjs（gen/android 必须在 src-tauri/gen/android）。"
            )
        }
        val exitCode = try {
            ProcessBuilder(
                "node",
                hguoxWryPatchScript.absolutePath,
                "--dir", hguoxWryJavaDir.absolutePath,
                "--require-files",
            )
                .directory(hguoxWryJavaDir)
                .inheritIO()
                .start()
                .waitFor()
        } catch (ex: java.io.IOException) {
            throw GradleException(
                "[hguox-wry-patch] 起不了 node（" + ex.message + "）。这个任务靠 node 跑 " +
                    "scripts/patch-android-wry.mjs；正常走 `pnpm tauri android build` 时 node 一定在 PATH。",
                ex
            )
        }
        if (exitCode != 0) {
            throw GradleException(
                "[hguox-wry-patch] 补丁脚本退出码 " + exitCode + "：" +
                    "上面有逐条规则的行号诊断。宁可构建失败，也不要出一个没打补丁却看不出来的包。"
            )
        }
    }
}
// 注意：`configureEach` 在 Gradle 8.14 的 Kotlin DSL 里收的是**接收者 lambda**（Task.() -> Unit），
// 不是 SAM Action——写成 `configureEach { it.dependsOn(...) }` 会 Unresolved reference: it，
// 整份 build.gradle.kts 编译不过（3.2.0 的安卓构建就死在这一点上）。
tasks.matching { it.name.startsWith("compile") && it.name.endsWith("Kotlin") }.configureEach {
    dependsOn(hguoxPatchWryTask)
}
// <<< hguox-wry-native-patches
