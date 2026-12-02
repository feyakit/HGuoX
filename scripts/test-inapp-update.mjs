// 应用内升级验收（3.1.1）：设置页「检查更新」→ 行内进度 → 系统安装器，不跳浏览器。
//
// 真 Settings 页 + 真 store + 真 ToastHost + 真 CSS，只 mock Tauri IPC 与 `hg:update-progress`。
// 平台由 UA 决定，所以安卓 / 桌面 / iOS 各开一个 context。
//
// 判定口径（全部是用户看得见的东西）：
//   ① 安卓：弹窗按钮写「下载并安装（12.3 MB）」，点下去后弹窗关、进度在「检查更新」行里涨，
//      下完调 update_install，全程**不调** open_url；
//   ② 中途失败 → 提示断网、行回到可重试状态、再点一次能装（可重试，不残留半成品由清理命令兜）；
//   ③ 取消 → 调 update_cancel，回来不再走安装，也不弹「下载失败」；
//   ④ 大小 / 指纹不符 → 拒绝安装（update_install 一次都没调），文案说清是校验问题；
//   ⑤ 未授权 → 第一次 install 回 need_permission，行变「允许后回来点此继续」，再点走安装；
//   ⑥ 桌面 / iOS → 仍走旧逻辑（open_url 打开下载页），iOS 弹窗里写明「iOS 需手动安装」，不碰下载命令。
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const output = join(root, "test-results", "inapp-update");
await mkdir(output, { recursive: true });
const report = { scenario: "3.1.1 应用内升级", passed: [], failed: [], data: {}, shots: [], errors: [] };

const step = async (name, fn) => {
  try {
    const value = await fn();
    report.passed.push(name);
    console.log("  ok   " + name);
    return value;
  } catch (error) {
    report.failed.push(`${name}: ${error.message}`);
    console.log("  FAIL " + name + ": " + error.message);
    return null;
  }
};

const UA = {
  android: "Mozilla/5.0 (Linux; Android 11; MI 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/87.0.4280.141 Mobile Safari/537.36",
  ios: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148",
  desktop: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36",
};

const APK_BYTES = 12_845_056;
const APK_URL = "https://github.com/feyakit/HGuoX/releases/download/v3.1.1/HGuoX-3.1.1-arm64.apk";

const vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false } });
await vite.listen();
const origin = vite.resolvedUrls.local[0];
const browser = await chromium.launch({ headless: true, executablePath: process.env.BROWSER_EXECUTABLE || undefined });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function openPage(platform, query) {
  const context = await browser.newContext({
    viewport: { width: 360, height: 640 },
    deviceScaleFactor: 2,
    isMobile: platform !== "desktop",
    hasTouch: platform !== "desktop",
    userAgent: UA[platform],
    reducedMotion: "reduce",
  });
  const page = await context.newPage();
  page.on("pageerror", (error) => report.errors.push(`${platform}/${query}: ${error.message}`));
  await page.goto(`${origin}tests/inapp-update.html?${query}`, { waitUntil: "domcontentloaded" });
  await page.waitForSelector("button.hg-set-row", { timeout: 15000 });
  return { context, page };
}

/* 「关于」分组里的第一行就是「检查更新」：下载中标题会变（下载中 54%），不能靠标题文字找行 */
const aboutRow = () => {
  const groups = [...document.querySelectorAll(".hg-set-group")];
  const about = groups.find((g) => g.querySelector(".hg-set-group-title")?.textContent?.includes("关于"));
  return about?.querySelector("button.hg-set-row") ?? null;
};

const rowState = (page) => page.evaluate(() => {
  const groups = [...document.querySelectorAll(".hg-set-group")];
  const about = groups.find((g) => g.querySelector(".hg-set-group-title")?.textContent?.includes("关于"));
  const row = about?.querySelector("button.hg-set-row");
  return {
    title: row?.querySelector(".hg-set-row-title")?.textContent?.trim() || "",
    sub: row?.querySelector(".hg-set-row-sub")?.textContent?.trim() || "",
    value: row?.querySelector(".hg-set-row-value")?.textContent?.trim() || "",
    disabled: row?.disabled ?? false,
  };
});

const clickRow = (page) => page.evaluate(() => {
  const groups = [...document.querySelectorAll(".hg-set-group")];
  const about = groups.find((g) => g.querySelector(".hg-set-group-title")?.textContent?.includes("关于"));
  about.querySelector("button.hg-set-row").click();
});

const cmds = (page) => page.evaluate(() => window.__updFixture.calls.map((c) => c.cmd));
const callArgs = (page, cmd) => page.evaluate((c) => window.__updFixture.calls.find((x) => x.cmd === c)?.args ?? null, cmd);
const countCalls = (page, cmd) => page.evaluate((c) => window.__updFixture.calls.filter((x) => x.cmd === c).length, cmd);
const toasts = (page) => page.evaluate(() => window.__updFixture.toasts);

async function waitFor(fn, label, timeout = 8000) {
  const start = Date.now();
  for (;;) {
    const value = await fn();
    if (value) return value;
    if (Date.now() - start > timeout) throw new Error(`超时：${label}`);
    await sleep(30);
  }
}
const subMatches = (page, re) => waitFor(async () => re.test((await rowState(page)).sub), `sub 匹配 ${re}`);
const toastHas = (page, text) => waitFor(async () => (await toasts(page)).some((t) => t.includes(text)), `toast 含「${text}」`);

const shot = async (page, name) => {
  /* 滚到「关于」分组再截：默认视口只看到第一张卡 */
  await page.evaluate(() => {
    const groups = [...document.querySelectorAll(".hg-set-group")];
    const about = groups.find((g) => g.querySelector(".hg-set-group-title")?.textContent?.includes("关于"));
    about?.querySelector("button.hg-set-row")?.scrollIntoView({ block: "center" });
  });
  await sleep(120);
  const path = join(output, `${name}.png`);
  await page.screenshot({ path, animations: "disabled" });
  report.shots.push(path);
  return path;
};

/** 打开设置页 → 检查更新 → 弹窗里点主按钮 */
async function checkAndDownload(page) {
  await clickRow(page);
  const dialog = page.getByRole("dialog", { name: "发现新版本" });
  await dialog.waitFor({ state: "visible", timeout: 8000 });
  return dialog;
}

try {
  /* ── ① 安卓成功路径 ───────────────────────────────── */
  {
    const { page, context } = await openPage("android", "scenario=ok");
    try {
      const before = await rowState(page);
      assert.equal(before.sub, "对比 GitHub Release");
      const dialog = await checkAndDownload(page);
      const primary = dialog.getByRole("button", { name: "下载并安装", exact: true });
      await primary.waitFor({ state: "visible", timeout: 5000 });
      report.data.dialogButton = "下载并安装";
      await step("安卓：弹窗按钮写「下载并安装」，正文写「安装包 12.3 MB」", async () => {
        assert.ok(await primary.isVisible());
        const line = await dialog.getByText(/安装包 12\.3 MB/).first().textContent();
        report.data.dialogSizeLine = line?.trim() || "";
        assert.ok(/12\.3 MB/.test(line || ""));
        /* 按钮必须单行：与左侧「稍后」同高（都是 h-9），折行会把它撑高 */
        const box = await primary.boundingBox();
        const later = await dialog.getByRole("button", { name: "稍后" }).boundingBox();
        report.data.buttonBox = { primary: box, later };
        assert.ok(Math.abs(box.height - later.height) <= 1, `按钮被折行：${box.height}px vs ${later.height}px`);
      });
      await shot(page, "android-dialog");

      await primary.click();
      /* 弹窗关掉 → 进度在行内 */
      await step("安卓：点下载后弹窗关闭，进度在「检查更新」行内展开", async () => {
        await waitFor(async () => (await rowState(page)).title.includes("下载中"), "行内出现下载中");
        assert.equal(await page.getByRole("dialog", { name: "发现新版本" }).isVisible().catch(() => false), false);
      });
      const mid = await step("安卓：进度文案带百分比与已下/总大小（标题写百分比，sub 写 x/总 MB · 点此取消）", async () => {
        await waitFor(async () => /^下载中 \d+%$/.test((await rowState(page)).title), "标题出现下载中 xx%");
        await subMatches(page, /^[\d.]+\/12\.3 MB · 点此取消$/);
        const state = await rowState(page);
        return `${state.title} / ${state.sub}`;
      });
      report.data.progressText = mid ?? "";
      await shot(page, "android-progress");

      await step("安卓：下载完成后调 update_install（不跳浏览器）", async () => {
        await toastHas(page, "已打开系统安装界面");
        const cmdsNow = await cmds(page);
        assert.ok(cmdsNow.includes("update_install"), JSON.stringify(cmdsNow));
        assert.ok(!cmdsNow.includes("open_url"), "不该 open_url");
      });
      const args = await callArgs(page, "update_download");
      await step("安卓：下载参数带 url / size / sha256", async () => {
        assert.equal(args.url, APK_URL);
        assert.equal(args.size, APK_BYTES);
        assert.equal(args.sha256, "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
      });
      report.data.downloadArgs = args;
      const installPath = (await callArgs(page, "update_install"))?.path;
      report.data.installPath = installPath;
      await step("安卓：安装参数是私有目录里的 apk 路径", async () => {
        assert.ok(String(installPath).endsWith(".apk"), installPath);
      });
      await step("安卓：下载走事件通道（真 listen 过 hg:update-progress）", async () => {
        const listened = await page.evaluate(() => window.__updFixture.calls.some((c) => c.cmd === "plugin:event|listen"));
        assert.ok(listened);
      });
      await shot(page, "android-installed");
    } finally { await context.close(); }
  }

  /* ── ② 中途失败 + 重试 ───────────────────────────── */
  {
    const { page, context } = await openPage("android", "scenario=midway");
    try {
      const dialog = await checkAndDownload(page);
      await dialog.getByRole("button", { name: /下载并安装/ }).click();
      await step("中途失败：提示断网，行回到可重试状态", async () => {
        await toastHas(page, "下载中断");
        await subMatches(page, /^下载并安装（12\.3 MB）$/);
        assert.equal(await countCalls(page, "update_install"), 0);
      });
      await step("中途失败：弹窗自动回来，里面有「下载地址」可复制兜底", async () => {
        await page.getByRole("dialog", { name: "发现新版本" }).waitFor({ state: "visible", timeout: 5000 });
        await page.getByText("下载地址").first().waitFor({ state: "visible", timeout: 5000 });
      });
      await shot(page, "android-midway-failed");
      await step("中途失败：再点一次能重试成功并进入安装", async () => {
        await page.getByRole("dialog", { name: "发现新版本" }).getByRole("button", { name: "下载并安装", exact: true }).click();
        await toastHas(page, "已打开系统安装界面");
        assert.equal(await countCalls(page, "update_download"), 2);
        assert.equal(await countCalls(page, "update_install"), 1);
      });
      await step("中途失败：失败时调了 update_cleanup（清半成品）", async () => {
        assert.ok((await countCalls(page, "update_cleanup")) >= 1);
      });
    } finally { await context.close(); }
  }

  /* ── ③ 取消 ─────────────────────────────────────── */
  {
    const { page, context } = await openPage("android", "scenario=cancel");
    try {
      const dialog = await checkAndDownload(page);
      await dialog.getByRole("button", { name: /下载并安装/ }).click();
      await waitFor(async () => /^下载中 \d+%$/.test((await rowState(page)).title), "标题出现下载中");
      await shot(page, "android-downloading");
      await step("取消：下载中再点该行 → 调 update_cancel 并回到可重试状态", async () => {
        await clickRow(page);
        await waitFor(async () => (await countCalls(page, "update_cancel")) === 1, "update_cancel");
        await toastHas(page, "已取消下载");
      });
      await sleep(600);
      await step("取消：不再进入安装，也没有「下载失败」这类误导提示，弹窗不回来", async () => {
        assert.equal(await countCalls(page, "update_install"), 0);
        assert.equal(await page.getByRole("dialog", { name: "发现新版本" }).isVisible().catch(() => false), false);
        const list = await toasts(page);
        assert.ok(!list.some((t) => t.includes("下载失败")), JSON.stringify(list));
        await subMatches(page, /^下载并安装（12\.3 MB）$/);
      });
      await shot(page, "android-cancelled");
    } finally { await context.close(); }
  }

  /* ── ④ 校验不通过：大小 / 指纹 ───────────────────── */
  for (const scenario of ["size", "sha"]) {
    const { page, context } = await openPage("android", `scenario=${scenario}`);
    try {
      const dialog = await checkAndDownload(page);
      await dialog.getByRole("button", { name: /下载并安装/ }).click();
      await step(`校验不通过（${scenario}）：拒绝安装并提示「校验不通过」`, async () => {
        await toastHas(page, "安装包校验不通过");
        assert.equal(await countCalls(page, "update_install"), 0, "校验失败不该进安装");
        await subMatches(page, /^下载并安装（12\.3 MB）$/);
      });
      await shot(page, `android-verify-${scenario}`);
    } finally { await context.close(); }
  }

  /* ── ⑤ 未授权「安装未知应用」 ────────────────────── */
  {
    const { page, context } = await openPage("android", "scenario=perm");
    try {
      const dialog = await checkAndDownload(page);
      await dialog.getByRole("button", { name: /下载并安装/ }).click();
      await step("未授权：第一次安装回 need_permission，行提示「允许后回来点此继续」", async () => {
        await toastHas(page, "已打开「安装未知应用」设置");
        await subMatches(page, /^允许安装后点此继续$/);
        assert.equal(await countCalls(page, "update_install"), 1);
      });
      await shot(page, "android-need-permission");
      await step("未授权：授权回来点该行 → 走安装", async () => {
        await clickRow(page);
        await toastHas(page, "已打开系统安装界面");
        assert.equal(await countCalls(page, "update_install"), 2);
      });
    } finally { await context.close(); }
  }

  /* ── ⑥ 桌面 / iOS 仍走旧逻辑 ────────────────────── */
  {
    const { page, context } = await openPage("desktop", "scenario=ok");
    try {
      const dialog = await checkAndDownload(page);
      await step("桌面：按钮仍是「前往下载」，点它调 open_url，不碰下载命令", async () => {
        const button = dialog.getByRole("button", { name: "前往下载" });
        await button.waitFor({ state: "visible", timeout: 5000 });
        await button.click();
        await waitFor(async () => (await countCalls(page, "open_url")) === 1, "open_url");
        assert.equal(await countCalls(page, "update_download"), 0);
        assert.equal(await countCalls(page, "update_install"), 0);
      });
      await shot(page, "desktop-dialog");
    } finally { await context.close(); }
  }
  {
    const { page, context } = await openPage("ios", "scenario=ok");
    try {
      const dialog = await checkAndDownload(page);
      await step("iOS：弹窗写明「iOS 需手动安装」，点前往下载只 open_url", async () => {
        await dialog.getByText("iOS 需手动安装").waitFor({ state: "visible", timeout: 5000 });
        await dialog.getByRole("button", { name: "前往下载" }).click();
        await waitFor(async () => (await countCalls(page, "open_url")) === 1, "open_url");
        assert.equal(await countCalls(page, "update_download"), 0);
      });
      await shot(page, "ios-dialog");
    } finally { await context.close(); }
  }

  /* ── ⑦ 无更新 / 本平台无包 ──────────────────────── */
  {
    const { page, context } = await openPage("android", "scenario=noupdate");
    try {
      await step("无更新：提示「已是最新版本」，不弹窗、不下载", async () => {
        await clickRow(page);
        await toastHas(page, "已是最新版本 v3.1.0");
        assert.equal(await page.getByRole("dialog", { name: "发现新版本" }).isVisible().catch(() => false), false);
        assert.equal(await countCalls(page, "update_download"), 0);
      });
    } finally { await context.close(); }
  }
  {
    const { page, context } = await openPage("android", "scenario=ok&asset=0");
    try {
      const dialog = await checkAndDownload(page);
      await step("安卓但 release 没给本平台出包：退回「前往下载」打开网页", async () => {
        const button = dialog.getByRole("button", { name: "前往下载" });
        await button.waitFor({ state: "visible", timeout: 5000 });
        await button.click();
        await waitFor(async () => (await countCalls(page, "open_url")) === 1, "open_url");
        assert.equal(await countCalls(page, "update_download"), 0);
      });
    } finally { await context.close(); }
  }

  assert.deepEqual(report.errors, []);
  if (report.failed.length) throw new Error(`${report.failed.length} 项失败`);
  console.log(`PASS: ${report.passed.length} 项应用内升级验收通过`);
} catch (error) {
  report.error = String(error.stack || error);
  console.error(report.error);
  process.exitCode = 1;
} finally {
  await writeFile(join(output, "report.json"), JSON.stringify(report, null, 2));
  await browser.close();
  await vite.close();
  console.log(`Artifacts: ${output}`);
}
