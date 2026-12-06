// 3.1.3 组 D 的验收：进度条改合成层（并用 CDP 的 LayoutCount 量化）。
// 用法：node scripts/test-progress-transform.mjs [--browser-executable PATH]
//
// 说明：LayoutCount 是 Chromium 自己的布局次数计数器（Performance.getMetrics）。
// 它量的是「一批 tick 触发了几次布局」，与设备无关；真机 WebView 是同一内核家族，
// 但本脚本没有在真机上跑 —— 报告里按「headless Chromium 实测」标注。
import assert from "node:assert/strict";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const { values: args } = parseArgs({ options: { "browser-executable": { type: "string" } } });
const executablePath = args["browser-executable"] || process.env.BROWSER_EXECUTABLE || process.env.CHROMIUM_PATH || undefined;
const TICKS = 60;

let vite, browser, page, cdp;
const passed = [];
const failures = [];
const check = (ok, message) => { if (ok) passed.push(message); else failures.push(message); };

const metrics = async () => {
  const { metrics: list } = await cdp.send("Performance.getMetrics");
  const find = (name) => list.find((entry) => entry.name === name)?.value ?? 0;
  return { layout: find("LayoutCount"), style: find("RecalcStyleCount"), task: find("TaskDuration") };
};

const runPhase = (kind) => page.evaluate(async ({ kind, ticks }) => {
  const probe = window.__progressProbe;
  for (let i = 0; i < ticks; i += 1) {
    const pct = (i / ticks) * 100;
    if (kind === "legacy") probe.legacyTick(pct); else probe.newTick(pct);
    await new Promise((done) => requestAnimationFrame(done));
  }
}, { kind, ticks: TICKS });

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, executablePath });
  page = await browser.newPage({ viewport: { width: 420, height: 400 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto(`${origin}tests/progress-transform.html`);
  await page.waitForFunction(() => !!window.__progressProbe);
  cdp = await page.context().newCDPSession(page);
  await cdp.send("Performance.enable");

  // 预热：让 React 挂载、样式与合成层稳定，不计入测量
  await runPhase("legacy");
  await runPhase("new");

  const beforeLegacy = await metrics();
  await runPhase("legacy");
  const afterLegacy = await metrics();
  const beforeNew = await metrics();
  await runPhase("new");
  const afterNew = await metrics();

  const legacyLayout = afterLegacy.layout - beforeLegacy.layout;
  const newLayout = afterNew.layout - beforeNew.layout;
  const legacyStyle = afterLegacy.style - beforeLegacy.style;
  const newStyle = afterNew.style - beforeNew.style;
  const geometry = await page.evaluate(() => window.__progressProbe.geometry());

  console.log(`[progress] ${TICKS} ticks: legacy layout=${legacyLayout} style=${legacyStyle} | new layout=${newLayout} style=${newStyle}`);
  console.log(`[progress] geometry=${JSON.stringify(geometry)}`);

  check(legacyLayout > 0, `旧写法 ${TICKS} 次 tick 必须真的触发布局（实测 ${legacyLayout} 次，否则对照无效）`);
  check(newLayout * 4 < legacyLayout, `新写法布局次数必须明显少于旧写法（旧 ${legacyLayout} / 新 ${newLayout}）`);
  check(geometry.barWidth === "320px", `条状宽度必须是 100%（轨道 320px，实测 ${geometry.barWidth}）`);
  check(/^matrix\(/.test(geometry.barTransform), `条状进度必须走 transform:scaleX（实测 ${geometry.barTransform}）`);
  check(geometry.dotLeft === "0px", `位置点不再改 left（实测 ${geometry.dotLeft}）`);
  check(/^matrix\(/.test(geometry.dotWrapperTransform), `位置点必须走 translate3d 包裹层（实测 ${geometry.dotWrapperTransform}）`);
  check(errors.length === 0, `页面脚本错误必须为 0（实测 ${errors.join(" | ") || 0}）`);
} finally {
  await browser?.close().catch(() => {});
  await vite?.close().catch(() => {});
}

if (failures.length) {
  console.error(failures.map((line) => `✗ ${line}`).join("\n"));
  process.exit(1);
}
console.log(passed.map((line) => `✓ ${line}`).join("\n"));
console.log("[progress] 全部通过");
