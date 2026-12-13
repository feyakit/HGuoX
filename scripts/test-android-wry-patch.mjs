#!/usr/bin/env node
/**
 * scripts/patch-android-wry.mjs 的静态验证（不需要 JDK / Android SDK / 真机）。
 *
 * 为什么这样验：wry 生成的 Kotlin 只有在 `pnpm tauri android build` 里才存在，本机没有 JDK，
 * 跑不了 gradle。所以这里拿 crates.io 上 wry 0.57.1 的原始模板（已按 tauri-cli 的方式生成好，
 * 见 scripts/fixtures/android-gen/README.md）搭一棵假的 gen 目录，用**和 Gradle 任务完全一样的
 * 命令行**跑真脚本，然后对结果做内容断言、幂等断言、以及「故意弄坏」的失败可诊断断言。
 *
 * 用法：node scripts/test-android-wry-patch.mjs [--print]
 */
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const patcher = join(repoRoot, "scripts", "patch-android-wry.mjs");
const fixtureRoot = join(repoRoot, "scripts", "fixtures", "android-gen");
const showCode = process.argv.includes("--print");

const results = [];
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  console.log(`${ok ? "✓" : "✗"} ${name}${ok || !detail ? "" : `\n    ${detail.replace(/\n/g, "\n    ")}`}`);
}
function fail(name, detail) {
  check(name, false, detail);
}

const sha = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const read = (path) => readFileSync(path, "utf8").replace(/\r\n/g, "\n");
const count = (text, needle) => text.split(needle).length - 1;
const lines = (text) => text.split("\n");

/** 建一棵假的 gen/android/app 目录，只放本次要用到的两个文件。 */
function makeTree() {
  const root = mkdtempSync(join(tmpdir(), "hguox-wry-patch-"));
  const app = join(root, "app");
  const gen = join(app, "src", "main", "java", "com", "dusk", "player", "generated");
  mkdirSync(gen, { recursive: true });
  cpSync(join(fixtureRoot, "generated"), gen, { recursive: true });
  cpSync(join(fixtureRoot, "app.build.gradle.kts"), join(app, "build.gradle.kts"));
  return { root, app, gen, gradle: join(app, "build.gradle.kts") };
}

/** 和 Gradle 任务注入的那条命令行一致。 */
function run(tree, extra = []) {
  return spawnSync(
    process.execPath,
    [patcher, "--dir", tree.gen, "--gradle", tree.gradle, "--require-files", ...extra],
    { encoding: "utf8", env: { ...process.env, TAURI_ENV_PLATFORM: "" } }
  );
}

/* ---------------------------------------------------------------- 1. 前提 */
{
  const lock = read(join(repoRoot, "src-tauri", "Cargo.lock"));
  const hit = /\[\[package\]\]\nname = "wry"\nversion = "([^"]+)"/.exec(lock);
  check(
    "Cargo.lock 里 wry 是 0.57.1（补丁只对这个版本的模板负责）",
    hit && hit[1] === "0.57.1",
    `实际读到：${hit ? hit[1] : "没找到"}`
  );
}

/* ------------------------------------------------- 2. 固件与模板行号对齐 */
{
  // 生成的 Kotlin 比 wry 模板多两行自动生成注释头，报告里的行号靠这个偏移换算，这里钉死。
  const rust = lines(read(join(fixtureRoot, "generated", "RustWebViewClient.kt")));
  const act = lines(read(join(fixtureRoot, "generated", "WryActivity.kt")));
  const cases = [
    ["RustWebViewClient.kt:19 = mutableMapOf", rust[18], "    private val interceptedState = mutableMapOf<String, Boolean>()"],
    ["RustWebViewClient.kt:21 = lastInterceptedUrl", rust[20], "    private var lastInterceptedUrl: Uri? = null"],
    ["RustWebViewClient.kt:22 = pendingUrlRedirect", rust[21], "    private var pendingUrlRedirect: String? = null"],
    ["RustWebViewClient.kt:57 = interceptedState 写入", rust[56], "            interceptedState[request.url.toString()] = response != null"],
    ["RustWebViewClient.kt:99-102 = onReceivedError 尾部", rust.slice(98, 102).join("\n"), "        } else {\n            super.onReceivedError(view, request, error)\n        }\n    }"],
    ["WryActivity.kt:43 = var id: Int = 0", act[42], "    var id: Int = 0"],
    ["WryActivity.kt:154-156 = onPause 里的 onPause()", act.slice(153, 156).join("\n"), "        if (::mWebView.isInitialized) {\n            mWebView.onPause()\n        }"],
  ];
  for (const [name, actual, expected] of cases) {
    check(`固件行号：${name}`, actual === expected, `实际内容是「${actual}」`);
  }
  check(
    "固件里没有残留的 handlebars 占位符",
    !read(join(fixtureRoot, "generated", "RustWebViewClient.kt")).includes("{{") &&
      !read(join(fixtureRoot, "generated", "WryActivity.kt")).includes("{{")
  );
}

/* ------------------------------------------------------- 3. 首次打补丁 */
const tree = makeTree();
const rustPath = join(tree.gen, "RustWebViewClient.kt");
const actPath = join(tree.gen, "WryActivity.kt");
const beforeRust = read(rustPath);
const beforeAct = read(actPath);
const first = run(tree, showCode ? ["--print"] : []);

check("首次运行退出码 0", first.status === 0, first.stderr || first.stdout);
check("首次运行改完 6 条 RustWebViewClient 规则", /RustWebViewClient\.kt：6 条已改/.test(first.stdout), first.stdout);
check("首次运行改完 2 条 WryActivity 规则", /WryActivity\.kt：2 条已改/.test(first.stdout), first.stdout);

const rust = read(rustPath);
const act = read(actPath);

/* A8 上游 #597 */
const a8 = [
  ["interceptedState 换成 ConcurrentHashMap", count(rust, "java.util.concurrent.ConcurrentHashMap<String, Boolean>()"), 1],
  ["代码里不再有 mutableMapOf（只剩注释里的说明）", count(rust, "mutableMapOf<String, Boolean>()"), 0],
  ["lastInterceptedUrl 加了 @Volatile", count(rust, "@Volatile private var lastInterceptedUrl"), 1],
  ["pendingUrlRedirect 加了 @Volatile", count(rust, "@Volatile private var pendingUrlRedirect"), 1],
  ["interceptedState 只在主帧写", count(rust, "if (request.isForMainFrame) {"), 1],
];
for (const [name, actual, expected] of a8) {
  check(`A8 #597：${name}`, actual === expected, `出现 ${actual} 次（期望 ${expected}）`);
}
check(
  "A8 #597：主帧判断确实包住了原来那句写入",
  rust.includes("if (request.isForMainFrame) {\n                interceptedState[request.url.toString()] = response != null\n            }")
);

/* A7 上游 #647 */
const a7 = [
  ["RustWebViewClient 覆写了 onRenderProcessGone", count(rust, "override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean"), 1],
  ["覆写带 @TargetApi(O)（API 24/25 上不会被调用）", count(rust, "@android.annotation.TargetApi(android.os.Build.VERSION_CODES.O)"), 1],
  ["记录 didCrash()", count(rust, "detail.didCrash()"), 1],
  ["销毁死 WebView（destroy）", count(rust, "view.destroy()"), 1],
  ["在主线程 recreate() 宿主 Activity", count(rust, "activity.recreate()"), 1],
  ["节流：30 秒冷却", count(rust, "HGUOX_RECOVERY_COOLDOWN_MS = 30_000L"), 1],
  ["节流：10 分钟窗口内最多 3 次", count(rust, "HGUOX_RECOVERY_MAX_IN_WINDOW = 3"), 1],
  ["WryActivity 加了重建标记", count(act, "internal var hguoxRecreatingForRenderLoss"), 1],
  ["WryActivity 覆写 isChangingConfigurations()", count(act, "override fun isChangingConfigurations(): Boolean"), 1],
  ["isChangingConfigurations 尊重 isFinishing", count(act, "(hguoxRecreatingForRenderLoss && !isFinishing)"), 1],
  ["onPause 在重建途中不再碰死 WebView", count(act, "::mWebView.isInitialized && !hguoxRecreatingForRenderLoss"), 1],
  ["构造签名没被破坏（RustWebViewClient(webView, context)）", count(rust, "class RustWebViewClient(webView: RustWebView, context: Context): WebViewClient()"), 1],
  ["context 走弱引用，不漏 Activity", count(rust, "hguoxHostContextRef = java.lang.ref.WeakReference(context)"), 1],
];
for (const [name, actual, expected] of a7) {
  check(`A7 #647：${name}`, actual === expected, `出现 ${actual} 次（期望 ${expected}）`);
}
check(
  "A7 #647：onRenderProcessGone 落在 onReceivedError 之后、类体收尾括号之前",
  rust.indexOf("override fun onRenderProcessGone(") > rust.indexOf("super.onReceivedError(view, request, error)") &&
    rust.indexOf("override fun onRenderProcessGone(") < rust.trimEnd().lastIndexOf("}"),
  ""
);
check("A7 #647：Activity 查找辅助函数与覆写一起进来了", rust.includes("private fun hguoxFindWryActivity(ctx: Context?): WryActivity?"));

/* 结构自检：括号配平 + 行数只增不减（本机没有 Kotlin 编译器，这是能做到的结构级证据） */
function balance(text, open, close) {
  let depth = 0;
  let min = 0;
  for (const char of text) {
    if (char === open) depth += 1;
    else if (char === close) {
      depth -= 1;
      min = Math.min(min, depth);
    }
  }
  return { end: depth, min };
}
for (const [name, text, before] of [
  ["RustWebViewClient.kt", rust, beforeRust],
  ["WryActivity.kt", act, beforeAct],
]) {
  const braces = balance(text, "{", "}");
  const parens = balance(text, "(", ")");
  check(
    `${name}：花括号配平且没有提前闭合`,
    braces.end === 0 && braces.min >= 0,
    `end=${braces.end} min=${braces.min}`
  );
  check(`${name}：圆括号配平`, parens.end === 0 && parens.min >= 0, `end=${parens.end} min=${parens.min}`);
  check(
    `${name}：原有行都还在（行数只增不减）`,
    lines(text).length > lines(before).length && text.includes(lines(before).at(-2))
  );
  check(`${name}：文件末尾仍是类体的收尾括号`, text.trimEnd().endsWith("}"));
  check(`${name}：片段文件自己的说明块没被写进来`, !text.includes("本文件不参与编译") && !text.includes("片段："));
}

/* --------------------------------------------------------- 4. Gradle 注入 */
{
  const gradle = read(tree.gradle);
  check("Gradle 任务：只注入一块（首尾标记各一次）", count(gradle, "// >>> hguox-wry-native-patches") === 1 && count(gradle, "// <<< hguox-wry-native-patches") === 1);
  check("Gradle 任务：注册名是 patchWryWebViewClient", count(gradle, 'tasks.register("patchWryWebViewClient")') === 1);
  check("Gradle 任务：排在 rustBuild* 之后", gradle.includes('mustRunAfter(tasks.matching { it.name.startsWith("rustBuild") })'));
  check("Gradle 任务：路径在配置期取好（不留执行期 rootProject/layout 调用，config-cache 安全）", !/doLast \{[\s\S]*?(rootProject|layout\.projectDirectory)/.test(gradle.slice(gradle.indexOf("doLast {"))));
  // 3.2.0 的安卓构建就死在这一行：`configureEach { it.dependsOn(...) }`。Gradle 8.14 的
  // Kotlin DSL 里 configureEach 收的是**接收者 lambda**（Task.() -> Unit），`it` 根本不存在，
  // 于是整份 build.gradle.kts 编译不过（Unresolved reference: it）。
  // 脚本级编译只能靠真 Gradle，那一档由 CI 的安卓 job 兜；这里做两件能提前拦住的事：
  //   ① 生成出来的 build.gradle.kts 必须**逐字节**等于「固件 + 注入块」——注入被写坏先红在这；
  //   ② 花括号/圆括号配平，且每个 configureEach 的函数体里不许出现 `it.`（接收者 lambda 没有 it）。
  const blockFile = join(repoRoot, "scripts", "android", "wry-patch-task.gradle.kts");
  const blockText = read(blockFile).replace(/\r\n/g, "\n").replace(/^\uFEFF/, "").trim();
  const fixtureGradle = read(join(fixtureRoot, "app.build.gradle.kts")).replace(/\r\n/g, "\n").replace(/^\uFEFF/, "");
  const expectedGradle = `${fixtureGradle.trimEnd()}\n\n${blockText}\n`;
  check(
    "Gradle 注入：生成后的 build.gradle.kts 与「固件 + 注入块」逐字节相同",
    gradle === expectedGradle,
    gradle === expectedGradle ? "" : `实际 ${gradle.length} 字符 / 期望 ${expectedGradle.length} 字符`
  );

  const gradleBraces = balance(gradle, "{", "}");
  check("Gradle 注入：文件花括号配平且没有提前闭合", gradleBraces.end === 0 && gradleBraces.min >= 0, `end=${gradleBraces.end} min=${gradleBraces.min}`);
  check("Gradle 注入：文件圆括号配平", balance(gradle, "(", ")").end === 0);

  const blockSpan = gradle.slice(gradle.indexOf("// >>> hguox-wry-native-patches"), gradle.indexOf("// <<< hguox-wry-native-patches"));
  // 注释里会提到「别写 configureEach { it.… }」，所以先去掉注释再扫，否则会把自己吓红。
  const blockCode = blockSpan
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .split("\n")
    .map((line) => line.replace(/\/\/.*$/, ""))
    .join("\n");
  const bodies = [];
  for (let at = blockCode.indexOf("configureEach"); at !== -1; at = blockCode.indexOf("configureEach", at + 1)) {
    const open = blockCode.indexOf("{", at);
    const close = blockCode.indexOf("}", open);
    if (open === -1 || close === -1) break;
    bodies.push(blockCode.slice(open + 1, close));
  }
  check("Gradle 任务：至少有一处 configureEach 函数体", bodies.length > 0, `找到 ${bodies.length} 处`);
  check(
    "Gradle 任务：configureEach 函数体里不出现 it.（接收者 lambda 没有 it，写了就编译不过）",
    bodies.every((body) => !/^\s*it\./m.test(body)),
    bodies.filter((body) => /^\s*it\./m.test(body)).join("\n---\n")
  );
  check(
    "Gradle 任务：被 compile*Kotlin 依赖（函数体里直接 dependsOn 补丁任务）",
    bodies.some((body) => /^\s*dependsOn\(hguoxPatchWryTask\)\s*$/m.test(body))
  );
  check("Gradle 任务：调用脚本时带 --require-files", gradle.includes('"--require-files"'));
  check("Gradle 任务：注入在 build.gradle.kts 末尾（apply(from) 之后）", gradle.indexOf("apply(from = \"tauri.build.gradle.kts\")") < gradle.indexOf("// >>> hguox-wry-native-patches"));

  const relPath = /val hguoxWryPatchScript = file\("([^"]+)"\)/.exec(gradle);
  const resolved = relPath ? resolve(repoRoot, "src-tauri", "gen", "android", "app", relPath[1]) : null;
  check(
    "Gradle 任务：脚本相对路径从 app/ 解析得到仓库根 scripts/patch-android-wry.mjs",
    resolved === patcher && existsSync(patcher),
    `解析成 ${resolved}`
  );
}

/* ------------------------------------------------------------ 5. 幂等 */
{
  const hashRust = sha(rustPath);
  const hashAct = sha(actPath);
  const hashGradle = sha(tree.gradle);
  const second = run(tree);
  check("第二次运行退出码 0", second.status === 0, second.stderr || second.stdout);
  check(
    "第二次运行没有改任何 .kt（两处都是 0 条已改）",
    count(second.stdout, "0 条已改") === 2,
    second.stdout
  );
  check("幂等：RustWebViewClient.kt hash 不变", sha(rustPath) === hashRust);
  check("幂等：WryActivity.kt hash 不变", sha(actPath) === hashAct);
  check("幂等：build.gradle.kts hash 不变", sha(tree.gradle) === hashGradle);
}

/* ------------------------------------------- 6. 已注入的旧块会被刷新 */
{
  const tree2 = makeTree();
  run(tree2);
  writeFileSync(tree2.gradle, read(tree2.gradle).replace("上游 #597 并发", "上游 #597 并发-STALE"));
  const refresh = run(tree2);
  const gradle = read(tree2.gradle);
  check("旧块会被原地刷新（不留 STALE 内容）", refresh.status === 0 && !gradle.includes("STALE") && count(gradle, "// >>> hguox-wry-native-patches") === 1);
  const hash = sha(tree2.gradle);
  run(tree2);
  check("刷新后再跑一次 hash 仍不变", sha(tree2.gradle) === hash);
  rmSync(tree2.root, { recursive: true, force: true });
}

/* --------------------------------------------- 7. 失败必须说清是哪一行 */
{
  const tree3 = makeTree();
  const act3 = join(tree3.gen, "WryActivity.kt");
  writeFileSync(act3, read(act3).replace("    var id: Int = 0", "    var activityId: Int = 0"));
  const hash = sha(act3);
  const drift = run(tree3);
  check("锚点漂移：退出码是 1（不静默跳过）", drift.status === 1, `status=${drift.status}`);
  check("锚点漂移：报出规则名", drift.stderr.includes("a7-activity-recreate-flag"), drift.stderr);
  check("锚点漂移：报出文件与第 43 行", drift.stderr.includes("WryActivity.kt") && drift.stderr.includes("第 43 行"), drift.stderr);
  check("锚点漂移：报出期望锚点原文", drift.stderr.includes("var id: Int = 0"), drift.stderr);
  check("锚点漂移：失败时没写坏文件", sha(act3) === hash);
  rmSync(tree3.root, { recursive: true, force: true });
}

{
  const tree4 = makeTree();
  rmSync(join(tree4.gen, "RustWebViewClient.kt"));
  const missing = run(tree4);
  check("缺文件：退出码 1", missing.status === 1, `status=${missing.status}`);
  check(
    "缺文件：说清是哪个文件 + wry 版本",
    missing.stderr.includes("RustWebViewClient.kt") && /wry 0\.57\.1/.test(missing.stderr),
    missing.stderr
  );
  rmSync(tree4.root, { recursive: true, force: true });
}

{
  const tree5 = makeTree();
  const act5 = join(tree5.gen, "WryActivity.kt");
  writeFileSync(act5, read(act5).replace("    var id: Int = 0", "    var id: Int = 0\n    var id: Int = 0"));
  const dup = run(tree5);
  check("锚点重复：退出码 1 且报「命中 2 处」", dup.status === 1 && dup.stderr.includes("命中 2 处"), dup.stderr);
  rmSync(tree5.root, { recursive: true, force: true });
}

{
  const tree6 = makeTree();
  rmSync(join(tree6.app, "src"), { recursive: true, force: true });
  const noDir = run(tree6);
  check("没有生成目录：退出码 1 且提示先 android init", noDir.status === 1 && noDir.stderr.includes("tauri android init"), noDir.stderr);
  rmSync(tree6.root, { recursive: true, force: true });
}

/* ------------------------------------ 8. beforeBuild 那一档必须安静跳过 */
{
  const tree7 = makeTree();
  rmSync(join(tree7.gen, "RustWebViewClient.kt"));
  rmSync(join(tree7.gen, "WryActivity.kt"));
  const quiet = spawnSync(
    process.execPath,
    [patcher, "--dir", tree7.gen, "--gradle", tree7.gradle],
    { encoding: "utf8", env: { ...process.env, TAURI_ENV_PLATFORM: "" } }
  );
  check("不传 --require-files 时，.kt 不存在只跳过不算错（beforeBuild 阶段）", quiet.status === 0, quiet.stderr);
  check(
    "跳过时会说明原因（也说清是 rustBuild 阶段才生成）",
    quiet.stdout.includes("rustBuild") || quiet.stdout.includes("还没生成"),
    quiet.stdout
  );
  rmSync(tree7.root, { recursive: true, force: true });
}

{
  // 不带 --dir 且 gen 不存在：安静跳过（桌面构建就是这一档）。
  const absent = join(tmpdir(), `hguox-absent-${process.pid}`, "nope");
  const skipped = spawnSync(process.execPath, [patcher, "--dir", absent, "--gradle", join(absent, "build.gradle.kts")], {
    encoding: "utf8",
    env: { ...process.env, TAURI_ENV_PLATFORM: "linux" },
  });
  check("gen/android 不存在时安静跳过（桌面构建那一档）", skipped.status === 0 && skipped.stdout.includes("跳过"), skipped.stderr);
}

{
  // 反过来：就算平台变量是桌面值，也不会因此漏打补丁（避免 android 构建没带变量时静默漏注入）。
  const tree9 = makeTree();
  const onDesktop = spawnSync(
    process.execPath,
    [patcher, "--dir", tree9.gen, "--gradle", tree9.gradle, "--require-files"],
    { encoding: "utf8", env: { ...process.env, TAURI_ENV_PLATFORM: "linux" } }
  );
  check(
    "TAURI_ENV_PLATFORM=linux 也不会漏打补丁",
    onDesktop.status === 0 && read(join(tree9.gen, "RustWebViewClient.kt")).includes("onRenderProcessGone"),
    onDesktop.stderr
  );
  rmSync(tree9.root, { recursive: true, force: true });
}

/* ----------------------------------------------------------- 9. dry-run */
{
  const tree8 = makeTree();
  const hashRust = sha(join(tree8.gen, "RustWebViewClient.kt"));
  const dry = run(tree8, ["--dry-run"]);
  check("--dry-run 退出码 0 且不改文件", dry.status === 0 && sha(join(tree8.gen, "RustWebViewClient.kt")) === hashRust, dry.stderr);
  check("--dry-run 也报出了改动条数", dry.stdout.includes("6 条已改"), dry.stdout);
  rmSync(tree8.root, { recursive: true, force: true });
}

rmSync(tree.root, { recursive: true, force: true });

/* --------------------------------------------------------------- 汇总 */
const failed = results.filter((entry) => !entry.ok);
console.log(`\n${results.length - failed.length}/${results.length} 项通过`);
if (failed.length) {
  console.log("失败项：");
  for (const entry of failed) console.log(`  - ${entry.name}`);
  process.exitCode = 1;
}
