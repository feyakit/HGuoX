/**
 * 3.2.0 第二批 · seek 守卫取证台（A5 #594）。
 *
 * 只挂 `VideoSurface` 一个组件（真 hls.js、真解码、真媒体代理改写），把 `VideoHandle`
 * 暴露成 `window.__surface`，这样才能在「首片还在途」的那一瞬间走**播放器自己的** seek()
 * 路径（与 EpisodePlayer 的 `videoRef.current?.seek(t, source)` 是同一条），而不是直接改
 * `<video>.currentTime` 绕开守卫。
 *
 * 判据：
 *   · 分段请求有没有被取消 —— 页面侧 XHR/fetch 埋点记 `abort()`（harness 的 initScript）；
 *   · 首帧何时出来 —— `requestVideoFrameCallback`；
 *   · 守卫有没有生效 —— 这里只暴露状态，结论由 harness 对照两棵树算。
 */
import React, { useEffect, useRef } from "react";
import { createRoot } from "react-dom/client";
import VideoSurface, { type VideoHandle } from "../src/features/playback/VideoSurface";
import { AppProvider } from "../src/shared/model/store";
import { ToastHost } from "../src/shared/ui/ui";
import "../src/index.css";

const q = new URLSearchParams(location.search);
const EP = Math.max(1, Number(q.get("ep") || 1));
const SRC = `https://cdn.fixture.invalid/e${EP}/master.m3u8`;

const calls = { playing: 0, waiting: 0, pause: 0, ended: 0, error: 0 };
const t0 = performance.now();
const marks: { t: number; k: string; v?: unknown }[] = [];
const mark = (k: string, v?: unknown) => marks.push({ t: Math.round(performance.now() - t0), k, v });

const invoke = (cmd: string, args: Record<string, unknown> = {}) => {
  if (cmd === "debug_log") return Promise.resolve();
  if (cmd === "app_boot") return Promise.resolve({ user: { id: 7, nickname: "取证" }, logged_in: true, base: "https://hg.localhost" });
  if (cmd === "playback_log_write" || cmd === "net_log") return Promise.resolve();
  if (cmd === "playback_log_status") return Promise.resolve({ enabled: false, path: null, error: null });
  if (cmd === "line_state") return Promise.resolve({ base: "https://hg.localhost", fixed: [{ url: "https://hg.localhost" }] });
  if (cmd === "line_mirrors") return Promise.resolve({ items: [] });
  if (cmd === "api_related") return Promise.resolve({ items: [] });
  if (cmd === "api_like" || cmd === "api_follow" || cmd === "api_collect") return Promise.resolve({ ok: true });
  void args;
  return Promise.resolve(null);
};
Object.assign(window, { __TAURI_INTERNALS__: { invoke } });

const videoEl = () => document.querySelector("video") as HTMLVideoElement | null;

const stateOf = () => {
  const v = videoEl();
  if (!v) return null;
  const ahead = (() => {
    const b = v.buffered;
    for (let i = 0; i < b.length; i += 1) {
      if (v.currentTime >= b.start(i) - 0.5 && v.currentTime <= b.end(i) + 0.5) return Number((b.end(i) - v.currentTime).toFixed(2));
    }
    return 0;
  })();
  return {
    t: Number(v.currentTime.toFixed(2)), dur: Number((v.duration || 0).toFixed(2)),
    readyState: v.readyState, paused: v.paused, seeking: v.seeking, ahead,
    src: (v.currentSrc || "").slice(0, 48), err: v.error ? v.error.code : null,
  };
};

/** 等到第一片真的**开始下载**（harness 的埋点里出现 sent），再返回。 */
const waitFirstFragInFlight = async (timeout = 15000) => {
  const started = performance.now();
  for (;;) {
    const log = (window as unknown as { __rec?: { net?: { url: string; sent: number }[] } }).__rec?.net || [];
    /* 只认**首个媒体分片**（s<档>-0.m4s.enc）：init/key/清单都比它早，不是「首片在途」 */
    const first = log.find((r) => /s\d+-0\.m4s\.enc/.test(decodeURIComponent(r.url)) && r.sent > 0);
    if (first) return { ok: true, ms: Math.round(performance.now() - started), url: first.url.slice(0, 80) };
    if (performance.now() - started > timeout) return { ok: false };
    await new Promise((r) => setTimeout(r, 5));
  }
};

let handleRef: React.RefObject<VideoHandle | null> | null = null;

function Page() {
  const ref = useRef<VideoHandle | null>(null);
  useEffect(() => { handleRef = ref; mark("mounted"); }, []);
  return (
    <AppProvider>
      <div style={{ position: "relative", width: "100%", height: "100%", background: "#000" }}>
        <VideoSurface
          ref={ref}
          src={SRC}
          autoPlay
          active
          muted
          onPlaying={() => { calls.playing += 1; mark("onPlaying"); }}
          onWaiting={() => { calls.waiting += 1; mark("onWaiting"); }}
          onPause={() => { calls.pause += 1; mark("onPause"); }}
          onEnded={() => { calls.ended += 1; mark("onEnded"); }}
          onError={(m) => { calls.error += 1; mark("onError", m); }}
        />
      </div>
      <ToastHost />
    </AppProvider>
  );
}

Object.assign(window, {
  __surface: {
    seek: (t: number, source = "fixture") => {
      mark("seek.call", { t, source });
      handleRef?.current?.seek(t, source);
      return stateOf();
    },
    state: stateOf,
    calls: () => ({ ...calls }),
    marks: () => marks.slice(),
    waitFirstFragInFlight,
    ready: () => !!handleRef?.current,
    seekable: () => handleRef?.current?.el() !== null && handleRef?.current !== null,
  },
});

createRoot(document.querySelector("#root")!).render(<Page />);
