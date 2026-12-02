import assert from "node:assert/strict";
import { access, mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const output = join(root, "test-results", "line-down-toast", new Date().toISOString().replace(/[:.]/g, "-"));
await mkdir(output, { recursive: true });
const report = {
  environment: "Real AppProvider + store + autoLine + ToastHost in Chromium; Tauri IPC mocked; playback is a real <video> fed by canvas.captureStream() through the same usePlaybackSignal the player uses",
  passed: [],
  external: [],
};
const OFFLINE_TEXT = "网络不可用，请检查网络或代理";
const RETRYING_TEXT = "线路连不上，正在自动重试";
const DOWN_REGEX = /线路全部不可用|线路连不上|网络不可用/;

let vite, browser, page;
const errors = [];

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false } });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  let executablePath = process.env.BROWSER_EXECUTABLE;
  if (!executablePath) {
    for (const candidate of ["/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"]) {
      if (await access(candidate).then(() => true, () => false)) { executablePath = candidate; break; }
    }
  }
  browser = await chromium.launch({
    headless: true,
    executablePath,
    args: ["--autoplay-policy=no-user-gesture-required"],
  });

  const open = async (autoMode) => {
    const context = await browser.newContext({ viewport: { width: 390, height: 844 } });
    page = await context.newPage();
    page.on("pageerror", (error) => errors.push(error.message));
    await page.route("**/*", (route) => {
      const url = route.request().url();
      if (new URL(url).origin === new URL(origin).origin) return route.continue();
      report.external.push(url);
      return route.abort();
    });
    await page.goto(`${origin}tests/line-down-toast.html`);
    await page.waitForFunction(() => window.lineDownFixture?.ready === true);
    await page.evaluate((mode) => { window.lineDownFixture.autoMode = mode; }, autoMode);
    return { context, page };
  };

  const pick = (n = 1) => (async () => {
    for (let i = 0; i < n; i += 1) {
      await page.evaluate(() => window.lineDownFixture.pick());
      /* React 提交 + MutationObserver 的记账都在这之后 */
      await page.waitForTimeout(140);
    }
  })();
  const logs = () => page.evaluate(() => window.lineDownFixture.logs.slice());
  const downToasts = () => page.evaluate((src) => {
    const re = new RegExp(src);
    return window.lineDownFixture.toasts.filter((toast) => re.test(toast.text));
  }, DOWN_REGEX.source);
  const suppressedCount = async () => (await logs()).filter((line) => line.startsWith("[line] all-down suppressed (playing)")).length;
  const streakLogs = async () => (await logs()).filter((line) => /\[line\] all-down streak=/.test(line));

  {
    /* ① 播放中 + all-down ×3 → 0 次提示、3 条 suppressed 日志，且播放期间不累计连续次数 */
    const { context } = await open("offline");
    await page.evaluate(() => window.lineDownFixture.startPlayback());
    await page.waitForFunction(() => window.lineDownFixture.playing() && !window.lineDownFixture.videoPaused());
    await pick(3);
    assert.equal((await downToasts()).length, 0, "播放中不许弹「线路全部不可用」");
    assert.equal(await suppressedCount(), 3, "每一轮播放中的 all-down 都要留一条 suppressed 日志");
    assert.equal((await streakLogs()).length, 0, "播放中的 all-down 不计入连续次数");
    report.passed.push("Playing + all-down x3: 0 toasts, 3 x `[line] all-down suppressed (playing)`, no streak accumulated");
    await page.screenshot({ path: join(output, "1-playing-no-toast.png") });

    /* 播放中抑制过的那几轮，不能在停播后立刻兑现成一次提示 */
    await page.evaluate(() => window.lineDownFixture.stopPlayback());
    await page.waitForFunction(() => !window.lineDownFixture.playing());
    await page.evaluate(() => window.lineDownFixture.clearLog());
    await pick(1);
    assert.equal((await downToasts()).length, 0, "刚停播的那一轮只能算第 1 次");
    assert.deepEqual((await streakLogs()).map((line) => /streak=(\d+)/.exec(line)?.[1]), ["1"]);
    report.passed.push("After playback stops, the next all-down still counts as round 1 (suppressed rounds were not banked)");
    await context.close();
  }

  {
    /* ② 未播放：第 1 轮 0 次，第 2 轮 1 次；文案 = 完全无连通 */
    const { context } = await open("offline");
    await pick(1);
    assert.equal((await downToasts()).length, 0, "第 1 轮 all-down 不许弹");
    assert.equal((await streakLogs()).length, 1);
    assert.match((await streakLogs())[0], /streak=1/);
    await pick(1);
    const shown = await downToasts();
    assert.equal(shown.length, 1, "第 2 轮 all-down 要弹一次");
    assert.equal(shown[0].text.includes(OFFLINE_TEXT), true, `完全无连通要用「${OFFLINE_TEXT}」，实际：${shown[0].text}`);
    assert.equal(shown[0].text.includes("线路全部不可用"), false, "旧文案（线路全部不可用）不应再出现");
    report.passed.push(`Idle + all-down round 1: 0 toasts (` + "`streak=1`" + `); round 2: exactly 1 toast with 「${OFFLINE_TEXT}」`);

    /* 样式/位置没动：和一条未经改动的 info toast（偏好线路被迫切换）逐字比对 class 与 bottom */
    const baseline = await page.evaluate(async () => {
      window.dispatchEvent(new Event("hg:line-auto-switched"));
      await new Promise((resolve) => setTimeout(resolve, 150));
      return window.lineDownFixture.toasts.filter((toast) => toast.text.includes("当前线路不可用")).slice(-1)[0] ?? null;
    });
    assert.ok(baseline, "对照 toast 没出来，无法比对样式");
    assert.equal(shown[0].cls, baseline.cls, "toast 的 class 必须与未改动的 info toast 完全一致");
    assert.equal(shown[0].bottom, baseline.bottom, "toast 的位置（bottom）必须与未改动的 info toast 一致");
    report.passed.push("Toast markup/position identical to an untouched info toast (same className, same bottom)");
    await page.screenshot({ path: join(output, "2-offline-toast.png") });
    await context.close();
  }

  {
    /* ③ 中间有一轮探活 ok → 连续计数清零，再 all-down 只算第 1 次 */
    const { context } = await open("offline");
    await pick(1);
    await page.evaluate(() => { window.lineDownFixture.autoMode = "ok"; });
    await pick(1);
    await page.evaluate(() => { window.lineDownFixture.autoMode = "offline"; });
    await pick(1);
    assert.equal((await downToasts()).length, 0, "有 ok 的一轮之后，all-down 只能算第 1 次");
    const streaks = (await streakLogs()).map((line) => /streak=(\d+)/.exec(line)?.[1]);
    assert.deepEqual(streaks, ["1", "1"], `两次 all-down 都应是 streak=1，实际 ${JSON.stringify(streaks)}`);
    report.passed.push("An ok round in between clears the streak: the next all-down is round 1 again (streak=1, no toast)");
    await context.close();
  }

  {
    /* ④ 能连但全被拒/超时 → 另一条文案 */
    const { context } = await open("refused");
    await pick(2);
    const shown = await downToasts();
    assert.equal(shown.length, 1, "refused 场景同样要连续两轮才弹");
    assert.equal(shown[0].text.includes(RETRYING_TEXT), true, `可达但全被拒要用「${RETRYING_TEXT}」，实际：${shown[0].text}`);
    assert.equal(shown[0].text.includes(OFFLINE_TEXT), false, "refused 场景不能报「网络不可用」");
    report.passed.push(`Refused/timeout-only all-down (reachable but no ok): 「${RETRYING_TEXT}」`);
    await page.screenshot({ path: join(output, "3-retrying-toast.png") });
    await context.close();
  }

  assert.deepEqual(errors, []);
  assert.deepEqual(report.external, []);
  console.log(JSON.stringify(report, null, 2));
} catch (error) {
  report.error = String(error.stack || error);
  await page?.screenshot({ path: join(output, "failure.png"), fullPage: true }).catch(() => {});
  console.error(report.error);
  process.exitCode = 1;
} finally {
  await writeFile(join(output, "report.json"), JSON.stringify(report, null, 2));
  await browser?.close();
  await vite?.close();
  console.log(`Artifacts: ${output}`);
}
