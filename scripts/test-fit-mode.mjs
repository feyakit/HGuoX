// 播放页「画面模式（全屏铺满 / 适应留边）」验收（3.1.2 W128）。
//
// 用真 EpisodePlayer + 真 CSS + **真解码**的一段 VP9 webm（脚本用 ffmpeg 现生成），
// 片源走 ${LOCAL}/seg?... → playbackSource 判 native 直连，Playwright route 供字节，
// 所以 videoWidth/Height 与画面像素都是真的：object-fit 的裁切量与黑边高度直接从截图里数。
//
// 视口 393×852 @ dpr 2.75（小米9 的 dp 尺寸 / 物理 1080×2343）。
//
//   node scripts/test-fit-mode.mjs                  # 完整验收（分支构建）
//   FIT_ROOT=<dir> FIT_ONLY_RAIL=1 node …           # 只在基线 worktree 上量右栏三颗的几何（改前对照）
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const here = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const root = process.env.FIT_ROOT ? resolve(process.env.FIT_ROOT) : here;
const output = join(here, "test-results", "fit-mode");
await mkdir(output, { recursive: true });
const ONLY_RAIL = process.env.FIT_ONLY_RAIL === "1";

const report = { root, passed: [], failed: [], shots: [], data: {} };
const step = async (n, fn) => {
  try { await fn(); report.passed.push(n); console.log("  ok   " + n); }
  catch (e) { report.failed.push(`${n}: ${e.message}`); console.log("  FAIL " + n + ": " + e.message); }
};
const near = (a, b, tol, label) => assert.ok(Math.abs(a - b) <= tol, `${label}: 实际 ${a}，期望 ${b} ±${tol}`);

/* ── 生成两段真能解码的测试片（白边框 + 四角色块，裁切/黑边一眼可辨且可数） ── */
const clip = (w, h, name) => {
  const file = join(output, name);
  const box = (x, y, bw, bh, c) => `drawbox=x=${x}:y=${y}:w=${bw}:h=${bh}:color=${c}:t=fill`;
  const t = Math.round(Math.min(w, h) * 0.014);      // 内嵌白框线宽
  const ix = Math.round(w * 0.07), iy = Math.round(h * 0.07);  // 内嵌白框内缩
  const cw = Math.round(w * 0.13), ch = Math.round(h * 0.13);  // 四角色块
  const vf = [
    box(0, 0, w, h, "0x16233f"),
    box(ix, iy, w - 2 * ix, t, "white"), box(ix, h - iy - t, w - 2 * ix, t, "white"),
    box(ix, iy, t, h - 2 * iy, "white"), box(w - ix - t, iy, t, h - 2 * iy, "white"),
    box(ix, iy, cw, ch, "0xff3b30"),
    box(w - ix - cw, iy, cw, ch, "0x34c759"),
    box(ix, h - iy - ch, cw, ch, "0x0a84ff"),
    box(w - ix - cw, h - iy - ch, cw, ch, "0xffd60a"),
    box(0, Math.round(h / 2) - 8, w, 16, "white"),
  ].join(",");
  execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-f", "lavfi",
    "-i", `color=c=0x16233f:s=${w}x${h}:r=10:d=20`, "-vf", vf,
    "-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8",
    "-pix_fmt", "yuv420p", "-b:v", "1M", file]);
  return file;
};
const CLIPS = { port: clip(1080, 1920, "portrait-1080x1920.webm"), land: clip(1920, 1080, "landscape-1920x1080.webm") };

const vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false } });
await vite.listen();
const origin = vite.resolvedUrls.local[0];
const browser = await chromium.launch({ headless: true, executablePath: process.env.BROWSER_EXECUTABLE || undefined });
const context = await browser.newContext({
  viewport: { width: 393, height: 852 }, deviceScaleFactor: 2.75, isMobile: true, hasTouch: true,
  userAgent: "Mozilla/5.0 (Linux; Android 11; MI 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/87.0.4280.141 Mobile Safari/537.36",
});
const page = await context.newPage();
const errors = [];
page.on("pageerror", (e) => errors.push(e.message));

/* /seg 由我们供字节：带 Range 的头按 206 回，否则 200 全量。片源按 ?u=port|land 选。
   ambientGlow 会读画面像素（canvas），所以必须给 CORS 头，否则视频被判污染、微光静默失效。 */
await context.route("**/seg?*", async (route) => {
  const url = new URL(route.request().url());
  const kind = url.searchParams.get("u") === "land" ? "land" : "port";
  const body = (await import("node:fs")).readFileSync(CLIPS[kind]);
  const range = route.request().headers()["range"];
  const cors = { "access-control-allow-origin": "*", "accept-ranges": "bytes", "content-type": "video/webm" };
  if (range) {
    const m = /bytes=(\d+)-(\d*)/.exec(range);
    const start = m ? Number(m[1]) : 0;
    const end = m && m[2] ? Number(m[2]) : body.length - 1;
    return route.fulfill({ status: 206, headers: { ...cors, "content-range": `bytes ${start}-${end}/${body.length}`, "content-length": String(end - start + 1) }, body: body.subarray(start, end + 1) });
  }
  return route.fulfill({ status: 200, headers: cors, body });
});

const qs = (o = {}) => {
  const q = new URLSearchParams({ eps: String(o.eps ?? 3), vids: String(o.vids ?? 2) });
  if (o.endless) q.set("endless", "1");
  if (o.glow) q.set("glow", "1");
  return q.toString();
};
/** 默认关微光（glow=0）：黑边才会是纯 #000，行/列扫描才有判据。
 *  微光开着时黑边会被画面颜色淡淡染上（3.1.1 既有观感），那种工况单独截图、只记亮度不断言。 */
const boot = async (kind, opts = {}) => {
  await page.goto(`${origin}tests/fit-mode.html?src=${kind}&${qs(opts)}`, { waitUntil: "domcontentloaded" });
  await page.waitForSelector(".player-root [data-hg-control=\"fit-mode\"], .player-root video", { timeout: 20000 });
  await page.waitForFunction(() => {
    const v = document.querySelector("video");
    return v && v.readyState >= 2 && v.videoWidth > 0;
  }, null, { timeout: 25000 });
  await page.waitForTimeout(600);
};
/** 控件层（3s 自动收起）显隐控制：量右栏要它出来，量黑边要它收掉（否则底栏压在
 *  下方黑边上，行扫描会把「底栏那一块」算进画面）。单击画面 = 净屏/唤回。 */
const setControls = async (visible) => {
  const has = () => page.evaluate(() => !!document.querySelector(".mobile-video-action-rail"));
  for (let i = 0; i < 4; i++) {
    if ((await has()) === visible) return;
    await page.touchscreen.tap(196, 150);
    await page.waitForTimeout(450);
  }
  if ((await has()) !== visible) throw new Error(`控件层没能切到${visible ? "显示" : "收起"}`);
};

const probe = async () => (await setControls(true), page.evaluate(() => {
  const v = document.querySelector("video");
  const r = v.getBoundingClientRect();
  const btn = document.querySelector('[data-hg-control="fit-mode"]');
  const rail = document.querySelector(".mobile-video-action-rail");
  const railBtns = rail ? [...rail.querySelectorAll(".ios-button")].map((b) => {
    const x = b.getBoundingClientRect();
    return { label: b.getAttribute("aria-label") || "", x: +x.x.toFixed(2), y: +x.y.toFixed(2), w: +x.width.toFixed(2), h: +x.height.toFixed(2) };
  }) : [];
  const fitRect = btn ? btn.getBoundingClientRect() : null;
  return {
    objectFit: getComputedStyle(v).objectFit,
    videoBox: [+r.x.toFixed(1), +r.y.toFixed(1), +r.width.toFixed(1), +r.height.toFixed(1)],
    src: [v.videoWidth, v.videoHeight],
    stored: localStorage.getItem("hguox_fit_mode_v1"),
    fitAria: btn ? btn.getAttribute("aria-label") : null,
    fitRect: fitRect ? [+fitRect.x.toFixed(1), +fitRect.y.toFixed(1), +fitRect.width.toFixed(1), +fitRect.height.toFixed(1)] : null,
    fitIcon: btn ? +btn.querySelector("svg").getBoundingClientRect().width.toFixed(1) : null,
    railBtns,
    railAnchor: rail ? +((rail.getBoundingClientRect().top + rail.getBoundingClientRect().height / 2) / innerHeight).toFixed(4) : null,
    toast: (document.querySelector(".ios-toast-host")?.textContent || "").trim(),
    visibleId: document.querySelector(".player-root")?.getAttribute("data-visible-id"),
    errorBanner: document.querySelector(".player-root [class*=err]")?.textContent || "",
  };
}));

/* 截图逐行/逐列数黑边：截图是设备像素，除以 dpr 换算成 CSS。
   判定「这一行是画面」= 横向 9 个采样点里有一个 max(R,G,B) ≥ 45。
   阈值 45 的来源：测试画面底色是深藏青 (19,35,62)（max 62），黑边是纯黑 0；
   残留过渡层最亮 29（实测），落在这条线下面 —— 不会把黑边算成画面。 */
const bars = async (shotName) => {
  await setControls(false);            // 黑边上有底栏/胶囊就不是"黑边"了
  /* 控件淡出 380ms + toast 淡出：等够再截，否则黑边上盖着半透明层。 */
  await page.waitForTimeout(1400);
  const buf = await page.screenshot({ path: join(output, shotName) });
  const out = await page.evaluate(async (b64) => {
    const img = await createImageBitmap(await (await fetch("data:image/png;base64," + b64)).blob());
    const c = new OffscreenCanvas(img.width, img.height);
    const ctx = c.getContext("2d", { willReadFrequently: true });
    ctx.drawImage(img, 0, 0);
    const d = ctx.getImageData(0, 0, img.width, img.height).data;
    const px = (x, y) => { const i = ((y * img.width) + x) * 4; return [d[i], d[i + 1], d[i + 2]]; };
    const isPicture = (p) => Math.max(p[0], p[1], p[2]) >= 45;
    const rowPic = (y) => { for (let k = 1; k <= 9; k++) if (isPicture(px(Math.round((img.width * k) / 10), y))) return true; return false; };
    const colPic = (x) => { for (let k = 1; k <= 9; k++) if (isPicture(px(x, Math.round((img.height * k) / 10)))) return true; return false; };
    let top = 0; while (top < img.height && !rowPic(top)) top++;
    let bottom = 0; while (bottom < img.height - top && !rowPic(img.height - 1 - bottom)) bottom++;
    let left = 0; while (left < img.width && !colPic(left)) left++;
    let right = 0; while (right < img.width - left && !colPic(img.width - 1 - right)) right++;
    /* 黑边平均亮度（取上方黑边正中一带，证明它到底有多黑） */
    const mid = Math.max(1, Math.round(top / 2));
    let sum = 0, n = 0;
    for (let x = 0; x < img.width; x += 7) { const p = px(x, mid); sum += (p[0] + p[1] + p[2]) / 3; n++; }
    return { w: img.width, h: img.height, top, bottom, left, right, barMean: +(sum / n).toFixed(1) };
  }, buf.toString("base64"));
  const dpr = 2.75;
  return {
    shot: join(output, shotName),
    device: { w: out.w, h: out.h },
    barMeanLuma: out.barMean,
    css: {
      top: +(out.top / dpr).toFixed(1), bottom: +(out.bottom / dpr).toFixed(1),
      left: +(out.left / dpr).toFixed(1), right: +(out.right / dpr).toFixed(1),
      visibleW: +((out.w - out.left - out.right) / dpr).toFixed(1),
      visibleH: +((out.h - out.top - out.bottom) / dpr).toFixed(1),
    },
  };
};

/** 点右栏「画面模式」。控件层 3s 自动收起，命中时可能正好在收起的边界上：
 *  点完核对 object-fit 真的翻了，没翻就唤回控件重试（最多 3 次）。 */
const tapFit = async () => {
  const before = await page.evaluate(() => getComputedStyle(document.querySelector("video")).objectFit);
  for (let i = 0; i < 3; i++) {
    await setControls(true);
    await page.waitForTimeout(120);
    const r = await page.evaluate(() => {
      const b = document.querySelector('[data-hg-control="fit-mode"]');
      if (!b) return null;
      const x = b.getBoundingClientRect();
      return { x: x.x + x.width / 2, y: x.y + x.height / 2, op: getComputedStyle(b).pointerEvents };
    });
    if (!r) continue;
    await page.touchscreen.tap(r.x, r.y);
    await page.waitForTimeout(500);
    const after = await page.evaluate(() => getComputedStyle(document.querySelector("video")).objectFit);
    if (after !== before) return;
  }
  throw new Error("点了 3 次「画面模式」object-fit 都没变");
};

/** 上滑换下一部（真手势：CDP touch，200px/3 段） */
const swipeUp = async () => {
  const cdp = await context.newCDPSession(page);
  const x = 196, y0 = 620, y1 = 300;
  await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y: y0 }] });
  for (let i = 1; i <= 4; i++) {
    await cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x, y: y0 + ((y1 - y0) * i) / 4 }] });
    await page.waitForTimeout(16);
  }
  await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  await page.waitForTimeout(900);
};

try {
  if (ONLY_RAIL) {
    await boot("port");
    report.data.railBaseline = (await probe()).railBtns;
    await page.screenshot({ path: join(output, "rail-baseline.png") });
  } else {
    /* ───── 竖版片源 1080×1920，竖屏 393×852 ───── */
    await boot("port");
    const p0 = await probe();
    const b0 = await bars("portrait-cover.png");
    report.data.portraitDefault = p0;
    report.data.portraitCover = { fit: p0.objectFit, bars: b0 };

    await step("竖版源默认 cover（没选过就不写盘）", async () => {
      assert.equal(p0.objectFit, "cover", `object-fit=${p0.objectFit}`);
      assert.equal(p0.stored, null, `localStorage=${p0.stored}`);
      assert.deepEqual(p0.src, [1080, 1920], `片源 ${p0.src}`);
    });
    await step("cover：铺满、四周黑边 0（横向被裁 43.1 CSS/侧）", async () => {
      near(b0.css.left, 0, 1.5, "左黑边");
      near(b0.css.right, 0, 1.5, "右黑边");
      near(b0.css.top, 0, 1.5, "上黑边");
      near(b0.css.bottom, 0, 1.5, "下黑边");
    });
    await step("右栏几何：新按钮 44×44 / 图标 26 / 间距 14 / 右距边 12，原三颗位置不动", async () => {
      const bs = p0.railBtns;
      assert.equal(bs.length, 4, `栏内按钮数 ${bs.length}`);
      for (const b of bs) { near(b.w, 44, 0.6, `${b.label} 宽`); near(b.h, 44, 0.6, `${b.label} 高`); }
      near(bs[1].y - (bs[0].y + 44), 14, 0.6, "点赞→收藏 间距");
      near(bs[2].y - (bs[1].y + 44), 14, 0.6, "收藏→评论 间距");
      near(bs[3].y - (bs[2].y + 44), 14, 0.6, "评论→画面模式 间距");
      near(bs[3].x + 44, 393 - 12, 0.6, "右缘（--sar=0 ⇒ 距边 12）");
      assert.equal(p0.fitIcon, 26, `图标 ${p0.fitIcon}`);
    });

    await tapFit();
    const p1 = await probe();
    const b1 = await bars("portrait-contain.png");
    report.data.portraitContain = { fit: p1.objectFit, bars: b1, toast: p1.toast, stored: p1.stored };
    await step("点一下 → contain：上下黑边各 76.7、左右 0、画面完整", async () => {
      assert.equal(p1.objectFit, "contain", `object-fit=${p1.objectFit}`);
      near(b1.css.top, 76.7, 2, "上黑边");
      near(b1.css.bottom, 76.7, 2, "下黑边");
      near(b1.css.left, 0, 1.5, "左黑边");
      near(b1.css.right, 0, 1.5, "右黑边");
      near(b1.css.visibleH, 698.7, 2, "可见高");
      near(b1.css.visibleW, 393, 1.5, "可见宽");
    });
    await step("提示走 playback-hint 槽、写明当前模式", async () => {
      assert.match(p1.toast, /适应留边/, `toast=${p1.toast}`);
    });
    await step("写盘 hguox_fit_mode_v1=contain，按钮 aria 跟着翻", async () => {
      assert.equal(p1.stored, "contain", `localStorage=${p1.stored}`);
      assert.match(p1.fitAria || "", /切换为全屏铺满/, `aria=${p1.fitAria}`);
    });

    await step("切集（点「下一集」，真换到第 2 集）后仍是 contain", async () => {
      await setControls(true);
      const next = page.locator('[aria-label^="下一集"]').first();
      await next.tap({ timeout: 8000 });
      await page.waitForFunction(() => window.fitModeFixture.calls.some((c) => c.cmd === "api_play" && Number(c.args.ep) === 2), null, { timeout: 25000 });
      await page.waitForTimeout(800);
      const p = await probe();
      report.data.afterEpisode = { fit: p.objectFit, stored: p.stored, aria: p.fitAria };
      assert.equal(p.objectFit, "contain", `切集后 object-fit=${p.objectFit}`);
      assert.equal(p.stored, "contain");
      await page.screenshot({ path: join(output, "portrait-contain-ep2.png") });
    });

    await step("退出重进（整页重载）仍是 contain", async () => {
      await boot("port");
      const p = await probe();
      assert.equal(p.stored, "contain", `localStorage=${p.stored}`);
      assert.equal(p.objectFit, "contain", `重进后 object-fit=${p.objectFit}`);
      assert.match(p.fitAria || "", /切换为全屏铺满/, `aria=${p.fitAria}`);
    });

    await step("切剧（抖音模式上滑换下一部，真换到 id=992）后仍是 contain", async () => {
      await boot("port", { endless: true });
      assert.equal((await probe()).objectFit, "contain", "切剧前就已经不是 contain 了");
      const before = (await probe()).visibleId;
      await swipeUp();
      await page.waitForFunction(() => window.fitModeFixture.calls.some((c) => c.cmd === "api_play" && Number(c.args.id) === 992), null, { timeout: 25000 });
      await page.waitForTimeout(800);
      const p = await probe();
      report.data.afterDrama = { before, after: p.visibleId, fit: p.objectFit, stored: p.stored };
      assert.notEqual(p.visibleId, before, `上滑后 visible-id 仍是 ${p.visibleId}`);
      assert.equal(p.objectFit, "contain", `切剧后 object-fit=${p.objectFit}`);
      await page.screenshot({ path: join(output, "portrait-contain-next-drama.png") });
    });

    /* ───── 横版片源 1920×1080（先清掉用户选择，验默认值） ───── */
    await step("横版源默认 contain：上下黑边各 315.5、可见画面 393×221", async () => {
      await page.evaluate(() => localStorage.removeItem("hguox_fit_mode_v1"));
      await boot("land");
      const p = await probe();
      const b = await bars("landscape-contain.png");
      report.data.landscapeDefault = { fit: p.objectFit, bars: b, src: p.src };
      assert.deepEqual(p.src, [1920, 1080], `片源 ${p.src}`);
      assert.equal(p.objectFit, "contain", `object-fit=${p.objectFit}`);
      near(b.css.top, 315.5, 3, "上黑边");
      near(b.css.bottom, 315.5, 3, "下黑边");
      near(b.css.visibleH, 221, 3, "可见高");
    });
    await step("横版源点一下 → cover：铺满、上下黑边 0", async () => {
      await tapFit();
      const p = await probe();
      const b = await bars("landscape-cover.png");
      report.data.landscapeCover = { fit: p.objectFit, bars: b, stored: p.stored, toast: p.toast };
      assert.equal(p.objectFit, "cover", `object-fit=${p.objectFit}`);
      near(b.css.top, 0, 1.5, "上黑边");
      near(b.css.bottom, 0, 1.5, "下黑边");
      assert.equal(p.stored, "cover", `localStorage=${p.stored}`);
    });

    /* 微光开着时的真机观感（3.1.1 既有功能：黑边会被画面颜色淡淡染一层），只记录不断言纯黑 */
    await step("微光开着时的 contain（记录黑边亮度，不断言纯黑）", async () => {
      await page.evaluate(() => localStorage.setItem("hguox_fit_mode_v1", "contain"));
      await boot("port", { glow: true });
      const b = await bars("portrait-contain-glow.png");
      report.data.portraitContainGlow = { bars: b, note: "默认开启 AmbientGlow，黑边被画面色晕染色，非纯黑是既有观感" };
      assert.equal((await probe()).objectFit, "contain");
    });

    /* 交付图：控件层在场（右栏 4 颗 + toast），用来佐证入口位置与图标两态 */
    await step("交付图：右栏 4 颗 + 模式提示（竖版 cover / contain、横版 contain）", async () => {
      await page.evaluate(() => localStorage.removeItem("hguox_fit_mode_v1"));
      await boot("port");
      await setControls(true);
      await page.screenshot({ path: join(output, "ui-portrait-cover-controls.png") });
      await tapFit();
      const fitNow = await page.evaluate(() => getComputedStyle(document.querySelector("video")).objectFit);
      await page.screenshot({ path: join(output, "ui-portrait-contain-controls.png") });
      report.data.uiShotFit = fitNow;
      assert.equal(fitNow, "contain", `交付图里应是 contain，实际 ${fitNow}`);
      /* 控件层 3s 自动收起：截图 + 两次点击之后可能正好跨过这条线，
         这里显式唤回，避免把「控件层已收起」误判成「按钮没了」。 */
      await setControls(true);
      const icon = await page.evaluate(() => {
        const b = document.querySelector('[data-hg-control="fit-mode"]');
        return { paths: b.querySelectorAll("svg path, svg rect").length, aria: b.getAttribute("aria-label") };
      });
      report.data.fitIconPaths = icon;
      await page.evaluate(() => localStorage.removeItem("hguox_fit_mode_v1"));
      await boot("land");
      await setControls(true);
      await page.screenshot({ path: join(output, "ui-landscape-contain-controls.png") });
      assert.ok(icon.paths >= 3, `图标内元素数 ${icon.paths}`);
    });

    await step("页面无 JS 异常", async () => {
      assert.deepEqual(errors, [], errors.join(" | "));
    });
  }
} finally {
  report.passCount = report.passed.length;
  report.failCount = report.failed.length;
  await writeFile(join(output, process.env.FIT_ONLY_RAIL === "1" ? "rail-report.json" : "report.json"), JSON.stringify(report, null, 2));
  await browser.close();
  await vite.close();
}
console.log(`\n${report.passed.length} passed / ${report.failed.length} failed  → ${output}`);
if (report.failed.length) process.exitCode = 1;
