// 片尾语义取证（A1 的行为面）：最后一集播完 → 出结束态、不误连播；非最后一集 → 正常连播。
//
// 用法：node scripts/test-end-semantics.mjs [--root <worktree>] [--tag before|after]
//
// 台子与 scripts/test-timer-wakeups.mjs / tests/ep-preheat.* 同一套（真 EpisodePlayer + 真 hls.js +
// 真 VP9 fMP4 解码，媒体由本脚本的代理模拟器应答）。差别只有两件事：
//   · 拖到片尾前 1.6s，等它自己越过「靠近片尾」判据（onTimeUpdate 那条兜底）；
//   · 断言用「集号有没有变」+「结束卡片 [data-hg-control=endcard] 有没有出现」+ 截图。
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
const output = join(root, "test-results", "end-semantics", tag);
mkdirSync(output, { recursive: true });

/* ── 片源（与 ep-preheat 共用缓存目录，已有就不重编） ─────────────── */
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
  const lines = readFileSync(join(rawDir, "index.m3u8"), "utf8").split("\n");
  const out = [];
  for (const entry of lines) {
    const t = entry.trim();
    if (t.startsWith("#EXT-X-MAP")) { out.push(t, `#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=${ivOf(h)}`); continue; }
    if (t.startsWith("#") || !t) { out.push(entry); continue; }
    const encPath = join(rawDir, `${t}.enc`);
    if (!existsSync(encPath)) {
      const cipher = createCipheriv("aes-128-cbc", KEY, Buffer.from(ivOf(h).slice(2), "hex"));
      writeFileSync(encPath, Buffer.concat([cipher.update(readFileSync(join(rawDir, t))), cipher.final()]));
    }
    out.push(`${t}.enc`);
  }
  return out.join("\n");
};
const variantLists = new Map(VARIANTS.map((v) => [v.h, build(v)]));
const MASTER = `#EXTM3U\n#EXT-X-VERSION:7\n${VARIANTS.map((v) => `#EXT-X-STREAM-INF:BANDWIDTH=${v.h === 360 ? 400000 : 1200000},RESOLUTION=${Math.round(v.h * 16 / 9)}x${v.h}\nv${v.h}.m3u8`).join("\n")}\n`;

const LATENCY = { manifest: 250, map: 250, key: 200, segment: 600 };
const abs = (base, uri) => { try { return new URL(uri, base).toString(); } catch { return uri; } };
const LOCAL = "http://hg.localhost";
const enc = (u) => encodeURIComponent(u);
const P = { pl: new Map(), seg: new Map() };
const rewritePlaylist = (text, base) => text.split("\n").map((line) => {
  const t = line.trim();
  if (!t) return line;
  if (t.startsWith("#")) return /URI="/.test(t) ? t.replace(/URI="([^"]+)"/g, (_m, uri) => `URI="${LOCAL}/seg?u=${enc(abs(base, uri))}"`) : t;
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
  if (mi) return { kind: "map", bytes: readFileSync(join(media, `raw${mi[1]}`, `init${mi[1]}.mp4`)) };
  const ms = /^s(\d+)-(\d+)\.m4s\.enc$/.exec(file);
  if (ms) return { kind: "segment", bytes: readFileSync(join(media, `raw${ms[1]}`, `s${ms[1]}-${ms[2]}.m4s.enc`)) };
  return null;
};
const delayed = (ms) => new Promise((r) => setTimeout(r, ms));
const serveProxy = async (u) => {
  const up = cdn(u);
  if (!up) return null;
  if (up.kind === "playlist") {
    if (P.pl.has(u)) return { type: "application/vnd.apple.mpegurl", text: P.pl.get(u) };
    await delayed(LATENCY.manifest);
    const text = rewritePlaylist(up.text, u);
    P.pl.set(u, text);
    return { type: "application/vnd.apple.mpegurl", text };
  }
  if (P.seg.has(u)) return { type: "application/octet-stream", bytes: P.seg.get(u) };
  await delayed(up.kind === "segment" ? LATENCY.segment : up.kind === "map" ? LATENCY.map : LATENCY.key);
  P.seg.set(u, up.bytes);
  return { type: "application/octet-stream", bytes: up.bytes };
};

/* ── 跑一台 ──────────────────────────────────────────────────────── */
const report = { tag, root, cases: [] };
let vite, browser;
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
  const handler = async (route) => {
    const hit = await serveProxy(new URL(route.request().url()).searchParams.get("u") || "");
    if (!hit) return route.fulfill({ status: 404, headers: { "cache-control": "no-store" }, body: "no fixture" });
    return route.fulfill({ status: 200, headers: { "cache-control": "no-store", "access-control-allow-origin": "*", "content-type": hit.type }, body: hit.text !== undefined ? hit.text : hit.bytes });
  };
  await context.route("**/hls?*", handler);
  await context.route("**/seg?*", handler);

  const errors = [];
  const run = async (name, { eps, start, waitMs, expect }) => {
    const page = await context.newPage();
    page.on("pageerror", (e) => errors.push(`${name}: ${e.message}`));
    await page.goto(`${origin}tests/ep-preheat.html?eps=${eps}&delay=200&start=${start}`, { waitUntil: "domcontentloaded" });
    await page.waitForSelector(".player-root", { timeout: 20000 });
    const boot = await page.evaluate(() => window.__p.waitPlaying(30000));
    assert.ok(boot.ok, `${name}: 没起播 ${JSON.stringify(boot)}`);
    const before = await page.evaluate(() => ({ ep: window.__p.state()?.ep, plays: window.__p.plays().length }));
    /* 拖到片尾前 1.6s：不直接 ended，让 onTimeUpdate 的「靠近片尾」兜底去判 */
    const seek = await page.evaluate(() => window.__p.seekNearEnd(1.6));
    await page.waitForTimeout(waitMs);
    const after = await page.evaluate(() => ({
      ep: window.__p.state()?.ep,
      plays: window.__p.plays().length,
      endcard: !!document.querySelector('[data-hg-control="endcard"]'),
      hasNext: window.__p.hasNext(),
      state: window.__p.state(),
    }));
    const shot = join(output, `${name}.png`);
    await page.screenshot({ path: shot });
    const row = { name, eps, start, seek, before, after, shot, expect };
    /* 断言只留产品语义：
       · 非最后一集 → 集号变了、且没弹结束卡（api_play 次数不作数：下一集地址是预热台子给的，
         走的是缓存的 play 结果，不会再多调一次 api_play）；
       · 最后一集 → 弹结束卡、没有新的 api_play（= 没自动连播）、画面停在片尾。 */
    const ok = expect === "advance"
      ? after.ep !== before.ep && !after.endcard
      : after.endcard && after.plays === before.plays && !!after.state && after.state.t >= (after.state.dur || 0) - 0.2;
    row.pass = ok;
    report.cases.push(row);
    console.log(`  ${ok ? "ok  " : "FAIL"} ${name}｜${before.ep} → ${after.ep}｜api_play ${before.plays}→${after.plays}｜结束卡片 ${after.endcard}｜截图 ${shot}`);
    await page.close();
    return row;
  };

  console.log(`\n[片尾语义] ${tag} —— ${root}`);
  await run("non-last-advances", { eps: 2, start: 1, waitMs: 5000, expect: "advance" });
  await run("last-episode-ends", { eps: 2, start: 2, waitMs: 5000, expect: "end" });
  writeFileSync(join(output, "report.json"), JSON.stringify(report, null, 2));
  assert.deepEqual(errors, [], `页面报错：${JSON.stringify(errors)}`);
  const bad = report.cases.filter((c) => !c.pass);
  assert.equal(bad.length, 0, `不通过的用例：${JSON.stringify(bad.map((b) => b.name))}`);
} finally {
  if (browser) await browser.close();
  if (vite) await vite.close();
}
console.log(`\n[片尾语义] ${tag} 全部通过。`);
