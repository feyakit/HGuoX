#!/usr/bin/env node
/**
 * 改写 wry 0.57.1 生成的两份 Kotlin，补掉两个原生缺陷（上游 #597 / #647）。
 *
 * 为什么需要：
 *   wry 0.57.1 在 cargo 构建期把 src/android/kotlin/*.kt 写进 tauri 生成的安卓工程
 *   （tauri-cli 把 WRY_ANDROID_KOTLIN_FILES_OUT_DIR 指到 app/src/main/java/<identifier>/generated）。
 *   生成目录在 .gitignore 里、每次 `tauri android init` 都会重建，所以补丁只能落在构建期。
 *
 *   ① A8 上游 #597：RustWebViewClient 的 shouldInterceptRequest 会被 Chromium 的后台 IO 线程池
 *      并发调用，而它写的 interceptedState 是 mutableMapOf()（LinkedHashMap）、另外两个字段是普通字段。
 *      并发 put 没有锁 → 竞态击穿进程。改为 ConcurrentHashMap + @Volatile，并只为主帧记状态
 *      （子资源每次都记会让 map 无限增长，也放大了并发窗口）。
 *   ② A7 上游 #647：RustWebViewClient 没有覆写 onRenderProcessGone，渲染进程一崩（或系统 OOM 回收）
 *      Chromium 直接 abort 宿主进程 → 应用秒退。补上覆写：销毁死掉的 WebView、让 WryActivity 重建，
 *      并用 isChangingConfigurations() 让 tao/wry 保住 Rust 侧窗口状态；带节流，避免重建死循环。
 *
 * 怎么跑：
 *   - 构建期：`src-tauri/gen/android/app/build.gradle.kts` 里由本脚本注入的 `patchWryWebViewClient`
 *     任务调用（位于 rustBuild* 之后、compile*Kotlin 之前），那一档带 --require-files。
 *   - 手动/自测：node scripts/patch-android-wry.mjs --dir <生成的 java 目录> --require-files --print
 *   - tauri.conf.json 的 beforeBuildCommand 也会跑一次（那一档只注入 Gradle 任务，.kt 还没生成）。
 *
 * 幂等：所有替换都是「已打过的标记在 → 跳过」，文件内容不变就不写盘，hash 稳定。
 * 失败：锚点找不到 / 命中多处，一律退出码 1，并打印期望锚点（含 wry 模板行号）与现在那几行的实际内容。
 */
import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const PREFIX = "[wry-patch]";
const WRY_EXPECTED = "0.57.1";
const JAVA_DIR_DEFAULT = join(repoRoot, "src-tauri", "gen", "android", "app", "src", "main", "java");
const GRADLE_DEFAULT = join(repoRoot, "src-tauri", "gen", "android", "app", "build.gradle.kts");
const FRAGMENT_DIR = join(repoRoot, "scripts", "android", "wry-patches");
const GRADLE_BLOCK_FILE = join(repoRoot, "scripts", "android", "wry-patch-task.gradle.kts");
const GRADLE_START = "// >>> hguox-wry-native-patches";
const GRADLE_END = "// <<< hguox-wry-native-patches";

/* ------------------------------------------------------------------ 规则表 */

// 行号一律指 crates.io 上的 wry 0.57.1 原始模板 src/android/kotlin/<file>；
// 生成文件比模板多两行自动生成注释头（"/* THIS FILE IS AUTO-GENERATED. DO NOT MODIFY!! *\/" + 空行），
// 所以生成文件里的行号 = 模板行号 + 2。scripts/test-android-wry-patch.mjs 会把这两个偏移断言住。
const RULES = [
  {
    id: "a8-intercepted-state-concurrent-map",
    file: "RustWebViewClient.kt",
    locator: /interceptedState\s*=\s*(?:mutableMapOf|java\.util\.concurrent\.ConcurrentHashMap)/,
    source: "wry-0.57.1/src/android/kotlin/RustWebViewClient.kt:17",
    anchor: `    private val interceptedState = mutableMapOf<String, Boolean>()`,
    replace: [
      `    // hguox-wry-patch A8 / 上游 #597：Chromium 后台 IO 线程池会并发执行 shouldInterceptRequest，`,
      `    // 原来这里是 mutableMapOf()（非线程安全的 LinkedHashMap），并发 put 直接击穿进程。`,
      `    private val interceptedState = java.util.concurrent.ConcurrentHashMap<String, Boolean>()`,
    ].join("\n"),
    isApplied: (text) => text.includes("java.util.concurrent.ConcurrentHashMap<String, Boolean>()"),
  },
  {
    id: "a8-volatile-last-intercepted-url",
    file: "RustWebViewClient.kt",
    locator: /var lastInterceptedUrl\b/,
    source: "wry-0.57.1/src/android/kotlin/RustWebViewClient.kt:19",
    anchor: `    private var lastInterceptedUrl: Uri? = null`,
    replace: [
      `    // hguox-wry-patch A8 / 上游 #597：IO 线程写、主线程读，必须有可见性保证。`,
      `    @Volatile private var lastInterceptedUrl: Uri? = null`,
    ].join("\n"),
    isApplied: (text) => text.includes("@Volatile private var lastInterceptedUrl"),
  },
  {
    id: "a8-volatile-pending-redirect",
    file: "RustWebViewClient.kt",
    locator: /var pendingUrlRedirect\b/,
    source: "wry-0.57.1/src/android/kotlin/RustWebViewClient.kt:20",
    anchor: `    private var pendingUrlRedirect: String? = null`,
    replace: [
      `    // hguox-wry-patch A8 / 上游 #597：同上，IO 线程写、shouldInterceptRequest 读。`,
      `    @Volatile private var pendingUrlRedirect: String? = null`,
    ].join("\n"),
    isApplied: (text) => text.includes("@Volatile private var pendingUrlRedirect"),
  },
  {
    id: "a8-intercepted-state-main-frame-only",
    file: "RustWebViewClient.kt",
    locator: /interceptedState\[/,
    source: "wry-0.57.1/src/android/kotlin/RustWebViewClient.kt:55",
    anchor: `            interceptedState[request.url.toString()] = response != null`,
    replace: [
      `            // hguox-wry-patch A8 / 上游 #597：只为主帧记状态——onPageStarted 读的也是主帧 URL；`,
      `            // 子资源每次都 put 会让这个 map 无限增长，同时放大并发写的窗口。`,
      `            if (request.isForMainFrame) {`,
      `                interceptedState[request.url.toString()] = response != null`,
      `            }`,
    ].join("\n"),
    isApplied: (text) => text.includes("if (request.isForMainFrame) {"),
  },
  {
    id: "a7-host-context-weak-ref",
    file: "RustWebViewClient.kt",
    locator: /var currentUrl: String/,
    source: "wry-0.57.1/src/android/kotlin/RustWebViewClient.kt:18",
    anchor: `    var currentUrl: String = "about:blank"`,
    replace: [
      `    var currentUrl: String = "about:blank"`,
      `    // hguox-wry-patch A7 / 上游 #647：context 是构造参数（没有 val），方法体里取不到，存一个弱引用兜底。`,
      `    private val hguoxHostContextRef = java.lang.ref.WeakReference(context)`,
    ].join("\n"),
    isApplied: (text) => text.includes("hguoxHostContextRef = java.lang.ref.WeakReference(context)"),
  },
  {
    id: "a7-render-process-gone",
    file: "RustWebViewClient.kt",
    locator: /fun onReceivedError\(/,
    source: "wry-0.57.1/src/android/kotlin/RustWebViewClient.kt:96-100（onReceivedError 尾部）",
    anchor: [
      `        } else {`,
      `            super.onReceivedError(view, request, error)`,
      `        }`,
      `    }`,
    ].join("\n"),
    fragment: "RustWebViewClient.render-process-gone.kt",
    isApplied: (text) => text.includes("override fun onRenderProcessGone("),
  },
  {
    id: "a7-activity-recreate-flag",
    file: "WryActivity.kt",
    locator: /var \w*[Ii]d\s*:\s*Int\s*=\s*0/,
    source: "wry-0.57.1/src/android/kotlin/WryActivity.kt:41",
    anchor: `    var id: Int = 0`,
    fragment: "WryActivity.recreate-flag.kt",
    isApplied: (text) => text.includes("var hguoxRecreatingForRenderLoss: Boolean = false"),
  },
  {
    id: "a7-onpause-guard",
    file: "WryActivity.kt",
    locator: /mWebView\.onPause\(\)/,
    source: "wry-0.57.1/src/android/kotlin/WryActivity.kt:152-154",
    anchor: [
      `        if (::mWebView.isInitialized) {`,
      `            mWebView.onPause()`,
      `        }`,
    ].join("\n"),
    replace: [
      `        // hguox-wry-patch A7 / 上游 #647：重建途中 mWebView 已经 destroy，再 onPause 会打到死对象。`,
      `        if (::mWebView.isInitialized && !hguoxRecreatingForRenderLoss) {`,
      `            try {`,
      `                mWebView.onPause()`,
      `            } catch (_: Throwable) {`,
      `            }`,
      `        }`,
    ].join("\n"),
    isApplied: (text) => text.includes("::mWebView.isInitialized && !hguoxRecreatingForRenderLoss"),
  },
];

/* ------------------------------------------------------------------ 工具 */

class PatchError extends Error {}

const log = (...parts) => console.log(PREFIX, ...parts);
const warn = (...parts) => console.warn(PREFIX, ...parts);

function normalize(text) {
  return text.replace(/\r\n/g, "\n");
}

function lineOfIndex(text, index) {
  return text.slice(0, index).split("\n").length;
}

function countOccurrences(text, needle) {
  let count = 0;
  let from = 0;
  for (;;) {
    const at = text.indexOf(needle, from);
    if (at === -1) return count;
    count += 1;
    from = at + needle.length;
  }
}

/**
 * 片段文件以一段块注释开头（说明这段是干什么的、不参与编译）；注入前把它剥掉，
 * 只留纯 Kotlin 代码。剥不干净会把注释也写进生成目录，所以测试里专门断言了这一点。
 */
function readFragment(name) {
  const path = join(FRAGMENT_DIR, name);
  if (!existsSync(path)) {
    throw new PatchError(`片段文件不存在：${relative(repoRoot, path)}（补丁脚本被裁剪了？）`);
  }
  const raw = normalize(readFileSync(path, "utf8"));
  if (!raw.trimStart().startsWith("/*")) {
    throw new PatchError(`片段文件必须以 /* 说明块 开头（约定见 readFragment）：${relative(repoRoot, path)}`);
  }
  return raw
    .replace(/^\s*\/\*[\s\S]*?\*\/\s*\n/, "")
    .replace(/^[ \t]*\n/, "")
    .trimEnd();
}

/** 锚点找不到时，尽量说清「现在第几行长什么样」。 */
function explainMissingAnchor(text, rule) {
  const lines = text.split("\n");
  const out = [
    `规则 ${rule.id} 在 ${rule.file} 里找不到锚点。`,
    `  期望（${rule.source}，按 wry ${WRY_EXPECTED} 模板）：`,
    ...rule.anchor.split("\n").map((line) => `    | ${line}`),
  ];
  if (rule.locator) {
    const hits = [];
    lines.forEach((line, index) => {
      if (rule.locator.test(line)) hits.push({ line: index + 1, text: line });
    });
    if (hits.length) {
      out.push(`  但有 ${hits.length} 行命中同一处代码（${rule.locator}）：`);
      for (const hit of hits.slice(0, 4)) {
        out.push(`    第 ${hit.line} 行 | ${hit.text}`);
        const at = hit.line - 1;
        for (let index = Math.max(0, at - 1); index <= Math.min(lines.length - 1, at + 2); index += 1) {
          if (index === at) continue;
          out.push(`           ${String(index + 1).padStart(5)} | ${lines[index]}`);
        }
      }
      out.push("  也就是同一段代码的写法变了（缩进 / 尾部注释 / 多了一行）：按上面实际内容改本脚本 RULES 的 anchor。");
      return out.join("\n");
    }
  }
  out.push(`  连这一处代码都定位不到（当前文件 ${lines.length} 行）。`);
  out.push(
    `  通常是 wry 版本变了（本脚本只认 ${WRY_EXPECTED} 的模板）：查 src-tauri/Cargo.lock 里的 wry，` +
      "或确认生成路径（tauri-cli 把 wry 的 Kotlin 写进 app/src/main/java/<identifier>/generated）。"
  );
  return out.join("\n");
}

function findGeneratedFile(javaDir, fileName) {
  const hits = [];
  const skip = new Set(["node_modules", "build", ".gradle", ".cxx"]);
  const walk = (dir) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        if (!skip.has(entry.name)) walk(full);
      } else if (entry.name === fileName) {
        hits.push(full);
      }
    }
  };
  walk(javaDir);
  return hits;
}

/* ------------------------------------------------------------------ 打补丁 */

function patchFile(path, rules, { dryRun }) {
  const original = normalize(readFileSync(path, "utf8"));
  let text = original;
  const applied = [];
  const skipped = [];
  for (const rule of rules) {
    if (rule.isApplied(text)) {
      skipped.push(rule.id);
      continue;
    }
    const replacement = rule.fragment ? textify(rule, readFragment(rule.fragment)) : rule.replace;
    const count = countOccurrences(text, rule.anchor);
    if (count === 0) throw new PatchError(explainMissingAnchor(text, rule));
    if (count > 1) {
      throw new PatchError(
        `规则 ${rule.id} 的锚点在 ${relative(repoRoot, path)} 里命中 ${count} 处（要求唯一）：\n` +
          rule.anchor.split("\n").map((line) => `    | ${line}`).join("\n")
      );
    }
    const at = text.indexOf(rule.anchor);
    text = text.slice(0, at) + replacement + text.slice(at + rule.anchor.length);
    applied.push({ id: rule.id, line: lineOfIndex(original, original.indexOf(rule.anchor)), inserted: replacement });
  }
  const changed = text !== original;
  if (changed && !dryRun) writeFileSync(path, text);
  return { path, original, text, applied, skipped, changed };
}

/** 锚点 + 片段（片段整体插在锚点之后）。 */
function textify(rule, fragment) {
  return `${rule.anchor}\n\n${fragment}`;
}

function wryVersion() {
  try {
    const lock = normalize(readFileSync(join(repoRoot, "src-tauri", "Cargo.lock"), "utf8"));
    const hit = /\[\[package\]\]\nname = "wry"\nversion = "([^"]+)"/.exec(lock);
    return hit ? hit[1] : "未知";
  } catch {
    return "未知";
  }
}

/* ------------------------------------------------------------------ Gradle 任务注入 */

function injectGradleTask(gradlePath, { dryRun }) {
  if (!existsSync(GRADLE_BLOCK_FILE)) {
    throw new PatchError(`Gradle 任务模板不存在：${relative(repoRoot, GRADLE_BLOCK_FILE)}`);
  }
  const blockText = normalize(readFileSync(GRADLE_BLOCK_FILE, "utf8")).trim();
  if (!blockText.startsWith(GRADLE_START) || !blockText.includes(GRADLE_END)) {
    throw new PatchError(`Gradle 任务模板缺少首尾标记（${GRADLE_START} / ${GRADLE_END}）：${relative(repoRoot, GRADLE_BLOCK_FILE)}`);
  }
  const original = normalize(readFileSync(gradlePath, "utf8"));
  const start = original.indexOf(GRADLE_START);
  let next;
  let state;
  if (start === -1) {
    next = `${original.trimEnd()}\n\n${blockText}\n`;
    state = "added";
  } else {
    const end = original.indexOf(GRADLE_END, start);
    if (end === -1) {
      throw new PatchError(
        `${relative(repoRoot, gradlePath)} 里有 "${GRADLE_START}" 却没有 "${GRADLE_END}"，残块无法安全替换。\n` +
          "  手工删掉从该行到文件末尾的残块，再重跑本脚本。"
      );
    }
    const rest = original.slice(end + GRADLE_END.length).replace(/^[ \t]*\n+/, "");
    next = `${original.slice(0, start)}${blockText}${rest.length ? `\n\n${rest}` : ""}\n`;
    state = next === original ? "unchanged" : "updated";
  }
  if (next !== original && !dryRun) writeFileSync(gradlePath, next);
  return { state, path: gradlePath };
}

/* ------------------------------------------------------------------ CLI */

function parseArgs(argv) {
  const options = {
    dir: null,
    gradle: null,
    requireFiles: false,
    dryRun: false,
    print: false,
    skipGradle: false,
  };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--dir") options.dir = argv[++index];
    else if (arg === "--gradle") options.gradle = argv[++index];
    else if (arg === "--require-files") options.requireFiles = true;
    else if (arg === "--dry-run" || arg === "--check") options.dryRun = true;
    else if (arg === "--print") options.print = true;
    else if (arg === "--skip-gradle") options.skipGradle = true;
    else if (arg === "--help" || arg === "-h") options.help = true;
    else throw new PatchError(`不认识的参数：${arg}（--help 看用法）`);
  }
  return options;
}

const HELP = `${PREFIX} 用法：
  node scripts/patch-android-wry.mjs [选项]
    --dir <path>        生成的 java 目录（默认 src-tauri/gen/android/app/src/main/java）
    --gradle <path>     要注入 Gradle 任务的 build.gradle.kts（默认 .../app/build.gradle.kts）
    --require-files     目录里必须找到 RustWebViewClient.kt / WryActivity.kt，找不到就算失败
                        （Gradle 任务用这一档：此刻文件一定已经由 rustBuild 生成）
    --skip-gradle       只改 .kt，不动 build.gradle.kts
    --print             把每条规则的替换结果打出来（人工核对用）
    --dry-run           只检查不写盘（锚点问题照样报错）`;

function main() {
  const options = parseArgs(process.argv.slice(2));
  if (options.help) {
    console.log(HELP);
    return 0;
  }

  // 不按 TAURI_ENV_PLATFORM 提前退出：桌面构建时 gen/android 要么不存在（下面的存在性检查会跳过），
  // 要么是一份旧工程（注入这一段无害，下次 `tauri android init` 会重建）。反过来，如果在这里按平台
  // 提前 return，一旦 android 构建没带这个变量，就会静默漏注入、出一个没打补丁的包。
  const platform = process.env.TAURI_ENV_PLATFORM;
  if (platform) log(`TAURI_ENV_PLATFORM=${platform}`);

  const version = wryVersion();
  log(`wry ${version}（脚本按 ${WRY_EXPECTED} 的模板写，Cargo.lock 若变了要复核 RULES）`);

  const javaDir = resolve(options.dir ?? JAVA_DIR_DEFAULT);
  const gradlePath = resolve(options.gradle ?? GRADLE_DEFAULT);

  /* ① Gradle 任务注入：gen/android 存在就注入，保证下一次 gradle 构建能自愈。 */
  let gradleState = "skipped";
  if (!options.skipGradle) {
    if (existsSync(gradlePath)) {
      const result = injectGradleTask(gradlePath, options);
      gradleState = result.state;
      log(`build.gradle.kts：patchWryWebViewClient 任务 ${result.state}`);
    } else if (options.requireFiles) {
      throw new PatchError(
        `找不到 ${relative(repoRoot, gradlePath)}：安卓工程还没生成？先跑 \`pnpm tauri android init --ci\`。`
      );
    } else {
      log(`跳过 Gradle 注入：${relative(repoRoot, gradlePath)} 不存在（gen/android 还没生成）`);
    }
  }

  /* ② 改 .kt：文件不在时，默认（beforeBuild 那一档）静默跳过，--require-files 一档算失败。 */
  if (!existsSync(javaDir)) {
    if (options.requireFiles) {
      throw new PatchError(
        `找不到生成的 java 目录：${relative(repoRoot, javaDir)}\n` +
          "  先跑 `pnpm tauri android init --ci`；Gradle 任务里出现这条说明 gen/android 不在 src-tauri/gen/android。"
      );
    }
    log(`跳过 .kt：${relative(repoRoot, javaDir)} 还不存在（beforeBuild 阶段还没 cargo 构建，正常）。`);
    return 0;
  }

  let touched = 0;
  let already = 0;
  for (const file of ["RustWebViewClient.kt", "WryActivity.kt"]) {
    const files = findGeneratedFile(javaDir, file);
    if (!files.length) {
      if (!options.requireFiles) {
        log(`跳过 ${file}：${relative(repoRoot, javaDir)} 下还没生成（wry 的 build.rs 会在 rustBuild 时写出来）。`);
        continue;
      }
      throw new PatchError(
        `规则要改的 ${file} 在 ${relative(repoRoot, javaDir)} 下找不到。\n` +
          `  该文件由 wry 的 build.rs 在 rustBuild* 阶段写出；现在没有它，说明 cargo 没跑、` +
          `或者 wry 版本/生成路径变了（Cargo.lock: wry ${version}）。绝不允许静默跳过——那样会出一个没打补丁的包。`
      );
    }
    if (files.length > 1) {
      throw new PatchError(
        `${file} 在生成目录里出现 ${files.length} 次，无法确定改哪一份：\n` +
          files.map((path) => `    ${relative(repoRoot, path)}`).join("\n")
      );
    }
    const target = files[0];
    const rules = RULES.filter((rule) => rule.file === file);
    const result = patchFile(target, rules, options);
    if (result.changed) touched += 1;
    else already += 1;
    log(
      `${relative(repoRoot, target)}：${result.applied.length} 条已改，${result.skipped.length} 条原本就是打好补丁的` +
        (result.changed ? "" : "（内容不变，未写盘）")
    );
    if (options.print) {
      for (const hit of result.applied) {
        console.log(`\n----- ${file} · ${hit.id}（锚点原第 ${hit.line} 行）-----`);
        console.log(hit.inserted);
        console.log("-----");
      }
    }
  }

  log(`完成：改 ${touched} 个文件、${already} 个已是补丁态、Gradle 任务 ${gradleState}`);
  return 0;
}

try {
  process.exitCode = main();
} catch (error) {
  if (error instanceof PatchError) {
    console.error(`${PREFIX} 失败：\n${error.message}`);
    process.exitCode = 1;
  } else {
    throw error;
  }
}
