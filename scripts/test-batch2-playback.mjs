// 3.2.0 第二批（播放侧）验收台：转圈次数 / seek 不中止首片 / 暂停→恢复 / 弱网起播。
//
// 用法：node scripts/test-batch2-playback.mjs [--root <worktree>] [--tag before|after] [--cases spinner,seek,pause,weak]
//
// 改前 = `fix/v320-upstream-batch1`（f1ed02e0），改后 = `fix/v320-upstream-batch2`；
// 两棵树跑同一支脚本、同一套夹具、同一份片源，差异只可能来自产品代码。
//
// 台子与 tests/ep-preheat.* 同源：真 EpisodePlayer / 真 VideoSurface、真 hls.js、真 VP9 fMP4 解码，
// 媒体由本脚本的「代理模拟器」应答（缓存语义照 media.rs 的 PL_CACHE / SEG_CACHE）。
// 新增的只有三样埋点：
//   ① XHR/fetch 埋点（分段请求的开始 / 中止 / 结束）；
//   ② 16ms 状态采样（`.spinner` 在不在、paused / readyState / seeking）——「转圈先灭再亮」看这个；
//   ③ requestVideoFrameCallback 帧时刻表——「首帧」以真的一帧被 presented 为准。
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
const CASES = argOf("cases", "spinner,seek,pause,weak").split(",").map((s) => s.trim()).filter(Boolean);
const output = join(root, "test-results", "batch2", tag);
mkdirSync(output, { recursive: true });

/* ── 1. 片源：90s / 双码率 / VP9 fMP4 / AES-128（与 ep-preheat 同一套生成方式） ── */
/* --media：片源目录（两棵树共用一个，省一次 ffmpeg 编码；默认放 root 下） */
const media = resolve(argOf("media", join(root, "test-results", "batch2", "_media")));
mkdirSync(media, { recursive: true });
const KEY = Buffer.from("0123456789abcdef", "utf8");
const VARIANTS = [{ h: 360, bitrate: "300k" }, { h: 720, bitrate: "900k" }];
const DUR = Number(argOf("duration", "150"));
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
      join(rawDir, "index.m3u8")], { stdio: "pipe", timeout: 300000 });
  }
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
const variantLists = new Map(VARIANTS.map((v) => [v.h, build(v)]));
const MASTER = `#EXTM3U\n#EXT-X-VERSION:7\n${VARIANTS.map((v) => `#EXT-X-STREAM-INF:BANDWIDTH=${v.h === 360 ? 400000 : 1200000},RESOLUTION=${Math.round(v.h * 16 / 9)}x${v.h}\nv${v.h}.m3u8`).join("\n")}\n`;

/* ── 2. 代理模拟器（照 media.rs：按 u= 做键、no-store；时延只为把首帧窗口拉开） ── */
const LATENCY = { manifest: 250, map: 250, key: 200, segment: 600 };
let THROTTLE_BPS = 0;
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
  const file = m[2];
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
/** 清代理缓存：每个用例都从「冷 CDN」起跑，否则上一轮的时延全被缓存吃掉，量不到起播窗口 */
const resetProxyCache = () => { P.pl.clear(); P.seg.clear(); };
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
  const base = upstream.kind === "segment" ? LATENCY.segment : upstream.kind === "map" ? LATENCY.map : LATENCY.key;
  /* 弱网：按字节数折算固定时延（500kbps ≈ 62.5KB/s），只为把「起播要多久」拉开 */
  const throttleMs = THROTTLE_BPS > 0 ? Math.round((upstream.bytes.length * 8) / THROTTLE_BPS * 1000) : 0;
  await delayed(base + throttleMs);
  P.seg.set(u, upstream.bytes);
  return { type: "application/octet-stream", bytes: upstream.bytes };
};

/* ── 3. 页面埋点：XHR/fetch + 16ms 状态采样 + 帧时刻表 ───────────────── */
const initScript = () => {
  const rec = { t0: performance.now(), net: [], states: [], frames: [] };
  window.__rec = rec;
  const now = () => performance.now() - rec.t0;
  const isMedia = (u) => typeof u === "string" && /\/(hls|seg)\?/.test(u);
  /* --- XHR（hls.js 默认 loader） --- */
  const XO = XMLHttpRequest.prototype.open;
  const XS = XMLHttpRequest.prototype.send;
  const XA = XMLHttpRequest.prototype.abort;
  XMLHttpRequest.prototype.open = function (method, url, ...rest) {
    if (isMedia(url)) this.__hg = { url: String(url), sent: 0, aborted: 0, done: 0, aborts: 0 };
    return XO.call(this, method, url, ...rest);
  };
  XMLHttpRequest.prototype.send = function (...a) {
    if (this.__hg) {
      const r = this.__hg;
      r.sent = now();
      rec.net.push(r);
      this.addEventListener("loadend", () => { r.done = now(); });
      this.addEventListener("error", () => { r.done = now(); });
    }
    return XS.apply(this, a);
  };
  XMLHttpRequest.prototype.abort = function (...a) {
    if (this.__hg) { this.__hg.aborted = now(); this.__hg.aborts += 1; }
    return XA.apply(this, a);
  };
  /* --- fetch（playlist loader / 预热） --- */
  const realFetch = window.fetch;
  window.fetch = function (input, init) {
    const url = typeof input === "string" ? input : (input && input.url) || "";
    if (!isMedia(url)) return realFetch.call(this, input, init);
    const r = { url, sent: now(), aborted: 0, done: 0, aborts: 0 };
    rec.net.push(r);
    const p = realFetch.call(this, input, init);
    p.then(() => { r.done = now(); }).catch((e) => {
      r.done = now();
      if (e && (e.name === "AbortError" || String(e).includes("abort"))) { r.aborted = now(); r.aborts += 1; }
    });
    return p;
  };
  /* --- 媒体事件时间线（capture 到 document：video 元素是后挂的，只能这么收） --- */
  rec.events = [];
  for (const k of ["play", "playing", "waiting", "stalled", "seeking", "seeked", "loadeddata", "canplay", "pause", "ended"]) {
    document.addEventListener(k, () => rec.events.push({ t: now(), k }), true);
  }
  /* --- 转圈显隐：`.spinner` 节点的挂载/卸载（「先灭再亮」看的是这个，不是「在不在 DOM」） --- */
  rec.spins = [];
  try {
    const touch = (n) => n.nodeType === 1 && (n.classList?.contains("spinner") || n.querySelector?.(".spinner"));
    new MutationObserver((muts) => {
      for (const m of muts) {
        for (const n of m.addedNodes) if (touch(n)) rec.spins.push({ t: now(), k: "add" });
        for (const n of m.removedNodes) if (touch(n)) rec.spins.push({ t: now(), k: "remove" });
      }
    }).observe(document, { childList: true, subtree: true });
  } catch { /* ignore */ }
  /* --- 16ms 状态采样：转圈在不在 + 元素状态 --- */
  const sample = () => {
    const sp = !!document.querySelector(".spinner");
    const v = document.querySelector("video");
    const s = { t: now(), sp, paused: v ? v.paused : null, rs: v ? v.readyState : -1, sk: v ? v.seeking : false };
    const last = rec.states[rec.states.length - 1];
    if (!last || last.sp !== s.sp || last.paused !== s.paused || last.rs !== s.rs || last.sk !== s.sk) rec.states.push(s);
    requestAnimationFrame(sample);
  };
  requestAnimationFrame(sample);
  /* --- 真 presented 的帧 --- */
  const watch = () => {
    const v = document.querySelector("video");
    if (!v) return setTimeout(watch, 50);
    const cb = () => { rec.frames.push(now()); v.requestVideoFrameCallback(cb); };
    if (v.requestVideoFrameCallback) v.requestVideoFrameCallback(cb);
  };
  watch();
};

/* ── 4. 跑 ───────────────────────────────────────────────────────── */
const summary = { tag, root, cases: {}, errors: [] };
let vite, browser;
const ctxState = async (page) => page.evaluate(() => ({
  rec: {
    net: window.__rec.net.map((r) => ({ url: r.url.slice(0, 120), sent: Math.round(r.sent), done: Math.round(r.done), aborts: r.aborts })),
    states: window.__rec.states.map((s) => ({ ...s, t: Math.round(s.t) })),
    spins: (window.__rec.spins || []).map((s) => ({ t: Math.round(s.t), k: s.k })),
    events: (window.__rec.events || []).map((s) => ({ t: Math.round(s.t), k: s.k })),
    frames: window.__rec.frames.map((t) => Math.round(t)),
  },
}));

/** 一次「起播/切集」的转圈账：窗口 [t0, t1]，t1 = 新一集第一帧 presented。
 *  「转圈次数」= `.spinner` 节点被挂上 DOM 的次数（用户看到的那一圈）；
 *  「先灭再亮」= 首帧之前就出现 remove（用户先看到黑/白底，再看到第二圈）。 */
const spinnerWindow = (rec, t0, t1) => {
  const spins = rec.spins || [];
  const events = rec.events || [];
  const inWin = spins.filter((s) => s.t >= t0 - 100 && s.t <= t1 + 30);
  const adds = inWin.filter((s) => s.k === "add");
  const removes = inWin.filter((s) => s.k === "remove");
  const removesBeforeFrame = removes.filter((s) => s.t < t1);
  const evWin = events.filter((e) => e.t >= t0 && e.t <= t1 + 30);
  return {
    spinnerAdds: adds.length,
    spinnerRemoves: removes.length,
    removesBeforeFrame: removesBeforeFrame.length,
    addAtMs: adds.map((s) => Math.round(s.t - t0)),
    removeAtMs: removes.map((s) => Math.round(s.t - t0)),
    waiting: evWin.filter((e) => e.k === "waiting").length,
    play: evWin.filter((e) => e.k === "play").length,
    playing: evWin.filter((e) => e.k === "playing").length,
    frameMs: Math.round(t1 - t0),
    prematureClear: removesBeforeFrame.length > 0,
  };
};

const segRequestsBetween = (net, from, to) => net.filter((r) => /\/seg\?/.test(r.url) && r.sent >= from && r.sent <= to).length;
const abortsBetween = (net, from, to) => net.filter((r) => r.aborts > 0 && r.sent >= from && r.sent <= to).length;

try {
  vite = await createServer({ root, server: { host: "127.0.0.1", port: 0, strictPort: false }, logLevel: "error" });
  await vite.listen();
  const origin = vite.resolvedUrls.local[0];
  browser = await chromium.launch({ headless: true, args: ["--autoplay-policy=no-user-gesture-required", "--no-sandbox"] });

  const newContext = async () => {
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
    return context;
  };

  const bootPlayer = async (page, query) => {
    await page.goto(`${origin}tests/ep-preheat.html?${query}`, { waitUntil: "domcontentloaded" });
    await page.waitForSelector(".player-root", { timeout: 20000 });
    const boot = await page.evaluate(() => window.__p.waitPlaying(30000));
    assert.ok(boot.ok, `首集没起播：${JSON.stringify(boot)}`);
    return boot;
  };

  /* ① 转圈：4 次「进集 → 起播」（每次都是冷 CDN、全新页面）。
   *    为什么不做按钮切集：`下一集` 只在控制条展开时可点，夹具里控制条会自动隐藏，
   *    量到的是「按钮找不到」而不是产品行为；起播这一条路径完全一样（都是 MANIFEST_PARSED
   *    之后 activity.play() → onPlay/onWaiting/onPlaying 这套），次数比按钮稳定。 */
  if (CASES.includes("spinner")) {
    const context = await newContext();
    const runs = [];
    for (let ep = 1; ep <= 4; ep += 1) {
      resetProxyCache();
      const page = await context.newPage();
      page.on("pageerror", (e) => summary.errors.push(`spinner:${e.message}`));
      await page.goto(`${origin}tests/ep-preheat.html?eps=6&delay=200&start=${ep}`, { waitUntil: "domcontentloaded" });
      await page.waitForSelector(".player-root", { timeout: 20000 });
      await page.waitForFunction(() => window.__rec && window.__rec.frames.length > 0, null, { timeout: 40000 });
      await page.waitForTimeout(900);
      const dump = await ctxState(page);
      const firstFrame = dump.rec.frames[0];
      const win = spinnerWindow(dump.rec, 0, firstFrame);
      runs.push({ ep, firstFrameMs: Math.round(firstFrame), ...win, raw: { spins: dump.rec.spins, events: dump.rec.events } });
      await page.close();
    }
    summary.cases.spinner = {
      runs: runs.map(({ raw, ...r }) => r),
      raw: runs[0].raw,
      total: {
        starts: runs.length,
        spinnerAddsPerStart: runs.map((r) => r.spinnerAdds),
        removesBeforeFrame: runs.filter((r) => r.prematureClear).length,
        waitingPerStart: runs.map((r) => r.waiting),
        frameMs: runs.map((r) => r.frameMs),
      },
    };
    console.log(`[${tag}] ① 转圈：`, JSON.stringify(summary.cases.spinner.total));
    console.log(`[${tag}]   runs=`, JSON.stringify(summary.cases.spinner.runs));
    await context.close();
  }

  /* ② seek 不中止首片：首片在途 + 立刻 seek 到首片覆盖范围内 */
  if (CASES.includes("seek")) {
    const context = await newContext();
    const page = await context.newPage();
    page.on("pageerror", (e) => summary.errors.push(`seek:${e.message}`));
    const results = [];
    for (let i = 0; i < 3; i += 1) {
      resetProxyCache();
      await page.goto(`${origin}tests/batch2-surface.html?ep=${i + 1}`, { waitUntil: "domcontentloaded" });
      await page.waitForFunction(() => window.__surface && window.__surface.ready(), null, { timeout: 15000 });
      const inflight = await page.evaluate(() => window.__surface.waitFirstFragInFlight(20000));
      assert.ok(inflight.ok, "首片一直没开始下载");
      const seekAt = await page.evaluate(() => {
        const t0 = performance.now();
        const st = window.__surface.seek(0.2, "fixture_seek");
        return { t0rel: t0 - window.__rec.t0, state: st };
      });
      /* 等这一次 seek 之后的第一帧（帧时刻表是 rec 时钟） */
      const frame = await page.evaluate(async (t0rel) => {
        const started = performance.now();
        for (;;) {
          const f = window.__rec.frames.find((t) => t > t0rel);
          if (f) return Math.round(f - t0rel);
          if (performance.now() - started > 20000) return null;
          await new Promise((r) => setTimeout(r, 5));
        }
      }, seekAt.t0rel);
      await page.waitForTimeout(500);
      const dump = await ctxState(page);
      results.push({
        run: i + 1,
        fragInFlightAtMs: inflight.ms,
        seekTo: 0.2,
        abortsAfterSeek: abortsBetween(dump.rec.net, seekAt.t0rel, seekAt.t0rel + 1500),
        segRequests: segRequestsBetween(dump.rec.net, seekAt.t0rel, seekAt.t0rel + 1500),
        frameAfterSeekMs: frame,
        net: dump.rec.net.filter((r) => /s\d+-\d+\.m4s\.enc/.test(decodeURIComponent(r.url))).slice(0, 12),
        calls: await page.evaluate(() => window.__surface.calls()),
      });
    }
    summary.cases.seek = {
      runs: results,
      abortsPerRun: results.map((r) => r.abortsAfterSeek),
      frameMs: results.map((r) => r.frameAfterSeekMs),
    };
    console.log(`[${tag}] ② seek：中止次数=`, JSON.stringify(results.map((r) => r.abortsAfterSeek)), "首帧=", JSON.stringify(results.map((r) => r.frameAfterSeekMs)));
    await context.close();
  }

  /* ③ 暂停 → 恢复：5 / 7 / 15s 三档，暂停窗口内分段请求数 + 恢复首帧延迟 */
  if (CASES.includes("pause")) {
    const context = await newContext();
    const page = await context.newPage();
    page.on("pageerror", (e) => summary.errors.push(`pause:${e.message}`));
    resetProxyCache();
    await bootPlayer(page, "eps=6&delay=200&start=1");
    await page.waitForTimeout(9000); // 缓冲攒满（18s 档）
    const rows = [];
    for (const secs of [5, 7, 15]) {
      const t0 = await page.evaluate(() => { const t = performance.now(); window.__p.pause(); return t - window.__rec.t0; });
      await page.waitForTimeout(secs * 1000 + 1500);
      const tResume = await page.evaluate(() => {
        const t = performance.now();
        const target = document.querySelector(".player-root") || document.body;
        target.dispatchEvent(new KeyboardEvent("keydown", { key: " ", code: "Space", bubbles: true, cancelable: true }));
        return t - window.__rec.t0;
      });
      const frame = await page.evaluate(async (t0) => {
        const started = performance.now();
        for (;;) {
          const f = window.__rec.frames.find((t) => t > t0);
          if (f) return Math.round(f - t0);
          if (performance.now() - started > 15000) return null;
          await new Promise((r) => setTimeout(r, 5));
        }
      }, tResume);
      await page.waitForTimeout(1500);
      const dump = await ctxState(page);
      const state = await page.evaluate(() => window.__p.state());
      const pauseWin = { from: t0, to: tResume };
      const afterPause = dump.rec.states.filter((s) => s.t >= t0 && s.t <= tResume);
      const spinnerDuringPause = afterPause.some((s) => s.sp);
      const frameGap = (() => {
        const inWin = dump.rec.frames.filter((t) => t >= tResume && t <= tResume + 2500);
        let gap = 0; let prev = tResume;
        for (const t of inWin) { gap = Math.max(gap, t - prev); prev = t; }
        return Math.round(gap);
      })();
      rows.push({
        pauseSeconds: secs,
        paused: state?.paused,
        segDuringPause: segRequestsBetween(dump.rec.net, pauseWin.from, pauseWin.to),
        spinnerDuringPause,
        resumeFrameMs: frame,
        maxFrameGapMs: frameGap,
        tAfterResume: state?.t,
      });
      if (state?.paused) {
        /* 恢复没成功就别继续叠：先把状态摆回播放 */
        await page.evaluate(() => { window.__p.resume(); });
        await page.waitForTimeout(800);
      }
    }
    summary.cases.pause = { rows };
    console.log(`[${tag}] ③ 暂停：`, JSON.stringify(rows));
    await context.close();
  }

  /* ④ 弱网 500kbps：起播（导航 → 首帧）3 次，冷 CDN。
   *    同样不走「下一集」按钮（控制条会自己隐藏，量到的是夹具问题）；起播路径一致。 */
  if (CASES.includes("weak")) {
    THROTTLE_BPS = 500_000;
    const context = await newContext();
    const runs = [];
    for (let ep = 1; ep <= 3; ep += 1) {
      resetProxyCache();
      const page = await context.newPage();
      page.on("pageerror", (e) => summary.errors.push(`weak:${e.message}`));
      await page.goto(`${origin}tests/ep-preheat.html?eps=6&delay=200&start=${ep}`, { waitUntil: "domcontentloaded" });
      await page.waitForSelector(".player-root", { timeout: 30000 });
      const ok = await page.waitForFunction(() => window.__rec && window.__rec.frames.length > 0, null, { timeout: 90000 }).then(() => true).catch(() => false);
      const dump = await ctxState(page);
      runs.push({ ep, bootFromNavMs: ok && dump.rec.frames[0] ? Math.round(dump.rec.frames[0]) : null, ok });
      await page.close();
    }
    const vals = runs.map((r) => r.bootFromNavMs).filter((v) => typeof v === "number");
    summary.cases.weak = {
      throttleBps: THROTTLE_BPS,
      runs,
      medianBootMs: vals.length ? vals.sort((a, b) => a - b)[Math.floor(vals.length / 2)] : null,
    };
    console.log(`[${tag}] ④ 弱网：`, JSON.stringify(summary.cases.weak));
    await context.close();
  }
} catch (e) {
  summary.errors.push(String(e && e.stack ? e.stack : e));
} finally {
  try { await browser?.close(); } catch { /* ignore */ }
  try { await vite?.close(); } catch { /* ignore */ }
  writeFileSync(join(output, "batch2.json"), JSON.stringify(summary, null, 2));
  console.log(`\n[${tag}] 结果写入 ${join(output, "batch2.json")}`);
  if (summary.errors.length) {
    console.log(`[${tag}] 错误：`);
    for (const e of summary.errors) console.log("  " + String(e).split("\n").slice(0, 4).join("\n  "));
    process.exitCode = 1;
  }
}
