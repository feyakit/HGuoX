// 3.1.3 组 B 的验收：AmbientGlow 停采样。
// 用法：node scripts/test-glow-sampling.mjs [--browser-executable PATH]
import assert from "node:assert/strict";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const { values: args } = parseArgs({ options: { "browser-executable": { type: "string" } } });
const executablePath = args["browser-executable"] || process.env.BROWSER_EXECUTABLE || process.env.CHROMIUM_PATH || undefined;
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

let vite, browser, page;
const passed = [];
const failures = [];
const check = (ok, message) => { if (ok) passed.push(message); else failures.push(message); };

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, executablePath, args: ["--autoplay-policy=no-user-gesture-required"] });
  page = await browser.newPage({ viewport: { width: 400, height: 720 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  /* 夹具地址不许真的出网 */
  await page.route("**/*", (route) => {
    const url = new URL(route.request().url());
    if (url.origin === new URL(origin).origin) return route.continue();
    return route.abort();
  });
  await page.goto(`${origin}tests/glow-sampling.html`);
  await page.waitForFunction(() => !!window.glowProbe);

  const draws = () => page.evaluate(() => window.glowProbe.draws());
  const fire = (name) => page.evaluate((event) => window.glowProbe.fire(event), name);

  // 布局与挂载后的初始状态：视频还没播，interval 不该起
  await page.evaluate(() => window.glowProbe.setPaused(true));
  await fire("loadeddata");
  const idleBefore = await draws();
  await sleep(400);
  const idleDelta = (await draws()) - idleBefore;
  check(idleDelta === 0, `暂停态下 400ms 采样次数必须为 0（实测 ${idleDelta}）`);

  // 开播：play + playing 之后 interval 起来
  await page.evaluate(() => window.glowProbe.setPaused(false));
  await fire("play");
  await fire("playing");
  const playingBefore = await draws();
  await sleep(600);
  const playingDelta = (await draws()) - playingBefore;
  check(playingDelta >= 2, `播放中 600ms 必须持续采样（实测 ${playingDelta} 次）`);
  check(await page.evaluate(() => window.glowProbe.framesAttr()) === "1",
    `dataset.frames 只在首帧写一次且值为 "1"（实测 ${await page.evaluate(() => window.glowProbe.framesAttr())}）`);

  // 暂停：停表
  await page.evaluate(() => window.glowProbe.setPaused(true));
  await fire("pause");
  const pausedBefore = await draws();
  await sleep(600);
  const pausedDelta = (await draws()) - pausedBefore;
  check(pausedDelta === 0, `暂停后 600ms 采样次数必须为 0（实测 ${pausedDelta}）`);
  check(await page.evaluate(() => window.glowProbe.framesAttr()) === "1", "暂停期间 dataset.frames 不再变化");

  // 继续播放：重新起表
  await page.evaluate(() => window.glowProbe.setPaused(false));
  await fire("play");
  const resumeBefore = await draws();
  await sleep(600);
  const resumeDelta = (await draws()) - resumeBefore;
  check(resumeDelta >= 2, `恢复播放后必须重新采样（实测 ${resumeDelta} 次）`);

  // 页面不可见：停表
  await page.evaluate(() => window.glowProbe.hide(true));
  const hiddenBefore = await draws();
  await sleep(600);
  const hiddenDelta = (await draws()) - hiddenBefore;
  check(hiddenDelta === 0, `document.hidden 时 600ms 采样次数必须为 0（实测 ${hiddenDelta}）`);

  await page.evaluate(() => window.glowProbe.hide(false));
  const visibleBefore = await draws();
  await sleep(600);
  const visibleDelta = (await draws()) - visibleBefore;
  check(visibleDelta >= 2, `回到前台后必须重新采样（实测 ${visibleDelta} 次）`);

  // 播完：停表；但暂停态下拖进度仍然要立即刷新一帧
  await page.evaluate(() => { window.glowProbe.setPaused(true); window.glowProbe.fire("pause"); });
  await page.evaluate(() => { window.glowProbe.setEnded(true); window.glowProbe.fire("ended"); });
  const endedBefore = await draws();
  await sleep(500);
  const endedDelta = (await draws()) - endedBefore;
  check(endedDelta === 0, `播完后 500ms 采样次数必须为 0（实测 ${endedDelta}）`);

  await page.evaluate(() => { window.glowProbe.setEnded(false); window.glowProbe.fire("seeked"); });
  await sleep(80);
  const seekDelta = (await draws()) - endedBefore;
  check(seekDelta === 1, `暂停态下 seek 必须强制刷新一帧（实测 ${seekDelta}）`);

  // fit=cover 不渲染 glow；contain 仍然渲染
  const surfaces = await page.evaluate(() => ({
    cover: document.querySelectorAll('[data-surface="cover"] .hg-ambient-glow').length,
    contain: document.querySelectorAll('[data-surface="contain"] .hg-ambient-glow').length,
  }));
  check(surfaces.cover === 0, `fit=cover 时不渲染 glow（实测 ${surfaces.cover} 个节点）`);
  check(surfaces.contain === 1, `fit=contain 时照常渲染 glow（实测 ${surfaces.contain} 个节点）`);
  check(errors.length === 0, `页面脚本错误必须为 0（实测 ${errors.join(" | ") || 0}）`);

  console.log(`[glow] idle=${idleDelta} playing=${playingDelta} paused=${pausedDelta} resume=${resumeDelta} hidden=${hiddenDelta} visible=${visibleDelta} ended=${endedDelta} seek=${seekDelta}`);
  console.log(`[glow] cover=${surfaces.cover} contain=${surfaces.contain}`);
} finally {
  await browser?.close().catch(() => {});
  await vite?.close().catch(() => {});
}

if (failures.length) {
  console.error(failures.map((line) => `✗ ${line}`).join("\n"));
  process.exit(1);
}
console.log(passed.map((line) => `✓ ${line}`).join("\n"));
console.log("[glow] 全部通过");
