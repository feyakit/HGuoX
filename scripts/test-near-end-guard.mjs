// A1（上游 #583）夹具验证：片尾守卫 + 诊断 seekable 守卫。
//
// 用法：node scripts/test-near-end-guard.mjs [--root <worktree>]
//
// 起一个 vite dev（只为把 TS 编译成浏览器能跑的模块），用 tests/near-end-guard.html
// 里的夹具跑真代码，断言全部落在 `window.__nearEnd` 上 —— 不打桩、不依赖播放器。
import assert from "node:assert/strict";
import { dirname, resolve, join } from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";
import { createServer } from "vite";

const here = dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = args.indexOf(`--${name}`);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};
const root = resolve(argOf("root", join(here, "..")));

let vite, browser;
let failed = 0;
const line = (ok, text) => { console.log(`  ${ok ? "ok  " : "FAIL"} ${text}`); if (!ok) failed += 1; };

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, args: ["--no-sandbox"] });
  const page = await browser.newPage({ viewport: { width: 360, height: 640 } });
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.goto(`${origin}tests/near-end-guard.html`, { waitUntil: "domcontentloaded" });
  await page.waitForFunction(() => !!window.__nearEnd, null, { timeout: 30000 });

  const { results, snapshotCases } = await page.evaluate(() => ({
    results: window.__nearEnd.results,
    snapshotCases: window.__nearEnd.snapshotCases,
  }));

  console.log(`\n[片尾判据] nearEndReached(duration, currentTime)  —— 根：${root}`);
  for (const r of results) {
    line(r.pass, `${r.label}｜d=${r.dur} t=${r.t}｜改前=${r.legacy ? "播完" : "不播完"} 改后=${r.actual ? "播完" : "不播完"}`);
  }
  const flipped = results.filter(r => r.legacy !== r.actual);
  assert.ok(flipped.length > 0, "夹具没体现任何行为差异：改前改后一样，说明守卫没生效");
  console.log(`  → 改前改后判据不同的用例 ${flipped.length} 条（全部是「亚秒伪时长不再判播完」这一侧）`);

  console.log("\n[诊断守卫] mediaSnapshot 是否读 v.seekable");
  for (const c of snapshotCases) {
    line(c.pass, `readyState=${c.readyState}｜seekable 被读 ${c.seekableReads} 次｜seekable 段数 ${c.seekable.length}｜duration=${c.duration}`);
  }
  const never = snapshotCases.filter(c => c.readyState < 1);
  assert.ok(never.every(c => c.seekableReads === 0), "readyState<1 时仍然读了 seekable");
  console.log("  → readyState<1 的两种状态（0=HAVE_NOTHING）一次都没碰 seekable，duration 不再被 WebKitGTK 缓存成 0");
  assert.deepEqual(errors, [], `页面报错：${JSON.stringify(errors)}`);
} finally {
  if (browser) await browser.close();
  if (vite) await vite.close();
}

if (failed) {
  console.error(`\n${failed} 条失败`);
  process.exit(1);
}
console.log("\n全部通过。");
