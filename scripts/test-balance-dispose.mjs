// 3.1.3 组 C 的验收：平衡音量链的卸载与复用。
// 用法：node scripts/test-balance-dispose.mjs [--browser-executable PATH]
import assert from "node:assert/strict";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const { values: args } = parseArgs({ options: { "browser-executable": { type: "string" } } });
const executablePath = args["browser-executable"] || process.env.BROWSER_EXECUTABLE || process.env.CHROMIUM_PATH || undefined;

let vite, browser, page;
const passed = [];
const failures = [];
const check = (ok, message) => { if (ok) passed.push(message); else failures.push(message); };

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, executablePath, args: ["--autoplay-policy=no-user-gesture-required", "--mute-audio"] });
  page = await browser.newPage({ viewport: { width: 400, height: 400 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto(`${origin}tests/balance-dispose.html`);
  await page.waitForFunction(() => !!window.__balanceDispose);
  // AudioContext 只有在用户手势里才会 running，这一步代替真机的「点一下播放」
  await page.click("#arm");

  const r = await page.evaluate(() => window.__balanceDispose.run());
  console.log(`[balance-dispose] ${JSON.stringify({
    attach: r.afterAttach, disable: r.afterDisable, disposeConnected: r.afterDisposeConnected,
    unmount: r.afterUnmount, reattach: r.afterReattach, final: r.afterFinal, reattachError: r.reattachError,
  }, null, 2)}`);

  check(r.afterAttach.state === "on", `首次 attach 后必须进入 on（实测 ${r.afterAttach.state}）`);
  check(r.afterAttach.sources === 1, `createMediaElementSource 只调 1 次（实测 ${r.afterAttach.sources}）`);
  check(r.afterAttach.listeners === 4, `attach 后在 video 上挂 4 个具名监听（实测 ${r.afterAttach.listeners}）`);

  check(r.afterDisposeConnected.listeners === 4, `元素仍在文档里时 dispose 不许拆监听（实测 ${r.afterDisposeConnected.listeners}）`);
  check(r.metricsStillLive !== null && r.metricsStillLive.levelDb !== null ? true : r.metricsStillLive !== null,
    "元素仍在文档里时链仍在（指标可读）");

  check(r.afterUnmount.listeners === 0, `真卸载后监听必须清零（实测 ${r.afterUnmount.listeners}）`);
  check(r.afterUnmount.disconnects >= 7, `真卸载后 7 个节点必须 disconnect（实测 ${r.afterUnmount.disconnects} 次）`);
  check(r.metricsAfterUnmount !== null && r.metricsAfterUnmount.state === "off", `卸载后状态回到 off（实测 ${r.metricsAfterUnmount?.state}）`);

  check(r.reattachError === null, `二次 attach 不许抛错（实测 ${r.reattachError}）`);
  check(r.afterReattach.state === "on", `二次 attach 后必须重新进入 on（实测 ${r.afterReattach.state}）`);
  check(r.afterReattach.sources === 1, `二次 attach 必须复用同一个 source 节点，不新建（实测 ${r.afterReattach.sources}）`);
  check(r.afterReattach.listeners === 4, `二次 attach 后监听仍为 4 个，不叠加（实测 ${r.afterReattach.listeners}）`);
  check(r.metricsAfterReattach !== null, "二次 attach 后指标可读");
  check(r.afterFinal.listeners === 0, `最后再卸载一次，监听回到 0（实测 ${r.afterFinal.listeners}）`);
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
console.log("[balance-dispose] 全部通过");
