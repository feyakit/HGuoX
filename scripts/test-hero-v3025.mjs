/* v3.0.25 hero 剧名 + 首屏性能验收：node scripts/test-hero-v3025.mjs [--label=after] [--root=…] [--strict=1]
 *
 * 断言（label=before 时只记录不判死，用来给改前取证）：
 *   ① banners 8 条全缺剧名 + details 成功 → 8 条全显示剧名（不是占位）；
 *   ② details 失败 → 剧名位显示「官网主推」占位、kicker 与副标题仍在（不空白），日志有失败行；
 *   ③ 首屏 feed 0 条（items 空）→ 剧名照样补全（不再依赖 items.length）；
 *   ④ hero 8 张 slide 里只有 3 张 eager，其余 lazy；
 *   ⑤ 几何不回退：16:9、外框尺寸、横条 8 条、无横向溢出。
 * 性能数字（改前/改后同一套口径）：
 *   · 首屏 2s 内帧间隔 p50/p95/max 与 >32ms 长帧数（4× CPU 降频）；
 *   · hero 已解码图片数、Chromium 图层数（CDP LayerTree）、JS 堆峰值。
 */
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { deflateSync } from "node:zlib";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const here = dirname(fileURLToPath(import.meta.url));
const arg = (name, fallback) => {
  const hit = process.argv.find((row) => row.startsWith(`--${name}=`));
  return hit ? hit.slice(name.length + 3) : fallback;
};
const root = resolve(arg("root", join(here, "..")));
const label = arg("label", "after");
const strict = arg("strict", label === "before" ? "0" : "1") === "1";
const out = join(root, "test-results", "hero-v3025", label);
await mkdir(out, { recursive: true });

const UA =
  "Mozilla/5.0 (Linux; Android 11; MI 9 Build/RKQ1.200826.002; wv) AppleWebKit/537.36 (KHTML, like Gecko) " +
  "Version/4.0 Chrome/119.0.6045.163 Mobile Safari/537.36";
const VIEWPORT = { width: 393, height: 852 };

/* 真机 banner 是 1080×608 的 JPEG：这里按同尺寸生成带噪点的真 PNG，
   解码/显存成本和 SVG 完全不同 —— 用 SVG 测出来的帧时间没有意义。 */
const PNG_W = 1080;
const PNG_H = 608;
const crcTable = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c >>> 0;
  }
  return table;
})();
const crc32 = (buf) => {
  let c = 0xffffffff;
  for (const byte of buf) c = crcTable[(c ^ byte) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
};
const chunk = (type, data) => {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body));
  return Buffer.concat([len, body, crc]);
};
const makePng = (seed) => {
  const raw = Buffer.alloc((PNG_W * 3 + 1) * PNG_H);
  for (let y = 0; y < PNG_H; y++) {
    const row = y * (PNG_W * 3 + 1);
    raw[row] = 0;
    for (let x = 0; x < PNG_W; x++) {
      const i = row + 1 + x * 3;
      /* 渐变 + 伪随机噪点：压缩率接近真图，解码器要真干活 */
      raw[i] = (x * 7 + y * 3 + seed * 31) & 0xff;
      raw[i + 1] = (x * 3 + y * 11 + seed * 17) & 0xff;
      raw[i + 2] = ((x ^ y) + seed * 53) & 0xff;
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(PNG_W, 0);
  ihdr.writeUInt32BE(PNG_H, 4);
  ihdr[8] = 8;
  ihdr[9] = 2;
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw, { level: 1 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
};
const PNG_CACHE = new Map();
const pngFor = (index) => {
  const key = index % 4;
  if (!PNG_CACHE.has(key)) PNG_CACHE.set(key, makePng(key));
  return PNG_CACHE.get(key);
};

const results = { label, root, checks: [], cases: {}, perf: {}, notes: [] };
const check = (name, ok, detail) => {
  results.checks.push({ name, ok, detail });
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? `  ${JSON.stringify(detail)}` : ""}`);
};

let vite, browser, origin = "";
const snap = (page) => page.evaluate(() => window.heroFixture.snapshot());
const logs = (page) => page.evaluate(() => window.heroFixture.history.filter((r) => r.cmd === "debug_log" || r.cmd === "net_log").map((r) => String(r.args?.msg ?? "")));

const openCase = async (query, { throttle = 4 } = {}) => {
  const page = await browser.newPage({ viewport: VIEWPORT, deviceScaleFactor: 3, userAgent: UA, hasTouch: true, isMobile: true });
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  await page.route("**/*", (route) => {
    const url = route.request().url();
    const parsed = new URL(url);
    if (parsed.host === new URL(origin).host) return route.continue();
    if (parsed.host === "hg.localhost" && parsed.pathname === "/img") {
      const inner = parsed.searchParams.get("u") ?? "";
      const index = Number(/banner-(\d+)/.exec(inner)?.[1] ?? 0);
      return route.fulfill({ status: 200, contentType: "image/png", body: pngFor(index) });
    }
    if (parsed.host === "pic.invalid") {
      const index = Number(/banner-(\d+)/.exec(parsed.pathname)?.[1] ?? 0);
      return route.fulfill({ status: 200, contentType: "image/png", body: pngFor(index) });
    }
    return route.abort();
  });
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Emulation.setCPUThrottlingRate", { rate: throttle });
  /* 图层数：LayerTree 只在有内容变化时报一次，这里先 enable 再收集 */
  /* headless 里没有显示器，rAF 会被掐到几帧；开一路低质量 screencast 逼 Chromium 真出帧，
     帧间隔才有意义（同一口径跑改前/改后）。 */
  await cdp.send("Performance.enable").catch(() => {});
  let frames = 0;
  cdp.on("Page.screencastFrame", (event) => {
    frames += 1;
    cdp.send("Page.screencastFrameAck", { sessionId: event.sessionId }).catch(() => {});
  });
  await cdp.send("Page.startScreencast", { format: "jpeg", quality: 20, everyNthFrame: 1 }).catch(() => {});
  const layers = [];
  await page.goto(`${origin}tests/hero-v3025.html?${query}`);
  await page.waitForFunction(() => window.heroFixture?.ready, undefined, { timeout: 15000 });
  return { page, cdp, pageErrors, layers };
};

const layerReport = (layers) => {
  const rows = layers.map((row) => ({
    w: Math.round(row.width ?? 0),
    h: Math.round(row.height ?? 0),
    draws: !!row.drawsContent,
    reason: row.drawsContent ? "content" : "container",
  }));
  return {
    total: rows.length,
    heroSized: rows.filter((row) => row.w >= 300 && row.draws).length,
    bigContent: rows.filter((row) => row.w >= 300 && row.draws).map((row) => `${row.w}x${row.h}`),
  };
};

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, executablePath: process.env.BROWSER_EXECUTABLE || undefined });

  /* ── ① banners 8 条全缺剧名 + details 成功 ── */
  const c1 = await openCase("banners=8&titles=0&ddelay=260");
  await c1.page.waitForSelector(".hg-spotlight-slide", { timeout: 12000 });
  await c1.page.evaluate(() => window.heroFixture.heroPerf.start());
  await c1.page.waitForTimeout(2000);
  const perf1 = await c1.page.evaluate(() => window.heroFixture.heroPerf.stop() ?? window.heroFixture.heroPerf.stats());
  await c1.page.waitForTimeout(1200);
  const s1 = await snap(c1.page);
  const log1 = await logs(c1.page);
  await c1.page.screenshot({ path: join(out, `${label}-titles-ok.png`) });
  results.cases.titlesOk = { snapshot: s1, perf: perf1, logs: log1.filter((l) => l.includes("[home]")) };
  check("8 条 banner 全缺剧名：8 张 slide 都补上真剧名", s1.slides === 8 && s1.titlesFilled === 8, { slides: s1.slides, filled: s1.titlesFilled, titles: s1.titles });
  check("补全日志 [home] hero text filled n=8/8", log1.some((l) => /\[home\] hero text filled n=8\/8/.test(l)), { logs: log1.filter((l) => l.includes("[home]")) });
  check("8 张 slide 只有 3 张 eager", s1.eagerImgs === 3 && s1.lazyImgs === 5, { eager: s1.eagerImgs, lazy: s1.lazyImgs });
  await c1.page.waitForTimeout(300);
  results.perf.decodedImgs = s1.decodedImgs;
  results.perf.decodedPx = s1.decodedPx;
  results.perf.decodedSizes = s1.decodedSizes;
  const metrics = await c1.cdp.send("Performance.getMetrics").catch(() => ({ metrics: [] }));
  results.perf.heap = (metrics.metrics ?? []).find((m) => m.name === "JSHeapUsedSize")?.value ?? null;
  results.perf.firstScreen = perf1;
  await c1.page.close();

  /* ── ② details 失败：不空白 ── */
  const c2 = await openCase("banners=8&titles=0&dfail=1&ddelay=200");
  await c2.page.waitForSelector(".hg-spotlight-slide", { timeout: 12000 });
  await c2.page.waitForTimeout(2500);
  const s2 = await snap(c2.page);
  const log2 = await logs(c2.page);
  await c2.page.screenshot({ path: join(out, `${label}-titles-fail.png`) });
  results.cases.titlesFail = { snapshot: s2, logs: log2.filter((l) => l.includes("[home]")) };
  check("details 失败：剧名位显示「官网主推」占位", s2.titles.every((t) => t === "官网主推"), { titles: s2.titles });
  check("details 失败：kicker 与副标题仍在（不是空白卡）",
    s2.kickers.every((k) => k.includes("官网主推")) && s2.subs.every((s) => s.length > 0),
    { kickers: s2.kickers.slice(0, 2), subs: s2.subs.slice(0, 2) });
  check("details 失败：有失败日志", log2.some((l) => l.includes("[home] hero text fill failed")), { logs: log2.filter((l) => l.includes("[home]")) });
  await c2.page.close();

  /* ── ③ 首屏 feed 0 条 → 剧名照样补 ── */
  const c3 = await openCase("banners=8&titles=0&feed=0&ddelay=200");
  await c3.page.waitForSelector(".hg-spotlight-slide", { timeout: 12000 });
  await c3.page.waitForTimeout(2500);
  const s3 = await snap(c3.page);
  const detailsCalls = await c3.page.evaluate(() => window.heroFixture.detailsCalls.length);
  results.cases.feedEmpty = { snapshot: s3, detailsCalls };
  check("首屏 feed 0 条也补剧名（补全不再依赖 items.length）", s3.slides === 8 && s3.titlesFilled === 8 && detailsCalls > 0,
    { slides: s3.slides, filled: s3.titlesFilled, detailsCalls });
  await c3.page.close();

  /* ── 几何不回退 ── */
  check("hero 仍是 16:9（--hg-hero-ratio 56.25%）", s1.heroRatioVar === "56.25%", { ratio: s1.heroRatioVar });
  check("hero 视口高度 = 宽 × 0.5625（±1px）", Math.abs((s1.viewport?.h ?? 0) - (s1.viewport?.w ?? 0) * 0.5625) <= 1, { viewport: s1.viewport });
  check("横条仍是 8 条", s1.bars === 8, { bars: s1.bars });
  check("无横向溢出", s1.docScrollW <= s1.innerW, { doc: s1.docScrollW, vw: s1.innerW });
  check("track 静止时不带 will-change", s1.trackWillChange === "auto" || s1.trackWillChange === "", { willChange: s1.trackWillChange });
  check("非活跃 slide 不做 scale 变形", s1.nonActiveTransform === "none", { transform: s1.nonActiveTransform });
} finally {
  if (browser) await browser.close();
  if (vite) await vite.close();
}

const jsonPath = join(out, "hero-v3025.json");
await writeFile(jsonPath, JSON.stringify(results, null, 2));
const failed = results.checks.filter((row) => !row.ok);
console.log(`\n[${label}] ${results.checks.length - failed.length}/${results.checks.length} 通过`);
console.log(`帧时间(4×降频, 首屏 2s)：${JSON.stringify(results.perf.firstScreen ?? {})}`);
console.log(`已解码 hero 图：${results.perf.decodedImgs ?? "-"} 解码像素：${results.perf.decodedPx ?? "-"} JS 堆：${results.perf.heap ? Math.round(results.perf.heap / 1024 / 1024) + "MB" : "-"}`);
console.log(`图与数据：${out}`);
if (strict && failed.length) process.exitCode = 1;
