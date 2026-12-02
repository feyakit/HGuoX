/**
 * 「线路全部不可用」提示（3.1.1）验收台：真 store + 真 autoLine + 真 ToastHost，只 mock Tauri IPC。
 *
 * 三个问题各验一次，全部走真实代码路径：
 *   ① 正在播放 + all-down ×3 → 一条都不弹（只写 `[line] all-down suppressed (playing)`）；
 *   ② 没在播 → 第 1 轮只记日志（streak=1），第 2 轮才弹；
 *   ③ 中间有一轮探活 ok → 连续计数清零，下一轮 all-down 又只算第 1 次。
 *
 * 「正在播放」不用打桩：这里用 canvas.captureStream() 喂一个真 <video>，再挂上
 * VideoSurface 用的同一个 `usePlaybackSignal`，让 video 自己的 play/pause 事件说话。
 * 注意：**不走 initAutoLine()** —— 巡检定时器会自己派事件，验收台只调 pickLine(force)，
 * 每一轮都是我们按下去的那一次。
 */
import { useEffect, useRef } from "react";
import { createRoot } from "react-dom/client";
import { AppProvider } from "../src/shared/model/store";
import { ToastHost } from "../src/shared/ui/ui";
import { pickLine } from "../src/shared/network/autoLine";
import { isPlaybackActive, usePlaybackSignal } from "../src/shared/model/playbackSignal";
import "../src/index.css";

const MAIN = "https://main.fixture.invalid";
const MIRROR = "https://mirror-one.fixture.invalid";

type Toasts = { text: string; cls: string; bottom: number };
type Fixture = {
  ready: boolean;
  autoMode: "offline" | "refused" | "ok";
  logs: string[];
  toasts: Toasts[];
  startPlayback: () => Promise<void>;
  stopPlayback: () => void;
  playing: () => boolean;
  videoPaused: () => boolean;
  pick: (reason?: string) => Promise<void>;
  clearLog: () => void;
};

const fixture: Fixture = {
  ready: false,
  autoMode: "offline",
  logs: [],
  toasts: [],
  startPlayback: async () => {},
  stopPlayback: () => {},
  playing: () => isPlaybackActive(),
  videoPaused: () => true,
  pick: async () => {},
  clearLog: () => { fixture.logs.length = 0; },
};

/* 每张 toast 节点只记一次（弹出时记，收掉不影响账本）。 */
const seen = new WeakSet<Node>();
const collect = () => {
  document.querySelectorAll('[role="status"] > *').forEach((node) => {
    if (seen.has(node)) return;
    seen.add(node);
    const el = node as HTMLElement;
    fixture.toasts.push({
      text: el.innerText.replace(/\s+/g, " ").trim(),
      cls: el.className,
      bottom: Math.round(el.getBoundingClientRect().bottom),
    });
  });
};
new MutationObserver(collect).observe(document.body, { childList: true, subtree: true });
setInterval(collect, 80);

const candidates = () => {
  if (fixture.autoMode === "refused") {
    /* 能连上（TCP/TLS 通了）但探活一个都没过：被拒 / 超时 */
    return [
      { tier: "main", url: MAIN, ok: false, reachable: true, ms: 5, status: 403 },
      { tier: "mirror", url: MIRROR, ok: false, reachable: true, ms: 3001, status: null },
    ];
  }
  if (fixture.autoMode === "ok") {
    return [{ tier: "mirror", url: MIRROR, ok: true, reachable: true, ms: 34, status: 200 }];
  }
  /* 一条都连不上 */
  return [
    { tier: "main", url: MAIN, ok: false, reachable: false, ms: 0, status: null },
    { tier: "mirror", url: MIRROR, ok: false, reachable: false, ms: 0, status: null },
  ];
};

Object.assign(window, {
  isTauri: true,
  lineDownFixture: fixture,
  __TAURI_INTERNALS__: {
    async invoke(command: string, args: Record<string, unknown> = {}) {
      if (command === "debug_log") { fixture.logs.push(String(args.msg ?? "")); return; }
      if (command === "playback_log_write" || command === "net_log") return;
      if (command === "playback_log_status") return { enabled: false, path: null, error: null };
      if (command === "app_boot") return { base: MAIN, user: null, strict_security: true };
      if (command === "proxy_state") return { mode: "system", url: "", effective: null, system_proxy: false, env_proxy: false };
      if (command === "line_state") return { base: MAIN, default: MAIN, fixed: [{ name: "固定线路 1", url: MAIN }] };
      if (command === "line_auto") {
        if (fixture.autoMode === "ok") {
          return {
            previous: MAIN, base: MIRROR, switched: true, cancelled: false,
            pick: { base: MIRROR, tier: "mirror", ms: 34, reason: "mirror-fallback", candidates: candidates() },
          };
        }
        return {
          previous: MAIN, base: MAIN, switched: false, cancelled: false,
          pick: { base: MAIN, tier: "none", ms: 0, reason: "all-down", candidates: candidates() },
        };
      }
      if (command === "line_set" || command === "line_set_auto") return args.url ?? MAIN;
      if (command === "line_cancel") return;
      return null;
    },
  },
});

function PlayingFixture() {
  const ref = useRef<HTMLVideoElement | null>(null);
  usePlaybackSignal(ref, true);
  useEffect(() => {
    const video = ref.current;
    if (!video) return;
    const canvas = document.createElement("canvas");
    canvas.width = 64; canvas.height = 36;
    const ctx = canvas.getContext("2d")!;
    ctx.fillStyle = "#123456";
    ctx.fillRect(0, 0, 64, 36);
    let tick = 0;
    const timer = window.setInterval(() => {
      tick = (tick + 23) % 360;
      ctx.fillStyle = `hsl(${tick} 80% 50%)`;
      ctx.fillRect(0, 0, 64, 36);
    }, 80);
    const stream = canvas.captureStream(12);
    fixture.startPlayback = async () => {
      video.muted = true;
      if (video.srcObject !== stream) video.srcObject = stream;
      await video.play();
    };
    fixture.stopPlayback = () => { video.pause(); };
    fixture.videoPaused = () => video.paused;
    return () => {
      window.clearInterval(timer);
      stream.getTracks().forEach((track) => track.stop());
      video.srcObject = null;
    };
  }, []);
  return (
    <video
      ref={ref}
      muted
      playsInline
      style={{ position: "fixed", left: -9999, top: 0, width: 64, height: 36 }}
    />
  );
}

fixture.pick = (reason = "fixture") => pickLine(reason, true);

createRoot(document.querySelector("#root")!).render(
  <AppProvider>
    <div className="p-4 text-[13px] text-dim">line-down-toast fixture</div>
    <PlayingFixture />
    <ToastHost />
  </AppProvider>,
);

/* store 的 boot 读完（strict_security 拿到）之后再放行，避免 toast 宿主的 effect 还没挂上 */
const waitReady = () => {
  if (document.querySelector('[role="status"]')) { fixture.ready = true; return; }
  window.setTimeout(waitReady, 30);
};
waitReady();
