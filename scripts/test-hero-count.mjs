/* v3.0.23 hero 张数 / 几何验收：node scripts/test-hero-count.mjs --label=after
 *
 * 口径（用户 3.0.23 提的新要求）：
 *   ① hero 张数 = banners 全部条数（8 条就 8 部）；
 *   ② 卡永远满宽单张，多出来的只是轮播页：3 部与 8 部的外框 x/y/w/h / 圆角必须逐像素一致；
 *   ③ 首帧（banners 未到）只能出骨架，不许先渲口碑榜 3 部；
 *   ④ banners 0 条 → 回退口碑榜 3 部，同样满宽单卡；
 *   ⑤ 下拉刷新（force）前后尺寸不变、张数不变；
 *   ⑥ 轮播自动切卡时高度不跟着当前那张图的宽高比变。
 *
 * `--label=before` 用同一套夹具跑 `origin/main`（8bd5f7c）的旧代码取证，只记录不断言。
 */
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const here = dirname(fileURLToPath(import.meta.url));
const arg = (name, fallback) => {
  const hit = process.argv.find((row) => row.startsWith(`--${name}=`));
  return hit ? hit.slice(name.length + 3) : fallback;
};
const root = resolve(arg("root", join(here, "..")));
const label = arg("label", "after");
const strict = label !== "before";
const out = join(root, "test-results", "hero-count", label);
await mkdir(out, { recursive: true });

const UA =
  "Mozilla/5.0 (Linux; Android 11; MI 9 Build/RKQ1.200826.002; wv) AppleWebKit/537.36 (KHTML, like Gecko) " +
  "Version/4.0 Chrome/119.0.6045.163 Mobile Safari/537.36";
const VIEWPORT = { width: 393, height: 852 };

/* 每张 banner 给不同宽高比的图（1200×675 / 1200×750 / …）：
   旧代码按图片实测比例算 hero 高度，换一张就变高变矮；新代码必须纹丝不动。 */
const BANNER_HEIGHTS = [675, 750, 720, 690, 780, 700, 740, 660, 730, 760];
const svgImage = (index, kind) => {
  const h = kind === "poster" ? 1600 : BANNER_HEIGHTS[index % BANNER_HEIGHTS.length];
  const w = kind === "poster" ? 1200 : 1200;
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}"><rect width="100%" height="100%" fill="#2b3050"/><text x="40" y="80" fill="#8f9bd6" font-size="48">${kind === "poster" ? "poster" : `banner ${index}`}</text></svg>`;
};

const results = { label, root, checks: [], cases: {}, notes: [] };
const check = (name, ok, detail) => {
  results.checks.push({ name, ok, detail });
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? `  ${JSON.stringify(detail)}` : ""}`);
};

let vite, browser;
const shot = async (page, name) => {
  const path = join(out, `${label}-${name}.png`);
  await page.screenshot({ path });
  return path;
};
const snap = (page) => page.evaluate(() => window.heroFixture.snapshot());

/** 真机下拉刷新：CDP 发真实触摸序列（阈值 64px，阻尼 0.5 → 位移 ≥128px） */
const pullToRefresh = async (page, cdp) => {
  const callsBefore = (await snap(page)).apiHomeCalls;
  await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x: 196, y: 470 }] });
  for (const y of [520, 580, 640, 700, 760]) {
    await cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x: 196, y }] });
    await page.waitForTimeout(30);
  }
  await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  await page.waitForTimeout(1600);
  const after = await snap(page);
  return { fired: after.apiHomeCalls > callsBefore, snapshot: after };
};

const geom = (s) => (s && { x: s.x, y: s.y, w: s.w, h: s.h, radius: s.radius });
const sameGeom = (a, b) => !!a && !!b && a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h;
/* 卡片 x 是 track 位移的函数：自动轮播每 6s 切一次、过渡 0.52s，快照正好落在这 520ms 里
   就会读到「滑动中」的 x（尺寸其实没变）。尺寸验收只比 y/w/h/圆角，x 单独记。 */
const sameCard = (a, b) => !!a && !!b && a.y === b.y && a.w === b.w && a.h === b.h;

const openCase = async ({ banners, delay = 0, titles = false }) => {
  const page = await browser.newPage({ viewport: VIEWPORT, deviceScaleFactor: 1, userAgent: UA, hasTouch: true, isMobile: true });
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  await page.route("**/*", (route) => {
    const url = route.request().url();
    const parsed = new URL(url);
    if (parsed.host === new URL(origin).host) return route.continue();
    if (parsed.host === "pic.invalid") {
      const index = Number(/banner-(\d+)/.exec(parsed.pathname)?.[1] ?? 0);
      const kind = parsed.pathname.includes("poster") ? "poster" : "banner";
      return route.fulfill({ status: 200, contentType: "image/svg+xml", body: svgImage(index, kind) });
    }
    /* 真机上封面走 Rust 的本地解密代理 `http://hg.localhost/img?u=…`：
       这里按同一个入口回图，并让每张 banner 的宽高比不同 —— 旧代码就是拿它当 hero 高度。 */
    if (parsed.host === "hg.localhost" && parsed.pathname === "/img") {
      const inner = parsed.searchParams.get("u") ?? "";
      const index = Number(/banner-(\d+)/.exec(inner)?.[1] ?? 0);
      const kind = inner.includes("poster") ? "poster" : "banner";
      return route.fulfill({ status: 200, contentType: "image/svg+xml", body: svgImage(index, kind) });
    }
    return route.abort();
  });
  const cdp = await page.context().newCDPSession(page);
  await page.goto(`${origin}tests/hero-count.html?banners=${banners}&delay=${delay}&titles=${titles ? 1 : 0}`);
  await page.waitForFunction(() => window.heroFixture?.ready, undefined, { timeout: 15000 });
  return { page, cdp, pageErrors };
};

let origin = "";
try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, executablePath: process.env.BROWSER_EXECUTABLE || undefined });

  const runCase = async (spec) => {
    const key = `banners${spec.banners}${spec.delay ? `-delay${spec.delay}` : ""}`;
    const { page, cdp, pageErrors } = await openCase(spec);

    /* 首帧取证：banners 还没到（骨架在场）时先拍一张、记一次 */
    const skeletonAtFirstFrame = await page.waitForSelector("[data-hero-skeleton]", { timeout: 1200 }).then(() => true).catch(() => false);
    let skeletonShot = null;
    let skeletonSnapshot = null;
    if (skeletonAtFirstFrame) {
      skeletonSnapshot = await snap(page);
      skeletonShot = await shot(page, `${key}-firstframe`);
    }

    /* 等 hero 出现（骨架之后）再等阶段二补剧名落定 */
    await page.waitForFunction(() => document.querySelectorAll(".hg-spotlight-slide").length > 0, undefined, { timeout: 12000 }).catch(() => {});
    await page.waitForTimeout(2200);

    const before = await snap(page);
    const beforeShot = await shot(page, `${key}-before-refresh`);
    const timeline = await page.evaluate(() => window.heroFixture.timeline.slice());

    /* 下拉刷新（force） */
    const refresh = await pullToRefresh(page, cdp);
    const afterRefresh = refresh.snapshot;
    const afterShot = await shot(page, `${key}-after-refresh`);

    /* 再等 13s（≈2 个轮播周期）：自动轮播必须切到别的卡，而外框尺寸不许动 */
    const rotateStart = await page.evaluate(() => window.heroFixture.timeline.length);
    await page.waitForTimeout(13000);
    const afterRotate = await snap(page);
    const rotateTimeline = await page.evaluate((from) => window.heroFixture.timeline.slice(from), rotateStart);
    const rotateShot = await shot(page, `${key}-after-rotate`);

    await page.close();

    const caseResult = {
      spec,
      skeletonAtFirstFrame,
      skeletonSnapshot,
      skeletonShot,
      before,
      afterRefresh,
      refreshFired: refresh.fired,
      beforeShot,
      afterShot,
      rotateShot,
      afterRotate,
      rotateTimeline,
      pageErrors,
      timeline: timeline.filter((row, index, arr) => index === 0 || row.slides !== arr[index - 1].slides || row.skeleton !== arr[index - 1].skeleton || row.h !== arr[index - 1].h),
    };
    results.cases[key] = caseResult;
    return caseResult;
  };

  const c8 = await runCase({ banners: 8 });
  const c3 = await runCase({ banners: 3 });
  const c0 = await runCase({ banners: 0 });
  const cDelay = await runCase({ banners: 8, delay: 1500 });

  /* ── 手势 / 点击回归（hero 的交互链路一条都不许变） ── */
  const g = await openCase({ banners: 8 });
  await g.page.waitForSelector(".hg-spotlight-slide", { timeout: 12000 });
  await g.page.waitForTimeout(2200);
  const swipeFrom = await snap(g.page);
  await g.cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x: 330, y: 170 }] });
  for (const x of [290, 250, 210, 170]) {
    await g.cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x, y: 170 }] });
    await g.page.waitForTimeout(25);
  }
  await g.cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  await g.page.waitForTimeout(900);
  const swipeTo = await snap(g.page);
  check("hero 左滑切到下一张", swipeTo.active === (swipeFrom.active + 1) % swipeFrom.slides,
    { from: swipeFrom.active, to: swipeTo.active, slides: swipeFrom.slides });
  check("左滑后横条选中态同步", swipeTo.barsOn === swipeTo.active, { barsOn: swipeTo.barsOn, active: swipeTo.active });

  /* 点第 5 条横条 → 切到第 5 张 */
  await g.page.locator(".hg-spotlight-bar").nth(4).click();
  await g.page.waitForTimeout(700);
  const tapped = await snap(g.page);
  check("点横条第 5 条切到第 5 张", tapped.active === 4 && tapped.barsOn === 4, { active: tapped.active, barsOn: tapped.barsOn });
  check("点横条后 hero 尺寸不变", sameGeom(geom(swipeTo.shell), geom(tapped.shell)), { a: geom(swipeTo.shell), b: geom(tapped.shell) });

  let detailOpened = false;
  try {
    await g.page.click('.hg-spotlight-slide[data-active="true"] .ios-button.hg-spotlight');
    await g.page.waitForSelector(".hg-detail-hero", { timeout: 8000 });
    detailOpened = true;
  } catch { /* 没进详情就算失败 */ }
  check("点 hero 卡进详情页", detailOpened, { detailOpened });
  await g.page.close();

  check("官网 8 条 → hero 8 部", c8.before.slides === 8, { slides: c8.before.slides });
  check("下拉刷新后仍是 8 部", c8.afterRefresh.slides === 8, { slides: c8.afterRefresh.slides });
  check("下拉刷新真的打了 force api_home", c8.refreshFired === true, { calls: c8.afterRefresh.apiHomeCalls });
  check("官网 3 条 → hero 3 部", c3.before.slides === 3, { slides: c3.before.slides });
  check("官网 0 条 → 回退口碑榜 3 部", c0.before.slides === 3, { slides: c0.before.slides, titles: c0.before.titles });
  check("0 条回退仍是满宽单卡（比例也是 56.25%，与 8 部同高）", c0.before.heroRatioVar === "56.25%", { ratio: c0.before.heroRatioVar });

  /* 横条指示：任何张数都是 .hg-spotlight-bars，8 部压缩槽位，绝不换成数字计数 */
  check("8 部：下方是 8 条横条（不是「1/8」数字计数）",
    c8.before.bars === 8 && c8.before.counterText === "",
    { bars: c8.before.bars, counter: c8.before.counterText });
  check("8 部：横条按容器宽度压缩（is-compact）", c8.before.barsCompact === true, { compact: c8.before.barsCompact });
  check("3 部：下方是 3 条横条（原样式，不压缩）",
    c3.before.bars === 3 && c3.before.barsCompact === false && c3.before.counterText === "",
    { bars: c3.before.bars, compact: c3.before.barsCompact });
  check("0 条回退：下方是 3 条横条", c0.before.bars === 3 && c0.before.counterText === "", { bars: c0.before.bars });
  check("8 部：三条几何场景（8/3/0）hero 高度逐像素相同",
    sameGeom(geom(c8.before.shell), geom(c3.before.shell)) && sameGeom(geom(c8.before.shell), geom(c0.before.shell)),
    { b8: geom(c8.before.shell), b3: geom(c3.before.shell), b0: geom(c0.before.shell) });

  check("3 部与 8 部：hero 外框 x/y/w/h 完全一致", sameGeom(geom(c8.before.shell), geom(c3.before.shell)), {
    b8: geom(c8.before.shell), b3: geom(c3.before.shell),
  });
  check("3 部与 8 部：卡片尺寸与圆角完全一致",
    !!c8.before.card && !!c3.before.card &&
    c8.before.card.w === c3.before.card.w && c8.before.card.h === c3.before.card.h &&
    c8.before.cardRadius === c3.before.cardRadius,
    { card8: c8.before.card, card3: c3.before.card, r8: c8.before.cardRadius, r3: c3.before.cardRadius });

  for (const [name, c] of Object.entries(results.cases)) {
    check(`${name}：下拉刷新前后外框逐像素不变`, sameGeom(geom(c.before.shell), geom(c.afterRefresh.shell)) && sameCard(c.before.card, c.afterRefresh.card),
      { before: geom(c.before.shell), after: geom(c.afterRefresh.shell), cardBefore: c.before.card, cardAfter: c.afterRefresh.card });
    check(`${name}：无横向溢出`, c.afterRefresh.docScrollW <= c.afterRefresh.innerW, { doc: c.afterRefresh.docScrollW, vw: c.afterRefresh.innerW });
  }

  /* 首帧跳动：官网 8 条那条用例（延迟 0）也不许出现中间态张数 */
  const c8counts = [...new Set(c8.timeline.map((row) => row.slides))];
  check("官网 8 条：进页过程张数只有 0 → 8，没有中间 3 部", c8counts.every((n) => n === 0 || n === 8), { counts: c8counts, timeline: c8.timeline });

  const activeSeq = [...new Set(c8.rotateTimeline.map((row) => row.active))].filter((n) => n >= 0);
  const rotateHeights = [...new Set(c8.rotateTimeline.filter((row) => row.slides === 8).map((row) => row.h))];
  check("8 部轮播 13s：自动切卡（active 变化）", activeSeq.length >= 2, { activeSeq });
  check("8 部轮播 13s：每次换卡外框高度逐像素不变", rotateHeights.length === 1, { heights: rotateHeights, activeSeq });

  const tl = cDelay.timeline;
  const counts = [...new Set(tl.map((row) => row.slides))];
  check("banners 延迟 1.5s：首帧是骨架、不是口碑榜", cDelay.skeletonAtFirstFrame === true, { skeleton: cDelay.skeletonAtFirstFrame });
  check("banners 延迟 1.5s：hero 张数只有 0 → 8，没有中间 3 部", counts.every((n) => n === 0 || n === 8), { counts, timeline: tl });
  check("banners 延迟 1.5s：骨架高度 = 落地后高度",
    !!cDelay.before.shell && !!cDelay.skeletonSnapshot?.shell &&
    Math.abs(cDelay.skeletonSnapshot.shell.h - cDelay.before.shell.h) <= 1,
    { skelH: cDelay.skeletonSnapshot?.shell?.h, finalH: cDelay.before.shell?.h });

  check("无页面错误", Object.values(results.cases).every((c) => c.pageErrors.length === 0),
    { errors: Object.values(results.cases).flatMap((c) => c.pageErrors) });
} finally {
  if (browser) await browser.close();
  if (vite) await vite.close();
}

const jsonPath = join(out, "hero-count.json");
await writeFile(jsonPath, JSON.stringify(results, null, 2));
const failed = results.checks.filter((row) => !row.ok);
console.log(`\n[${label}] ${results.checks.length - failed.length}/${results.checks.length} 通过`);
console.log(`图与数据：${out}`);
if (strict && failed.length) process.exitCode = 1;
