/* v3.1.3 组 F/G 量测驱动（只在本地跑，不进产物）。
 *
 * 用法：
 *   node scripts/perf-v313.mjs grid     --label before|after
 *   node scripts/perf-v313.mjs overlay  --label before|after
 *   node scripts/perf-v313.mjs skeleton --label before|after
 *   node scripts/perf-v313.mjs rank     --label before|after
 *
 * 产物：$OUT/<label>-<mode>.json（数字）与 $OUT/<label>-<mode>-*.png（截图）。
 * 同一个脚本分别跑 base（origin/main 7358a77）和 perf/v313-home-render，
 * 两边的夹具、UA、视口、手势完全一致，差值就是 F/G 的改动。
 */
import { execFileSync } from "node:child_process";
import { mkdirSync, existsSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const mode = process.argv[2] ?? "grid";
const arg = (name, fallback) => {
  const i = process.argv.indexOf(`--${name}`);
  return i === -1 ? fallback : process.argv[i + 1] ?? fallback;
};
const label = arg("label", "run");
const out = resolve(arg("out", "/opt/data/workspace/v313-perf"));
const assets = resolve(arg("assets", "/opt/data/workspace/v313-perf/assets"));
const COUNT = Number(arg("n", 90));
mkdirSync(out, { recursive: true });
mkdirSync(assets, { recursive: true });

const UA_ANDROID =
  "Mozilla/5.0 (Linux; Android 11; MI 9 Build/RKQ1.200826.002; wv) AppleWebKit/537.36 (KHTML, like Gecko) " +
  "Version/4.0 Chrome/119.0.6045.163 Mobile Safari/537.36";

/* ---------- 素材：海报 jpg 与背景视频 webm（无则现生成，只做解码成本，不含内容） ---------- */
function ensureAssets() {
  const poster = join(assets, "poster.jpg");
  if (!existsSync(poster)) {
    execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=300x400:rate=1",
      "-frames:v", "1", poster]);
  }
  const clip = join(assets, "bench-bg.webm");
  if (!existsSync(clip)) {
    /* 720p30 的滚动画面：解码器每帧都在干活，弹层背后的 backdrop 采样才有意义。
       Chromium 开源构建不带 H.264，所以用 VP9。 */
    execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=720x1280:rate=30",
      "-t", "6", "-c:v", "libvpx-vp9", "-b:v", "1M", "-pix_fmt", "yuv420p", clip]);
  }
  return { poster, clip };
}

/* ---------- 卡片渲染次数探针：dev server 里给 4 个组件体插一行计数器 ----------
   不改仓库源码（只在内存里改这一份 transform 结果），tsc 也看不到。 */
const counterPlugin = () => ({
  name: "perf-card-render-counter",
  enforce: "pre",
  transform(code, id) {
    if (!id.endsWith("/src/shared/ui/cards.tsx")) return null;
    let next = code;
    for (const name of ["MediaCard", "WaterfallCard", "RowCard", "RankRow"]) {
      const re = new RegExp(`function ${name}\\([\\s\\S]*?\\) \\{\\n`);
      if (!re.test(next)) { console.error(`[perf] 计数器没找到 ${name}`); continue; }
      next = next.replace(re, m => `${m}  window.__cardRenders.${name} += 1;\n`);
    }
    return next;
  },
});

const stats = values => {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const at = p => sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))];
  const sum = sorted.reduce((a, b) => a + b, 0);
  return {
    frames: sorted.length,
    avg: +(sum / sorted.length).toFixed(2),
    p50: +at(0.5).toFixed(2),
    p95: +at(0.95).toFixed(2),
    max: +sorted[sorted.length - 1].toFixed(2),
    over33: sorted.filter(v => v > 33).length,
    over50: sorted.filter(v => v > 50).length,
  };
};

let vite, browser;
try {
  const { poster, clip } = ensureAssets();
  vite = await createServer({
    root,
    cacheDir: join(out, ".vite-cache"),
    plugins: mode === "grid" ? [counterPlugin()] : [],
    server: { host: "127.0.0.1", port: 0, strictPort: false },
    logLevel: "error",
  });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];

  browser = await chromium.launch({
    headless: true,
    executablePath: process.env.BROWSER_EXECUTABLE || undefined,
    args: ["--autoplay-policy=no-user-gesture-required"],
  });
  const context = await browser.newContext({
    viewport: { width: 390, height: 844 },
    userAgent: UA_ANDROID,
    isMobile: true,
    hasTouch: true,
    deviceScaleFactor: 2,
    colorScheme: "dark",
  });
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", e => errors.push(e.message));
  await page.route("**/*", route => {
    const url = new URL(route.request().url());
    if (url.pathname === "/bench-bg.mp4" || url.pathname === "/bench-bg.webm") {
      return route.fulfill({ path: clip, contentType: "video/webm" });
    }
    /* 封面走本地协议代理：http://hg.localhost/img?u=<真实地址>，所以按 /img 拦 */
    if (url.pathname.endsWith(".jpg") || url.pathname === "/img") return route.fulfill({ path: poster, contentType: "image/jpeg" });
    if (url.origin === new URL(origin).origin) return route.continue();
    return route.abort();
  });
  const cdp = await context.newCDPSession(page);

  const report = { mode, label, viewport: "390x844 @2", ua: "Android 11 MI 9 (Chromium)", errors };

  if (mode === "grid") {
    await page.goto(`${origin}tests/perf-home-render.html?mode=grid&n=${COUNT}`, { waitUntil: "load" });
    await page.waitForSelector(".ios-media-grid .ios-poster");
    await page.waitForTimeout(2500); // 图全部落地 + 首屏稳定

    /* ① 卡片几何：拿实测高度当 contain-intrinsic-size（吸第 1..8 项，必然已渲染） */
    report.geometry = await page.evaluate(() => {
      const scroller = document.querySelector("[data-bench-scroller]");
      const items = [...document.querySelectorAll(".ios-media-grid > *")];
      const h = items.map(el => Math.round(el.getBoundingClientRect().height));
      const first = h.slice(0, 8);
      const sorted = [...first].sort((a, b) => a - b);
      const grid = document.querySelector(".ios-media-grid");
      return {
        items: items.length,
        cardWidth: Math.round(items[0].getBoundingClientRect().width),
        first8: first,
        median: sorted[Math.floor(sorted.length / 2)],
        max: sorted[sorted.length - 1],
        gridWidth: Math.round(grid.getBoundingClientRect().width),
        scrollHeight: scroller.scrollHeight,
        clientHeight: scroller.clientHeight,
        computed: getComputedStyle(items[20]).contentVisibility,
        intrinsic: getComputedStyle(items[20]).containIntrinsicSize,
        item20Height: Math.round(items[20].getBoundingClientRect().height),
      };
    });

    /* ② memo：父级重渲染 20 次，数 4 个组件的渲染次数 */
    const before = await page.evaluate(() => ({ ...window.__cardRenders }));
    await page.evaluate(async () => {
      for (let i = 0; i < 20; i += 1) {
        window.__bench.bump(1);
        await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
      }
    });
    const after = await page.evaluate(() => ({ ...window.__cardRenders }));
    report.rerender = {
      parentRerenders: 20,
      cards: COUNT,
      rawBefore: before,
      rawAfter: after,
      rendersDelta: Object.fromEntries(Object.keys(after).map(k => [k, after[k] - before[k]])),
    };

    /* ③ 滚动：10 次快速上滑，量帧时间 / 长任务 / 样式与布局耗时 */
    await page.evaluate(() => { document.querySelector("[data-bench-scroller]").scrollTop = 0; });
    await page.waitForTimeout(400);
    await page.evaluate(() => { window.__longTasks.length = 0; });
    const metricsBefore = await cdp.send("Performance.enable").then(() => cdp.send("Performance.getMetrics"));
    await page.evaluate(() => {
      window.__frames = []; window.__stopFrames = false;
      let last = performance.now();
      const tick = t => { window.__frames.push(t - last); last = t; if (!window.__stopFrames) requestAnimationFrame(tick); };
      requestAnimationFrame(tick);
    });
    await page.mouse.move(195, 600);
    for (let i = 0; i < 10; i += 1) {
      for (let j = 0; j < 8; j += 1) {
        await page.mouse.wheel(0, 102.5);
        await page.waitForTimeout(16);
      }
      await page.waitForTimeout(40);
    }
    await page.waitForTimeout(250);
    const frames = await page.evaluate(() => { window.__stopFrames = true; return window.__frames.slice(1); });
    const longTasks = await page.evaluate(() => [...window.__longTasks]);
    const metricsAfter = await cdp.send("Performance.getMetrics");
    const pick = (metrics, name) => metrics.metrics.find(m => m.name === name)?.value ?? 0;
    report.scroll = {
      gestures: 10,
      distance: 8200,
      frames: stats(frames),
      longTasks: { count: longTasks.length, totalMs: longTasks.reduce((a, b) => a + b, 0), list: longTasks },
      cdp: {
        LayoutDurationMs: +((pick(metricsAfter, "LayoutDuration") - pick(metricsBefore, "LayoutDuration")) * 1000).toFixed(1),
        RecalcStyleDurationMs: +((pick(metricsAfter, "RecalcStyleDuration") - pick(metricsBefore, "RecalcStyleDuration")) * 1000).toFixed(1),
        ScriptDurationMs: +((pick(metricsAfter, "ScriptDuration") - pick(metricsBefore, "ScriptDuration")) * 1000).toFixed(1),
        LayoutCount: pick(metricsAfter, "LayoutCount") - pick(metricsBefore, "LayoutCount"),
        RecalcStyleCount: pick(metricsAfter, "RecalcStyleCount") - pick(metricsBefore, "RecalcStyleCount"),
      },
      scrolledTo: await page.evaluate(() => Math.round(document.querySelector("[data-bench-scroller]").scrollTop)),
    };

    /* ④ 不回退：滚到底再看骨架/角标/比例，并确认滚动位置与元素几何仍对得上 */
    await page.evaluate(() => { document.querySelector("[data-bench-scroller]").scrollTop = 0; });
    await page.waitForTimeout(300);
    await page.screenshot({ path: join(out, `${label}-grid-top.png`) });
    await page.evaluate(() => { document.querySelector("[data-bench-scroller]").scrollTop = 1800; });
    await page.waitForTimeout(300);
    report.afterScroll = await page.evaluate(() => {
      const items = [...document.querySelectorAll(".ios-media-grid > *")];
      const art = items[0].querySelector(".ios-poster-art");
      return {
        ratio: +(art.getBoundingClientRect().height / art.getBoundingClientRect().width).toFixed(4),
        badges: document.querySelectorAll(".ios-poster-flag").length,
        scrollHeight: document.querySelector("[data-bench-scroller]").scrollHeight,
      };
    });
    await page.screenshot({ path: join(out, `${label}-grid-mid.png`) });
  }

  if (mode === "rank") {
    await page.goto(`${origin}tests/perf-home-render.html?mode=rank&n=${COUNT}`, { waitUntil: "load" });
    await page.waitForSelector(".hg-rank-row-v2");
    await page.waitForTimeout(1500);
    report.geometry = await page.evaluate(() => {
      const scroller = document.querySelector("[data-bench-scroller]");
      const rows = [...document.querySelectorAll(".hg-rank-row-v2")];
      const h = rows.map(el => Math.round(el.getBoundingClientRect().height));
      return {
        rows: rows.length,
        first8: h.slice(0, 8),
        scrollHeight: scroller.scrollHeight,
        computed: getComputedStyle(rows[20]).contentVisibility,
        intrinsic: getComputedStyle(rows[20]).containIntrinsicSize,
        measured20: h[20],
      };
    });
    /* 滚到底再回顶：位置跳变会让这张图与 scrollHeight 对不上 */
    const before = await page.evaluate(() => document.querySelector("[data-bench-scroller]").scrollHeight);
    await page.evaluate(() => { document.querySelector("[data-bench-scroller]").scrollTop = 4000; });
    await page.waitForTimeout(600);
    const after = await page.evaluate(() => document.querySelector("[data-bench-scroller]").scrollHeight);
    report.jump = { scrollHeightBefore: before, scrollHeightAfterScroll: after, delta: after - before };
    await page.evaluate(() => { document.querySelector("[data-bench-scroller]").scrollTop = 0; });
    await page.waitForTimeout(400);
    await page.screenshot({ path: join(out, `${label}-rank.png`) });
  }

  if (mode === "overlay") {
    await page.goto(`${origin}tests/perf-home-render.html?mode=overlay`, { waitUntil: "load" });
    await page.waitForSelector("#bg-video");
    const playing = await page.evaluate(async () => {
      const video = document.querySelector("#bg-video");
      video.muted = true;
      try { await video.play(); } catch (e) { return { ok: false, error: String(e) }; }
      await new Promise(r => setTimeout(r, 1200));
      return { ok: video.readyState >= 2 && !video.paused, readyState: video.readyState, currentTime: +video.currentTime.toFixed(2) };
    });
    report.video = playing;

    /* 主线程之外的开销（backdrop-filter 的回读 + 模糊落在光栅线程）只有 trace 看得见：
       统计 2s 内 Paint / RasterTask / GPUTask 等事件的累计时长。 */
    const trace = async () => {
      const sums = new Map();
      const counts = new Map();
      const onData = e => {
        for (const ev of e.value ?? []) {
          if (ev.ph !== "X" || typeof ev.dur !== "number") continue;
          sums.set(ev.name, (sums.get(ev.name) ?? 0) + ev.dur / 1000);
          counts.set(ev.name, (counts.get(ev.name) ?? 0) + 1);
        }
      };
      cdp.on("Tracing.dataCollected", onData);
      await cdp.send("Tracing.start", {
        categories: "devtools.timeline,disabled-by-default-devtools.timeline,cc,gpu,viz,blink",
        transferMode: "ReportEvents",
      });
      await page.waitForTimeout(2000);
      const complete = new Promise(resolve => cdp.once("Tracing.tracingComplete", resolve));
      await cdp.send("Tracing.end");
      await complete;
      cdp.off("Tracing.dataCollected", onData);
      const pickNames = ["Paint", "PaintImage", "RasterTask", "GPUTask", "CompositeLayers", "Layerize",
        "UpdateLayer", "UpdateLayerTree", "PrePaint", "Layout", "UpdateLayoutTree", "DecodeImage",
        "DirectRenderer::DrawFrame", "DisplayScheduler::DrawAndSwap", "Graphics.Pipeline"];
      const rows = pickNames.filter(n => sums.has(n)).map(n => ({
        name: n, totalMs: +sums.get(n).toFixed(1), count: counts.get(n),
      }));
      const all = [...sums.entries()].sort((a, b) => b[1] - a[1]).slice(0, 6)
        .map(([name, ms]) => ({ name, totalMs: +ms.toFixed(1), count: counts.get(name) }));
      return { picked: rows, top: all };
    };

    const sample = async () => {
      await page.evaluate(() => { window.__longTasks.length = 0; });
      const m0 = await cdp.send("Performance.enable").then(() => cdp.send("Performance.getMetrics"));
      await page.evaluate(() => {
        window.__frames = []; window.__stopFrames = false;
        let last = performance.now();
        const tick = t => { window.__frames.push(t - last); last = t; if (!window.__stopFrames) requestAnimationFrame(tick); };
        requestAnimationFrame(tick);
      });
      await page.waitForTimeout(3000);
      const frames = await page.evaluate(() => { window.__stopFrames = true; return window.__frames.slice(1); });
      const longTasks = await page.evaluate(() => [...window.__longTasks]);
      const m1 = await cdp.send("Performance.getMetrics");
      const pick = (m, name) => m.metrics.find(x => x.name === name)?.value ?? 0;
      return {
        frames: stats(frames),
        longTasks: { count: longTasks.length, totalMs: longTasks.reduce((a, b) => a + b, 0) },
        StyleDurationMs: +((pick(m1, "RecalcStyleDuration") - pick(m0, "RecalcStyleDuration")) * 1000).toFixed(1),
        LayoutDurationMs: +((pick(m1, "LayoutDuration") - pick(m0, "LayoutDuration")) * 1000).toFixed(1),
      };
    };

    report.videoOnly = await sample();
    report.videoOnlyTrace = await trace();
    await page.evaluate(() => window.__bench.open());
    await page.waitForSelector(".ios-overlay.is-open .ios-dialog");
    await page.waitForTimeout(500);
    report.dialog = {
      backdropFilter: await page.evaluate(() => getComputedStyle(document.querySelector(".ios-dialog")).backdropFilter),
      background: await page.evaluate(() => getComputedStyle(document.querySelector(".ios-dialog")).backgroundColor),
      rect: await page.evaluate(() => {
        const r = document.querySelector(".ios-dialog").getBoundingClientRect();
        return { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height) };
      }),
    };
    report.dialogOpen = await sample();
    report.dialogOpenTrace = await trace();
    await page.screenshot({ path: join(out, `${label}-overlay.png`) });
  }

  if (mode === "skeleton") {
    await page.goto(`${origin}tests/perf-home-render.html?mode=skeleton`, { waitUntil: "load" });
    await page.waitForSelector("[data-skel]");
    await page.waitForTimeout(700);
    /* 两帧间隔 420ms：扫光在动 → 两张图不一样；静止骨架 → 两张图完全相同 */
    await page.screenshot({ path: join(out, `${label}-shimmer-a.png`) });
    await page.waitForTimeout(420);
    await page.screenshot({ path: join(out, `${label}-shimmer-b.png`) });
    report.shimmer = await page.evaluate(() => {
      const el = document.querySelector("[data-skel]");
      const after = getComputedStyle(el, "::after");
      return {
        contain: getComputedStyle(el).contain,
        afterAnimation: after.animationName,
        afterDuration: after.animationDuration,
        afterTransform: after.transform,
      };
    });
  }

  writeFileSync(join(out, `${label}-${mode}.json`), JSON.stringify(report, null, 2));
  console.log(JSON.stringify(report, null, 2));
} finally {
  await browser?.close();
  await vite?.close();
}
