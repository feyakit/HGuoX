// 下一集预热取证：把「切到下一集 → 首帧可见」量出来（关闭 vs 开启，各 5 次）。
//
// 用法：node scripts/test-ep-preheat.mjs [--root <worktree>] [--tag on|off]
//   · 同一支脚本分别跑「带预热的分支」与「origin/main 基线」两棵树，台子与夹具完全一致，
//     差异只可能来自产品代码（基线树里把 tests/ep-preheat.* 与本脚本拷进去即可）。
//   · 媒体：ffmpeg 现生成 60s / 双码率 / VP9 fMP4 / AES-128（显式 IV）片源，
//     由本脚本的「代理模拟器」应答 /hls 与 /seg —— 缓存语义照 src-tauri/src/media.rs
//     的 PL_CACHE / SEG_CACHE（按 u= 参数做键，no-store 不给浏览器缓存），
//     清单改写照 rewrite_playlist（分片 / KEY / MAP 一律改写成 /seg?u=）。
//   · 只有上游时延是人为的：清单 250ms、初始化分片 250ms、key 200ms、首片 600ms；
//     api_play 800ms（在夹具里）。
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createServer as createHttpServer } from "node:http";
import { createCipheriv } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright-core";

const here = dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = args.indexOf(`--${name}`);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};
const root = resolve(argOf("root", join(here, "..")));
const tag = argOf("tag", "branch");
const SWITCHES = Number(argOf("switches", "5"));
const output = join(root, "test-results", "ep-preheat", tag);
mkdirSync(output, { recursive: true });

/* ── 1. 片源（只生成一次） ────────────────────────────────────────── */
const media = join(root, "test-results", "ep-preheat", "_media");
mkdirSync(media, { recursive: true });
const KEY = Buffer.from("0123456789abcdef", "utf8");
const VARIANTS = [{ h: 360, bitrate: "300k" }, { h: 720, bitrate: "900k" }];

const ivOf = (h) => "0x" + h.toString(16).padStart(32, "0");
const build = ({ h, bitrate }) => {
  const rawDir = join(media, `raw${h}`);
  mkdirSync(rawDir, { recursive: true });
  if (!existsSync(join(rawDir, "index.m3u8"))) {
    execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-f", "lavfi",
      "-i", `testsrc2=size=${Math.round(h * 16 / 9)}x${h}:rate=25`, "-t", "60",
      "-c:v", "libvpx-vp9", "-b:v", bitrate, "-g", "25", "-pix_fmt", "yuv420p",
      "-f", "hls", "-hls_segment_type", "fmp4", "-hls_time", "2", "-hls_playlist_type", "vod",
      "-hls_fmp4_init_filename", `init${h}.mp4`, "-hls_segment_filename", join(rawDir, `s${h}-%d.m4s`),
      join(rawDir, "index.m3u8")], { stdio: "pipe", timeout: 180000 });
  }
  /* 分片自己 AES-128-CBC 加密（ffmpeg 不支持加密 fMP4），带显式 IV；init 不加密。 */
  const lines = readFileSync(join(rawDir, "index.m3u8"), "utf8").split("\n");
  const out = [];
  for (const entry of lines) {
    const line = entry.trim();
    if (line.startsWith("#EXT-X-MAP")) {
      out.push(line, `#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=${ivOf(h)}`);
      continue;
    }
    if (line.startsWith("#") || !line) { out.push(entry); continue; }
    const encPath = join(rawDir, `${line}.enc`);
    if (!existsSync(encPath)) {
      const cipher = createCipheriv("aes-128-cbc", KEY, Buffer.from(ivOf(h).slice(2), "hex"));
      writeFileSync(encPath, Buffer.concat([cipher.update(readFileSync(join(rawDir, line))), cipher.final()]));
    }
    out.push(`${line}.enc`);
  }
  return out.join("\n");
};
const variantLists = new Map(VARIANTS.map(v => [v.h, build(v)]));
const MASTER = `#EXTM3U
#EXT-X-VERSION:7
${VARIANTS.map(v => `#EXT-X-STREAM-INF:BANDWIDTH=${v.h === 360 ? 400000 : 1200000},RESOLUTION=${Math.round(v.h * 16 / 9)}x${v.h}\nv${v.h}.m3u8`).join("\n")}
`;

/* ── 2. 代理模拟器（照 media.rs 的缓存与改写） ─────────────────────── */
const LATENCY = { manifest: 250, map: 250, key: 200, segment: 600 };
const abs = (base, uri) => { try { return new URL(uri, base).toString(); } catch { return uri; } };
const LOCAL = "http://hg.localhost";
const enc = (u) => encodeURIComponent(u);
const T0 = Date.now();
const proxy = () => ({
  pl: new Map(), seg: new Map(), timeline: [],
  stat: { plHit: 0, plMiss: 0, segHit: 0, segMiss: 0, cdnBytes: 0, requests: 0 },
});
const mark = (what) => P.timeline.push({ t: Date.now() - T0, what });
let P = proxy();

const rewritePlaylist = (text, base) => text.split("\n").map((line) => {
  const t = line.trim();
  if (!t) return line;
  if (t.startsWith("#")) {
    if (/URI="/.test(t)) {
      return t.replace(/URI="([^"]+)"/g, (_m, uri) => `URI="${LOCAL}/seg?u=${enc(abs(base, uri))}"`);
    }
    return t;
  }
  return `${LOCAL}/seg?u=${enc(abs(base, t))}`;
}).join("\n");

/** 假上游 CDN：第 <ep> 集的所有资源（每集 URL 不同，所以缓存键也不同） */
const cdn = (u) => {
  const m = /^https:\/\/cdn\.fixture\.invalid\/e(\d+)\/(.+)$/.exec(u);
  if (!m) return null;
  const [, ep, file] = m;
  if (file === "master.m3u8") {
    /* master 里写裸文件名，改写由代理做（和真实代理一样） */
    return { kind: "playlist", text: MASTER.replace(/^(v\d+\.m3u8)$/gm, (x) => x) };
  }
  if (file === "key.bin") return { kind: "key", bytes: KEY };
  const mv = /^v(\d+)\.m3u8$/.exec(file);
  if (mv) return { kind: "playlist", text: variantLists.get(Number(mv[1])) };
  const mi = /^init(\d+)\.mp4$/.exec(file);
  if (mi) return { kind: "map", bytes: readFileSync(join(media, `raw${mi[1]}`, `init${mi[1]}.mp4`)) };
  const ms = /^s(\d+)-(\d+)\.m4s\.enc$/.exec(file);
  if (ms) return { kind: "segment", bytes: readFileSync(join(media, `raw${ms[1]}`, `s${ms[1]}-${ms[2]}.m4s.enc`)) };
  return null;
};

const delayed = (ms) => new Promise(r => setTimeout(r, ms));

/** 处理一条代理请求：命中就秒回，未命中按 kind 付时延再从「上游」取 */
let breakEp = 0;   // >0：这一集的 master 清单 404（验失败静默降级）
const serveProxy = async (u) => {
  P.stat.requests += 1;
  const upstream = cdn(u);
  if (!upstream) return null;
  if (breakEp && new RegExp(`/e${breakEp}/`).test(u)) {
    P.timeline.push({ t: Date.now() - T0, fail: "injected", file: u.replace("https://cdn.fixture.invalid/", "") });
    return null;
  }
  const short = u.replace("https://cdn.fixture.invalid/", "").replace(/\?.*$/, "");
  if (upstream.kind === "playlist") {
    if (P.pl.has(u)) { P.stat.plHit += 1; P.timeline.push({ t: Date.now() - T0, hit: "pl", file: short, bytes: P.pl.get(u).length }); return { type: "application/vnd.apple.mpegurl", text: P.pl.get(u) }; }
    P.stat.plMiss += 1;
    P.timeline.push({ t: Date.now() - T0, miss: "pl", file: short, ms: LATENCY.manifest, bytes: Buffer.byteLength(rewritePlaylist(upstream.text, u)) });
    await delayed(LATENCY.manifest);
    const text = rewritePlaylist(upstream.text, u);
    P.stat.cdnBytes += Buffer.byteLength(text);
    P.pl.set(u, text);
    return { type: "application/vnd.apple.mpegurl", text };
  }
  if (P.seg.has(u)) { P.stat.segHit += 1; P.timeline.push({ t: Date.now() - T0, hit: "seg", file: short, bytes: P.seg.get(u).length }); return { type: "application/octet-stream", bytes: P.seg.get(u) }; }
  P.stat.segMiss += 1;
  P.timeline.push({ t: Date.now() - T0, miss: "seg", file: short, bytes: upstream.bytes.length });
  await delayed(upstream.kind === "segment" ? LATENCY.segment : upstream.kind === "map" ? LATENCY.map : LATENCY.key);
  P.stat.cdnBytes += upstream.bytes.length;
  P.seg.set(u, upstream.bytes);
  return { type: "application/octet-stream", bytes: upstream.bytes };
};

/* ── 3. 跑一台 ──────────────────────────────────────────────────── */
let vite, browser;
const report = { tag, root, latency: LATENCY, apiPlayMs: 800, switches: [], frames: null, perEp: {}, failed: [] };

const ensureNextButton = async (page) => {
  for (let i = 0; i < 4; i += 1) {
    if (await page.evaluate(() => window.__p.hasNext())) return true;
    await page.touchscreen.tap(180, 300);
    await page.waitForTimeout(400);
  }
  return false;
};

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false } });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, args: ["--autoplay-policy=no-user-gesture-required"] });
  const context = await browser.newContext({
    viewport: { width: 360, height: 640 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true,
    userAgent: "Mozilla/5.0 (Linux; Android 11; MI 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/87.0.4280.141 Mobile Safari/537.36",
  });
  await context.addInitScript(() => { localStorage.setItem("hguox_app_v1", JSON.stringify({ favs: [], history: [], postHistory: [] })); });

  /* 媒体一律由模拟代理应答：/hls 与 /seg，no-store 与 media.rs 一致 */
  const handler = async (route) => {
    const url = new URL(route.request().url());
    const target = url.searchParams.get("u") || "";
    const hit = await serveProxy(target);
    if (!hit) return route.fulfill({ status: 404, headers: { "cache-control": "no-store" }, body: "no fixture" });
    const headers = {
      "cache-control": "no-store",
      "access-control-allow-origin": "*",
      "content-type": hit.type,
    };
    return route.fulfill({ status: 200, headers, body: hit.text !== undefined ? hit.text : hit.bytes });
  };
  await context.route("**/hls?*", handler);
  await context.route("**/seg?*", handler);

  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", e => errors.push(e.message));
  await page.goto(`${origin}tests/ep-preheat.html?eps=${SWITCHES + 2}&delay=800`, { waitUntil: "domcontentloaded" });
  await page.waitForSelector(".player-root", { timeout: 20000 });
  const boot = await page.evaluate(() => window.__p.waitPlaying(25000));
  assert.ok(boot.ok, `首集没起播：${JSON.stringify(boot)}`);
  console.log(`  起播 ok：dur=${boot.dur}s vw=${boot.vw} (${boot.t}ms)`);

  /* 当前集播放期间的帧间隔（含预热那一段），两臂对比用 */
  for (let i = 0; i < SWITCHES; i += 1) {
    await ensureNextButton(page);
    const before = await page.evaluate(() => ({ stat: window.__p.perEp(), ep: window.__p.state() }));
    await page.evaluate((back) => window.__p.seekNearEnd(back), 16);
    /* 预热窗口：给 2.5s（实测 3 段往返 ~1.2s）。基线树上这 2.5s 什么都没发生。 */
    const frames = await page.evaluate(() => window.__p.frames(2500));
    /* 控件 3s 自动收起：点一下唤回来再点「下一集」（与真机同一条 pointer 链） */
    assert.ok(await ensureNextButton(page), "唤不出「下一集」按钮");
    mark(`click-next from ep${before.ep?.ep}`);
    const r = await page.evaluate(() => window.__p.next());
    await page.waitForTimeout(1200);
    const after = await page.evaluate(() => ({ perEp: window.__p.perEp(), ep: window.__p.state(), logs: window.__p.logs() }));
    report.switches.push({ from: before.ep?.ep, to: after.ep?.ep, ...r, frames });
    report.perEp = after.perEp;
    console.log(`  第 ${i + 1} 次：${before.ep?.ep} → ${after.ep?.ep}  换源 ${r.tSrc}ms  首帧 ${r.tFrame}ms  ` +
      `帧间隔 p50=${frames.p50} p95=${frames.p95} max=${frames.max} jank=${frames.jank}`);
    assert.ok(after.ep?.ep && after.ep.ep !== before.ep?.ep, "没切到下一集");
    if (!report.frames) report.frames = frames;
    await page.evaluate(() => window.__p.waitPlaying(15000));
  }

  mark("phase1-end");
  const phase1Bytes = P.timeline.filter(x => typeof x.bytes === "number" && x.t <= (P.timeline.find(y => y.what === "phase1-end")?.t ?? Infinity))
    .reduce((n, x) => n + x.bytes, 0);
  /* ── 门控取证（第 3 步）：暂停不热、后台不热、同集只热一次、失败静默 ── */
  const gating = [];
  const NO_GATING = args.includes("--no-gating");
  const check = async (name, fn) => {
    try { const r = await fn(); gating.push({ name, pass: true, ...r }); console.log(`  ok   ${name} ${r.note || ""}`); }
    catch (e) { gating.push({ name, pass: false, error: String(e.message || e) }); console.log(`  FAIL ${name}: ${e.message}`); }
  };
  const preheatCount = () => page.evaluate(() => window.__p.preheatLogs().length);

  if (NO_GATING) console.log("  (--no-gating：基线树没有预热代码，跳过门控用例)");
  const gate = (name, fn) => (NO_GATING ? Promise.resolve() : check(name, fn));

  await gate("G1 暂停时不预热", async () => {
    await page.evaluate(() => window.__p.pause());
    const before = await preheatCount();
    await page.evaluate(() => window.__p.seekNearEnd(15));
    await page.waitForTimeout(2500);
    const after = await preheatCount();
    await page.evaluate(() => window.__p.resume());
    assert.equal(after - before, 0, `暂停期间仍预热了 ${after - before} 次`);
    return { note: `(新增预热 ${after - before} 次)` };
  });

  await gate("G2 同一集反复拖到片尾只热一次", async () => {
    await page.evaluate(() => window.__p.resume());
    await page.waitForTimeout(300);
    const before = await preheatCount();
    await page.evaluate(() => window.__p.seekNearEnd(17));
    await page.waitForTimeout(400);
    await page.evaluate(() => window.__p.seekNearEnd(14));
    await page.waitForTimeout(2600);
    await page.evaluate(() => window.__p.seekNearEnd(16));
    await page.waitForTimeout(1200);
    const after = await preheatCount();
    assert.equal(after - before, 1, `同一集预热了 ${after - before} 次（应 1）`);
    return { note: `(3 次拖动 → 预热 ${after - before} 次)` };
  });

  await gate("G3 页面不可见时不预热", async () => {
    /* 换到下一集（新集没热过），置为 hidden 再拖到片尾 */
    assert.ok(await ensureNextButton(page), "唤不出下一集按钮");
    await page.evaluate(() => window.__p.next());
    await page.evaluate(() => window.__p.waitPlaying(15000));
    await page.evaluate(() => window.__p.setHidden(true));
    const before = await preheatCount();
    await page.evaluate(() => window.__p.seekNearEnd(15));
    await page.waitForTimeout(2200);
    const after = await preheatCount();
    await page.evaluate(() => window.__p.setHidden(false));
    assert.equal(after - before, 0, `后台时仍预热了 ${after - before} 次`);
    return { note: `(hidden 期间新增 ${after - before} 次)` };
  });

  report.gating = gating;

  /* G4：清单 404 → 静默降级，不弹 toast、不影响播放与切集 */
  await gate("G4 清单失败静默降级（无 toast、仍能切集）", async () => {
    breakEp = 2;
    await page.goto(`${origin}tests/ep-preheat.html?eps=4&delay=800`, { waitUntil: "domcontentloaded" });
    await page.waitForSelector(".player-root", { timeout: 20000 });
    assert.ok((await page.evaluate(() => window.__p.waitPlaying(25000))).ok, "首集没起播");
    await page.evaluate(() => window.__p.seekNearEnd(15));
    await page.waitForTimeout(3000);
    const st = await page.evaluate(() => ({ logs: window.__p.preheatLogs(), toast: window.__p.toastCount(), state: window.__p.state() }));
    breakEp = 0;
    assert.ok(st.logs.some(l => l.includes("skip")), `没有静默降级日志：${JSON.stringify(st.logs)}`);
    assert.equal(st.toast, 0, `弹了 ${st.toast} 条 toast`);
    assert.ok(st.state && !st.state.err, `播放出错：${JSON.stringify(st.state)}`);
    /* 失败之后切集仍然正常（地址照旧由 prefetch 提供） */
    assert.ok(await ensureNextButton(page), "唤不出下一集按钮");
    const r = await page.evaluate(() => window.__p.next());
    assert.ok(r.tFrame < 15000, "切集首帧超时");
    return { note: `(静默降级日志 ${st.logs.filter(l => l.includes("skip")).length} 条，切集首帧 ${r.tFrame}ms)` };
  });

  report.stat = P.stat;
  report.timeline = P.timeline;
  report.logs = (await page.evaluate(() => window.__p.logs())).filter(l => /preheat|reuse prefetch|merge in-flight/.test(l));
  report.pageErrors = errors;
  await page.screenshot({ path: join(output, "last.png") });

  const list = report.switches.map(s => s.tFrame).sort((a, b) => a - b);
  const med = (xs) => { const s = [...xs].sort((a, b) => a - b); const m = Math.floor(s.length / 2); return s.length % 2 ? s[m] : Math.round((s[m - 1] + s[m]) / 2); };
  report.gatingFailures = (report.gating || []).filter(g => !g.pass).length;
  report.summary = {
    firstFrame: { values: report.switches.map(s => s.tFrame), median: med(list), min: list[0], max: list[list.length - 1] },
    srcSwap: { values: report.switches.map(s => s.tSrc), median: med(report.switches.map(s => s.tSrc)) },
    apiPlayPerEp: report.perEp,
    phase1Bytes,
    proxy: P.stat,
  };
  console.log(`\n  [${tag}] 首帧中位 ${report.summary.firstFrame.median}ms  范围 ${list[0]}–${list[list.length - 1]}ms`);
  console.log(`  api_play 每集 ${JSON.stringify(report.perEp)}`);
  console.log(`  代理命中 pl=${P.stat.plHit}/${P.stat.plHit + P.stat.plMiss} seg=${P.stat.segHit}/${P.stat.segHit + P.stat.segMiss} 上游字节=${(P.stat.cdnBytes / 1024).toFixed(0)}KB`);
  if (report.logs.length) console.log(`  debug.log: ${JSON.stringify(report.logs.slice(0, 6))}`);
} catch (e) {
  report.failed.push(String(e && e.message || e));
  console.error("FAIL", e);
} finally {
  writeFileSync(join(output, "report.json"), JSON.stringify(report, null, 2));
  console.log(`\n[${tag}] ${report.failed.length ? "FAILED" : "PASS"} · 报告 ${join(output, "report.json")}`);
  await browser?.close();
  await vite?.close();
}
process.exit(report.failed.length ? 1 : 0);
