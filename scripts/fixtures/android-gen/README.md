# scripts/fixtures/android-gen —— wry 0.57.1 生成的 Kotlin「快照」

`scripts/test-android-wry-patch.mjs` 用这三个文件搭一棵假的 `src-tauri/gen/android/app`，验证
`scripts/patch-android-wry.mjs` 的替换规则、幂等与失败诊断。本机没有 JDK，跑不了 gradle，
这是能做到的最接近真机的静态验证。

| 文件 | 来源 |
|---|---|
| `generated/RustWebViewClient.kt` | `wry 0.57.1` crate（crates.io，sha256 `759c50ddad0ef9913bb5496cb9d509a50433a3b78cb0238d61105526589cf0e9`，与 `src-tauri/Cargo.lock` 里的 wry 校验和一致）的 `src/android/kotlin/RustWebViewClient.kt`，按 `wry/build.rs` 的方式生成：加 `/* THIS FILE IS AUTO-GENERATED. DO NOT MODIFY!! */` + 空行，`{{package}}`→`com.dusk.player`（`tauri.conf.json` 的 identifier），`{{class-extension}}`→空（我们没有用该扩展点） |
| `generated/WryActivity.kt` | 同上，来自 `src/android/kotlin/WryActivity.kt` |
| `app.build.gradle.kts` | `tauri-cli 2.10.1` 的 `templates/mobile/android/app/build.gradle.kts` 渲染结果（identifier `com.dusk.player`、minSdk 24、三个 ABI），只保留结构与末尾 `apply(from = "tauri.build.gradle.kts")`；用于验证 Gradle 任务注入的位置与幂等 |

**这些是生成文件的快照，不是模板原文**：生成文件比模板多两行注释头，所以
「模板第 N 行」=「生成文件第 N+2 行」。报告里的行号同时给两边，测试会断言这个偏移。

## 什么时候要重新生成

`src-tauri/Cargo.lock` 里 wry 版本一变，就按下面步骤重做，并同步改
`scripts/patch-android-wry.mjs` 的 `RULES`（锚点抄自新模板）：

```bash
cd /tmp && curl -sSLO https://static.crates.io/crates/wry/wry-<版本>.crate && tar xzf wry-<版本>.crate
# 取 src/android/kotlin/{RustWebViewClient,WryActivity}.kt，套 wry/build.rs 的两行注释头，
# 把 {{package}} / {{package-unescaped}} / {{library}} / {{class-extension}} 换成实际值
node scripts/test-android-wry-patch.mjs   # 必须全绿
```

**别在没确认新模板的情况下跳着改锚点**：锚点对不上时补丁脚本会直接让构建失败（这是有意的）。
