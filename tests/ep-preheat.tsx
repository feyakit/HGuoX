/**
 * 下一集预热取证台（3.1.4 组 E）。
 *
 * 真 EpisodePlayer + 真 store + 真 CSS + 真 hls.js + 真解码（VP9 fMP4，带 AES-128 key），
 * 只替换三样东西：
 *   ① Tauri IPC（`api_play` 人为 800ms，地址每个 episode 唯一，和真实 CDN 一样每次变）；
 *   ② 媒体代理（`/hls` `/seg`）—— 由脚本侧的「代理模拟器」应答，缓存语义照 `media.rs`
 *      的 `PL_CACHE` / `SEG_CACHE`（同样按 `u=` 参数做键、同样 no-store 不给浏览器缓存），
 *      清单改写也照 `rewrite_playlist` 做（分片 / key / MAP 都改写成 `/seg?u=`）；
 *   ③ 上游 CDN 的时延（清单一段、首片 600ms），只有这个数字是人为的。
 *
 * 量的是「用户点下一集 → 新一集第一帧画到屏幕上」：用 `requestVideoFrameCallback`
 * （真的有一次 frame presented 才回调），不是打桩事件。
 *
 * 参数：
 *   ?eps=6      总集数
 *   ?delay=800  api_play 时延
 *   ?start=1    起播集数
 */
import React from "react";
import { createRoot } from "react-dom/client";
import EpisodePlayer from "../src/features/playback/EpisodePlayer";
import { AppProvider } from "../src/shared/model/store";
import { ToastHost } from "../src/shared/ui/ui";
import "../src/index.css";

const q = new URLSearchParams(location.search);
const EPS = Math.max(2, Number(q.get("eps") || 6));
const DELAY = Math.max(0, Number(q.get("delay") || 800));
const START = Math.max(1, Number(q.get("start") || 1));
const CUR_ID = 991;
const IDS = [CUR_ID];

type PlayCall = { t: number; ep: number };
const playCalls: PlayCall[] = [];
const logs: string[] = [];

const streamOf = (ep: number) => `https://cdn.fixture.invalid/e${ep}/master.m3u8`;

const detail = () => ({
  id: CUR_ID, title: "预热取证剧集", cover: "", tags: [], score: 0,
  episode_count: EPS, total_episodes: EPS, is_finished: 1, is_original: 0, is_hot: 0,
  like_count: 0, comment_count: 0, collect_count: 0, description: "",
  episodes: Array.from({ length: EPS }, (_, i) => ({ ep_num: i + 1, title: `第${i + 1}集`, duration: 60, status: 1 })),
  author: { id: 1, name: "取证作者" },
  counts: { like: 0, collect: 0, comment: 0, hot: 0 },
});

const invoke = (cmd: string, args: Record<string, unknown> = {}) => {
  if (cmd === "debug_log") {
    const msg = String(args.msg ?? "");
    if (msg) logs.push(msg);
    if (logs.length > 600) logs.shift();
    return Promise.resolve();
  }
  if (cmd === "app_boot") return Promise.resolve({ user: { id: 7, nickname: "取证" }, logged_in: true, base: "https://hg.localhost" });
  if (cmd === "playback_log_write" || cmd === "net_log") return Promise.resolve();
  if (cmd === "playback_log_status") return Promise.resolve({ enabled: false, path: null, error: null });
  if (cmd === "api_video") return Promise.resolve({ ...detail(), id: Number(args.id ?? CUR_ID) });
  if (cmd === "api_play") {
    const id = Number(args.id ?? CUR_ID);
    const ep = Number(args.ep ?? 1);
    return new Promise((resolve) => setTimeout(() => {
      playCalls.push({ t: Math.round(performance.now()), ep });
      resolve({ id, ep_num: ep, duration: 60, title: "预热取证剧集", video_url: "", streams: { main: streamOf(ep) } });
    }, DELAY));
  }
  if (cmd === "api_like" || cmd === "api_follow" || cmd === "api_collect") return Promise.resolve({ ok: true });
  if (cmd === "api_related") return Promise.resolve({ items: [] });
  if (cmd === "api_feed") return Promise.resolve({ items: [], pagination: { page: 1, pages: 0 } });
  if (cmd === "line_state") return Promise.resolve({ base: "https://hg.localhost", fixed: [{ url: "https://hg.localhost" }] });
  if (cmd === "line_mirrors") return Promise.resolve({ items: [] });
  if (cmd === "set_orientation") return Promise.resolve();
  return Promise.resolve(null);
};

Object.assign(window, { __TAURI_INTERNALS__: { invoke } });

const videoEl = () => document.querySelector("video") as HTMLVideoElement | null;
const epNow = () => {
  const btn = document.querySelector("[data-hg-control=\"episodes-entry\"]") as HTMLElement | null;
  return btn ? (btn.textContent || "").trim() : null;
};
const byLabelPrefix = (p: string) => [...document.querySelectorAll(".player-root button")]
  .find(b => (b.getAttribute("aria-label") || "").startsWith(p)) as HTMLButtonElement | undefined;

const raf = (cb: FrameRequestCallback) => window.requestAnimationFrame(cb);

/** 点「下一集」并按「新一集真的画出一帧」计时（requestVideoFrameCallback）。 */
const switchNext = async (): Promise<{ tSrc: number; tFrame: number }> => {
  const v = videoEl();
  if (!v) throw new Error("没有 video");
  const before = v.currentSrc || v.src || "";
  const t0 = performance.now();
  const btn = byLabelPrefix("下一集") || byLabelPrefix("下集");
  if (!btn) throw new Error(`找不到下一集按钮：${JSON.stringify([...document.querySelectorAll(".player-root button")].map(b => b.getAttribute("aria-label")))}`);
  btn.click();
  /* 1) 等 <video> 换源（hls.js 重新 attach 会换 blob: 地址） */
  const tSrc = await new Promise<number>((resolve, reject) => {
    const deadline = performance.now() + 20000;
    const tick = () => {
      const el = videoEl();
      const now = (el?.currentSrc || el?.src || "");
      if (el && now && now !== before) return resolve(performance.now() - t0);
      if (performance.now() > deadline) return reject(new Error("等换源超时"));
      setTimeout(tick, 4);
    };
    tick();
  });
  /* 2) 等新一集真的 present 一帧 */
  const tFrame = await new Promise<number>((resolve, reject) => {
    const el = videoEl();
    if (!el) return reject(new Error("没有 video"));
    const deadline = performance.now() + 20000;
    const withRvfc = el as HTMLVideoElement & { requestVideoFrameCallback?: (cb: () => void) => number };
    if (withRvfc.requestVideoFrameCallback) {
      const id = withRvfc.requestVideoFrameCallback(() => resolve(performance.now() - t0));
      setTimeout(() => { if (performance.now() > deadline) { try { el.cancelVideoFrameCallback?.(id); } catch { /* ignore */ } reject(new Error("等首帧超时")); } }, 20000);
    } else {
      const onPlaying = () => { if (el.currentTime > 0) { el.removeEventListener("timeupdate", onPlaying); resolve(performance.now() - t0); } };
      el.addEventListener("timeupdate", onPlaying);
    }
  });
  return { tSrc: Math.round(tSrc), tFrame: Math.round(tFrame) };
};

const waitPlaying = async (timeout = 20000) => {
  const started = performance.now();
  for (;;) {
    const v = videoEl();
    if (v && v.readyState >= 2 && v.videoWidth > 0 && !v.paused && v.currentTime > 0.1) {
      return { ok: true, t: Math.round(performance.now() - started), vw: v.videoWidth, dur: Number(v.duration.toFixed(1)) };
    }
    if (performance.now() - started > timeout) return { ok: false, state: stateOf() };
    await new Promise(r => setTimeout(r, 25));
  }
};

const stateOf = () => {
  const v = videoEl();
  return v ? {
    ep: epNow(), t: Number(v.currentTime.toFixed(2)), dur: Number((v.duration || 0).toFixed(2)),
    readyState: v.readyState, paused: v.paused, vw: v.videoWidth, src: (v.currentSrc || "").slice(0, 60),
    err: v.error ? v.error.code : null,
  } : null;
};

/** 主线程帧间隔采样（headless 下 rAF 仍是 60Hz 节拍；>32ms 记一次卡顿） */
const sampleFrames = (ms: number) => new Promise<{ n: number; p50: number; p95: number; max: number; jank: number }>((resolve) => {
  const deltas: number[] = [];
  let last = performance.now();
  const end = last + ms;
  const loop = (now: number) => {
    deltas.push(now - last); last = now;
    if (now < end) raf(loop);
    else {
      const sorted = [...deltas].sort((a, b) => a - b);
      const at = (p: number) => Math.round(sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))] * 10) / 10;
      resolve({ n: deltas.length, p50: at(0.5), p95: at(0.95), max: Math.round(Math.max(...deltas) * 10) / 10, jank: deltas.filter(d => d > 32).length });
    }
  };
  raf(loop);
});

Object.assign(window, {
  __p: {
    state: stateOf,
    waitPlaying,
    plays: () => playCalls.map(c => ({ t: c.t, ep: c.ep })),
    perEp: () => playCalls.reduce<Record<string, number>>((m, c) => { m[String(c.ep)] = (m[String(c.ep)] || 0) + 1; return m; }, {}),
    logs: () => logs.slice(),
    /** 跳到片尾前 back 秒（模拟「快播完了」），返回真实 currentTime */
    seekNearEnd: (back = 16) => {
      const v = videoEl();
      if (!v) return null;
      v.currentTime = Math.max(0, (v.duration || 60) - back);
      return { t: Number(v.currentTime.toFixed(2)), dur: Number((v.duration || 0).toFixed(2)) };
    },
    next: switchNext,
    frames: sampleFrames,
    showControls: () => {
      const stage = document.querySelector("[data-mobile-hold-target]") as HTMLElement | null;
      stage?.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, clientX: 180, clientY: 300, pointerId: 1, isPrimary: true }));
      stage?.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, clientX: 180, clientY: 300, pointerId: 1, isPrimary: true }));
    },
    hasNext: () => !!byLabelPrefix("下一集") || !!byLabelPrefix("下集"),
    /* 门控取证用 */
    pause: () => { const v = videoEl(); v?.pause(); return v?.paused; },
    resume: () => { videoEl()?.play().catch(() => {}); return true; },
    setHidden: (hidden: boolean) => {
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => (hidden ? "hidden" : "visible") });
      Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
      document.dispatchEvent(new Event("visibilitychange"));
      return document.visibilityState;
    },
    preheatLogs: () => logs.filter((l) => l.startsWith("[preheat]")),
    toastCount: () => document.querySelectorAll(".a-toast").length,
    bodyText: () => (document.body.innerText || "").replace(/\s+/g, " ").slice(-200),
  },
});

function Page() {
  return (
    <AppProvider>
      <div style={{ position: "relative", width: "100%", height: "100%", background: "#000" }}>
        <EpisodePlayer
          videoIds={IDS} startIndex={0} title="预热取证剧集" mode="context"
          kind="video" active bottomInset={0} startEp={START}
          onBack={() => { /* noop */ }}
        />
      </div>
      <ToastHost />
    </AppProvider>
  );
}

createRoot(document.querySelector("#root")!).render(<Page />);
