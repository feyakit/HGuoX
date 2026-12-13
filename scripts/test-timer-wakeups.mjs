// 播放期定时器计数台（A3/A4 验收）：把「暂停 / 后台 / 正常播放」三态各 60s 的
// setInterval 回调次数数出来，改前改后跑同一支脚本、同一套夹具。
//
// 用法：node scripts/test-timer-wakeups.mjs [--root <worktree>] [--tag before|after] [--seconds 60]
//
// 台子复用 tests/ep-preheat.*（真 EpisodePlayer + 真 hls.js + 真 VP9 fMP4 解码，媒体由本脚本的
// 代理模拟器应答，语义照 media.rs）—— 和 3.1.4 的预热取证台是同一棵树上的同一套东西，
// 只有「数定时器」这一段是新的：
//   · 页面加载前注入 setInterval/clearInterval 包装，记每一次回调的时间戳和创建栈；
//   · 三态各开一个 60s 窗口，窗口内的回调按「周期 + 创建栈顶层」归档，折算成次/分；
//   · 顺手记 <video> 状态与转圈（.spinner）出现次数，证明停表没把播放弄坏。
//
// 旧基线（3.1.4，`upstream-594-601-644-645-triage.md` §5.2 手测）：暂停 ≈1,380 次/分、后台 ≈1,380 次/分。
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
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
const tag = argOf("tag", "run");
const SECONDS = Number(argOf("seconds", "60"));
const output = join(root, "test-results", "timer-wakeups", tag);
mkdirSync(output, { recursive: true });

/* ── 1. 片源：与 ep-preheat 共用同一份缓存目录 ─────────────────────── */
const media = join(root, "test-results", "ep-preheat", "_media");
mkdirSync(media, { recursive: true });
const KEY = Buffer.from("0123456789abcdef", "utf8");
const VARIANTS = [{ h: 360, bitrate: "300k" }, { h: 720, bitrate: "900k" }];
/* 片源时长要盖住 60s 播放窗口：60s 的片子会在窗口末尾正好播完、自动切集，把录音搞脏 */
const DUR = 150;
const ivOf = (h) => "0x" + h.toString(16).padStart(32, "0");
const build = ({ h, bitrate }) => {
  const rawDir = join(media, `raw${h}x${DUR}`);
  mkdirSync(rawDir, { recursive: true });
  if (!existsSync(join(rawDir, "index.m3u8"))) {
    execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-f", "lavfi",
      "-i", `testsrc2=size=${Math.round(h * 16 / 9)}x${h}:rate=25`, "-t", String(DUR),
      "-c:v", "libvpx-vp9", "-b:v", bitrate, "-g", "25", "-pix_fmt", "yuv420p",
      "-f", "hls", "-hls_segment_type", "fmp4", "-hls_time", "2", "-hls_playlist_type", "vod",
      "-hls_fmp4_init_filename", `init${h}.mp4`, "-hls_segment_filename", join(rawDir, `s${h}-%d.m4s`),
      join(rawDir, "index.m3u8")], { stdio: "pipe", timeout: 180000 });
  }
  const lines = readFileSync(join(rawDir, "index.m3u8"), "utf8").split("\n");
  const out = [];
  for (const entry of lines) {
    const entryLine = entry.trim();
    if (entryLine.startsWith("#EXT-X-MAP")) {
      out.push(entryLine, `#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=${ivOf(h)}`);
      continue;
    }
    if (entryLine.startsWith("#") || !entryLine) { out.push(entry); continue; }
    const encPath = join(rawDir, `${entryLine}.enc`);
    if (!existsSync(encPath)) {
      const cipher = createCipheriv("aes-128-cbc", KEY, Buffer.from(ivOf(h).slice(2), "hex"));
      writeFileSync(encPath, Buffer.concat([cipher.update(readFileSync(join(rawDir, entryLine))), cipher.final()]));
    }
    out.push(`${entryLine}.enc`);
  }
  return out.join("\n");
};
const variantLists = new Map(VARIANTS.map((v) => [v.h, build(v)]));
const MASTER = `#EXTM3U\n#EXT-X-VERSION:7\n${VARIANTS.map((v) => `#EXT-X-STREAM-INF:BANDWIDTH=${v.h === 360 ? 400000 : 1200000},RESOLUTION=${Math.round(v.h * 16 / 9)}x${v.h}\nv${v.h}.m3u8`).join("\n")}\n`;

/* ── 2. 代理模拟器（照 media.rs 的缓存与改写；时延照 ep-preheat） ───── */
const LATENCY = { manifest: 250, map: 250, key: 200, segment: 600 };
const abs = (base, uri) => { try { return new URL(uri, base).toString(); } catch { return uri; } };
const LOCAL = "http://hg.localhost";
const enc = (u) => encodeURIComponent(u);
const P = { pl: new Map(), seg: new Map() };
const rewritePlaylist = (text, base) => text.split("\n").map((line) => {
  const t = line.trim();
  if (!t) return line;
  if (t.startsWith("#")) {
    if (/URI="/.test(t)) return t.replace(/URI="([^"]+)"/g, (_m, uri) => `URI="${LOCAL}/seg?u=${enc(abs(base, uri))}"`);
    return t;
  }
  return `${LOCAL}/seg?u=${enc(abs(base, t))}`;
}).join("\n");
const cdn = (u) => {
  const m = /^https:\/\/cdn\.fixture\.invalid\/e(\d+)\/(.+)$/.exec(u);
  if (!m) return null;
  const [, , file] = m;
  if (file === "master.m3u8") return { kind: "playlist", text: MASTER };
  if (file === "key.bin") return { kind: "key", bytes: KEY };
  const mv = /^v(\d+)\.m3u8$/.exec(file);
  if (mv) return { kind: "playlist", text: variantLists.get(Number(mv[1])) };
  const mi = /^init(\d+)\.mp4$/.exec(file);
  if (mi) return { kind: "map", bytes: readFileSync(join(media, `raw${mi[1]}x${DUR}`, `init${mi[1]}.mp4`)) };
  const ms = /^s(\d+)-(\d+)\.m4s\.enc$/.exec(file);
  if (ms) return { kind: "segment", bytes: readFileSync(join(media, `raw${ms[1]}x${DUR}`, `s${ms[1]}-${ms[2]}.m4s.enc`)) };
  return null;
};
const delayed = (ms) => new Promise((r) => setTimeout(r, ms));
const serveProxy = async (u) => {
  const upstream = cdn(u);
  if (!upstream) return null;
  if (upstream.kind === "playlist") {
    if (P.pl.has(u)) return { type: "application/vnd.apple.mpegurl", text: P.pl.get(u) };
    await delayed(LATENCY.manifest);
    const text = rewritePlaylist(upstream.text, u);
    P.pl.set(u, text);
    return { type: "application/vnd.apple.mpegurl", text };
  }
  if (P.seg.has(u)) return { type: "application/octet-stream", bytes: P.seg.get(u) };
  await delayed(upstream.kind === "segment" ? LATENCY.segment : upstream.kind === "map" ? LATENCY.map : LATENCY.key);
  P.seg.set(u, upstream.bytes);
  return { type: "application/octet-stream", bytes: upstream.bytes };
};

/* ── 3. 页面注入：setInterval 计数（含创建栈） + 转圈计数 ─────────── */
const initScript = () => {
  const stats = { intervals: [], ms: () => performance.now() };
  /* 先挂上去：后面任何一句抛异常都不能让探针本身消失（第一次跑就栽在这）
     —— addInitScript 在 documentElement 还没建好时执行，observe(document.documentElement) 会抛。 */
  window.__timerStat = stats;
  const table = new Map();
  const realSet = window.setInterval.bind(window);
  const realClear = window.clearInterval.bind(window);
  const stackTop = () => {
    const frames = (new Error().stack || "").split("\n").slice(3, 9)
      .map((s) => s.trim().replace(/^at\s+/, ""))
      .filter((s) => s && !s.includes("initScript"));
    return frames.slice(0, 3).join(" ← ") || "?";
  };
  window.setInterval = function (fn, ms, ...rest) {
    const rec = { ms: Number(ms) || 0, ticks: [], stack: stackTop(), startedAt: performance.now(), endedAt: 0 };
    const wrapped = typeof fn === "function"
      ? function (...a) { rec.ticks.push(performance.now()); return fn.apply(this, a); }
      : fn;
    const id = realSet(wrapped, ms, ...rest);
    rec.id = id;
    stats.intervals.push(rec);
    table.set(id, rec);
    return id;
  };
  window.clearInterval = function (id) {
    const rec = table.get(id);
    if (rec && !rec.endedAt) rec.endedAt = performance.now();
    table.delete(id);
    return realClear(id);
  };
  /* 转圈（.spinner）出现次数：只在 DOM 里新增该元素时记一次 */
  stats.spinners = 0;
  new MutationObserver((records) => {
    for (const r of records) {
      for (const node of r.addedNodes) {
        if (node.nodeType !== 1) continue;
        const el = node;
        if (el.matches?.(".spinner") || el.querySelector?.(".spinner")) stats.spinners += 1;
      }
    }
  }).observe(document, { childList: true, subtree: true });
};

/* ── 4. 跑一台 ─────────────────────────────────────────────────── */
const summary = { tag, root, seconds: SECONDS, windows: {}, spinnerTotal: null, errors: [] };
let vite, browser;
const markT = async (page, name) => page.evaluate((n) => ({ name: n, t: performance.now() }), name);

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, args: ["--autoplay-policy=no-user-gesture-required", "--no-sandbox"] });
  const context = await browser.newContext({
    viewport: { width: 360, height: 640 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true,
    userAgent: "Mozilla/5.0 (Linux; Android 11; MI 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/87.0.4280.141 Mobile Safari/537.36",
  });
  await context.addInitScript(() => { localStorage.setItem("hguox_app_v1", JSON.stringify({ favs: [], history: [], postHistory: [] })); });
  await context.addInitScript(initScript);
  const handler = async (route) => {
    const url = new URL(route.request().url());
    const hit = await serveProxy(url.searchParams.get("u") || "");
    if (!hit) return route.fulfill({ status: 404, headers: { "cache-control": "no-store" }, body: "no fixture" });
    return route.fulfill({ status: 200, headers: { "cache-control": "no-store", "access-control-allow-origin": "*", "content-type": hit.type }, body: hit.text !== undefined ? hit.text : hit.bytes });
  };
  await context.route("**/hls?*", handler);
  await context.route("**/seg?*", handler);

  const page = await context.newPage();
  page.on("pageerror", (e) => summary.errors.push(e.message));
  await page.goto(`${origin}tests/ep-preheat.html?eps=4&delay=200&start=1`, { waitUntil: "domcontentloaded" });
  await page.waitForSelector(".player-root", { timeout: 20000 });
  const boot = await page.evaluate(() => window.__p.waitPlaying(30000));
  assert.ok(boot.ok, `首集没起播：${JSON.stringify(boot)}`);
  console.log(`[${tag}] 起播 ok：${boot.t}ms dur=${boot.dur}s`);

  const play = async () => page.evaluate(() => window.__p.resume());
  const pause = async () => page.evaluate(() => window.__p.pause());
  const hidden = async (h) => page.evaluate((v) => window.__p.setHidden(v), h);
  const spinners = async () => page.evaluate(() => window.__timerStat.spinners);

  /* 顺序有讲究：先「播放」→ 再「后台（仍在播）」→ 最后「暂停」。
     暂停放在最后，是因为 EpisodePlayer 的 activity 层会坚持「用户按了暂停就是暂停」，
     之后直接对元素 play() 会被它再按回去（smoke 跑出来就撞了这个），
     而「暂停」这一步只需要暂停，不需要恢复。 */
  const p0 = await markT(page, "play.start");
  const spinnerAtBoot = await spinners();
  await page.waitForTimeout(SECONDS * 1000);
  const p1 = await markT(page, "play.end");
  const statePlay = await page.evaluate(() => window.__p.state());

  /* ② 切后台 60s：**还在播**，只是页面不可见（document.hidden 由夹具改判据 + 派发 visibilitychange） */
  await hidden(true);
  await page.waitForTimeout(500);
  const hiddenState = await page.evaluate(() => window.__p.state());
  const h0 = await markT(page, "hidden.start");
  await page.waitForTimeout(SECONDS * 1000);
  const h1 = await markT(page, "hidden.end");
  const stateHidden = await page.evaluate(() => window.__p.state());
  await hidden(false);
  await page.waitForTimeout(1000);

  /* ③ 暂停 60s */
  await pause();
  await page.waitForTimeout(1000);
  const a0 = await markT(page, "pause.start");
  await page.waitForTimeout(SECONDS * 1000);
  const a1 = await markT(page, "pause.end");
  const statePaused = await page.evaluate(() => window.__p.state());

  /* ④ 暂停 → 恢复：证明「停表」没把续播弄死。用播放器自己的键盘开关（EpisodePlayer 的
     keydown 处理里 space 就是 videoRef.toggle()，与真机遥控器/键盘同一条路径）；
     直接对元素 play() 会被 activity 层按回去（冒烟时就撞了这个）。这一段在三个测量窗口之后，不影响计数。 */
  const toggle = async () => {
    await page.evaluate(() => {
      const target = document.querySelector(".player-root") || document.body;
      target.dispatchEvent(new KeyboardEvent("keydown", { key: " ", code: "Space", bubbles: true, cancelable: true }));
    });
    await page.waitForTimeout(600);
  };
  await toggle();
  let atResume = await page.evaluate(() => window.__p.state());
  if (atResume?.paused) {
    await toggle();
    atResume = await page.evaluate(() => window.__p.state());
  }
  const tResume = atResume?.t ?? 0;
  await page.waitForTimeout(3000);
  const afterResume = await page.evaluate(() => window.__p.state());
  const resume = {
    at: atResume,
    after: afterResume,
    advanced: Number(((afterResume?.t ?? 0) - tResume).toFixed(2)),
    ok: !!(afterResume && !afterResume.paused && ((afterResume.t ?? 0) - tResume) > 0.5),
  };

  const dump = await page.evaluate(() => ({
    intervals: window.__timerStat.intervals.map((r) => ({ ms: r.ms, stack: r.stack, ticks: r.ticks, startedAt: r.startedAt, endedAt: r.endedAt })),
    spinners: window.__timerStat.spinners,
  }));

  const tally = (from, to) => {
    const per = new Map();
    let total = 0;
    for (const rec of dump.intervals) {
      const inWindow = rec.ticks.filter((t) => t >= from && t <= to).length;
      if (!inWindow) continue;
      total += inWindow;
      const key = `${rec.ms}ms｜${rec.stack}`;
      per.set(key, (per.get(key) || 0) + inWindow);
    }
    const rows = [...per.entries()].map(([k, n]) => ({ loop: k, count: n, perMin: n })).sort((a, b) => b.count - a.count);
    return { total, perMin: Math.round((total / SECONDS) * 60), rows };
  };

  summary.windows.play = { ...tally(p0.t, p1.t), from: Math.round(p0.t), to: Math.round(p1.t) };
  summary.windows.pause = { ...tally(a0.t, a1.t), from: Math.round(a0.t), to: Math.round(a1.t) };
  summary.windows.hidden = { ...tally(h0.t, h1.t), from: Math.round(h0.t), to: Math.round(h1.t) };
  summary.spinnerTotal = dump.spinners;
  summary.spinnerAtBoot = spinnerAtBoot;
  summary.resume = resume;
  summary.state = { play: statePlay, hiddenStart: hiddenState, hidden: stateHidden, paused: statePaused };

  writeFileSync(join(output, "report.json"), JSON.stringify(summary, null, 2));
  writeFileSync(join(output, "intervals.json"), JSON.stringify(dump.intervals.map((r) => ({ ...r, ticks: r.ticks.length })), null, 2));

  for (const [name, label] of [["play", "正常播放"], ["pause", "暂停"], ["hidden", "切后台"]]) {
    const w = summary.windows[name];
    console.log(`\n[${tag}] ${label} ${SECONDS}s → 回调 ${w.total} 次（${w.perMin} 次/分）`);
    for (const row of w.rows.slice(0, 8)) console.log(`        ${String(row.count).padStart(5)} 次  ${row.loop}`);
  }
  console.log(`\n[${tag}] 转圈出现 ${dump.spinners} 次（起播阶段 ${spinnerAtBoot} 次）；状态 ${JSON.stringify({ play: statePlay, hidden: stateHidden, paused: statePaused })}`);
  console.log(`[${tag}] 暂停后恢复：${JSON.stringify({ paused: resume.at?.paused, t: resume.at?.t, advanced: resume.advanced, ok: resume.ok })}`);
  console.log(`[${tag}] 报告：${join(output, "report.json")}`);
  assert.deepEqual(summary.errors, [], `页面报错：${JSON.stringify(summary.errors)}`);
} finally {
  if (browser) await browser.close();
  if (vite) await vite.close();
}
