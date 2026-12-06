import { useEffect, useRef, type RefObject } from "react";
import { createRoot } from "react-dom/client";
import AmbientGlow from "../src/features/playback/AmbientGlow";
import VideoSurface from "../src/features/playback/VideoSurface";
import "../src/index.css";

/*
 * 3.1.3 组 B 的探针：微光停采样。
 *
 * 三件事必须能单独看见：
 *   ① 暂停 / 播完 / 页面不可见时 drawImage 次数不再增长（旧实现是 4Hz 空转，一直回读视频纹理）；
 *   ② dataset.frames 只写一次（旧实现每帧写，会连锁唤醒挂在 body 上的 MutationObserver）；
 *   ③ fit="cover" 时压根不渲染 glow（没有黑边，色晕无处可铺）。
 *
 * 视频元素是「真实 <video> + 打桩属性」：采样尺寸与像素内容无关，本探针量的是 drawImage 次数。
 * 打桩必须在 AmbientGlow 挂载前完成（它在 effect 里一次性判定有没有 rVFC），
 * 所以先建元素、先打桩，再交给组件。
 */

type GlowProbe = {
  draws: () => number;
  framesAttr: () => string | null;
  setPaused: (paused: boolean) => void;
  setEnded: (ended: boolean) => void;
  fire: (event: string) => void;
  hide: (hidden: boolean) => void;
  debug: () => Record<string, unknown>;
};

Object.assign(window, {
  isTauri: true,
  __TAURI_INTERNALS__: {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    transformCallback() { return 0; },
    unregisterCallback() {},
    invoke() { return Promise.resolve(null); },
  },
});

/* 只拦截微光那张 canvas，别的 2d 上下文（页面里的其它东西）照常。 */
const realGetContext = HTMLCanvasElement.prototype.getContext;
let draws = 0;
HTMLCanvasElement.prototype.getContext = function patched(this: HTMLCanvasElement, ...args: unknown[]) {
  if (!this.classList.contains("hg-ambient-glow-canvas")) {
    return (realGetContext as (...rest: unknown[]) => unknown).apply(this, args);
  }
  return {
    filter: "none",
    drawImage() { draws += 1; },
  } as unknown as CanvasRenderingContext2D;
} as typeof HTMLCanvasElement.prototype.getContext;

const state = { paused: true, ended: false };
const video = document.createElement("video");
video.muted = true;
Object.defineProperty(video, "readyState", { configurable: true, get: () => 4 });
Object.defineProperty(video, "videoWidth", { configurable: true, get: () => 320 });
Object.defineProperty(video, "videoHeight", { configurable: true, get: () => 180 });
Object.defineProperty(video, "paused", { configurable: true, get: () => state.paused });
Object.defineProperty(video, "ended", { configurable: true, get: () => state.ended });
/* 老 WebView 没有 rVFC，走的就是 interval 分支——这条才是本次改动的主角 */
Object.defineProperty(video, "requestVideoFrameCallback", { configurable: true, value: undefined });
Object.defineProperty(video, "cancelVideoFrameCallback", { configurable: true, value: undefined });

const videoRef = { current: video } as RefObject<HTMLVideoElement | null>;

Object.assign(window, {
  glowProbe: {
    draws: () => draws,
    framesAttr: () => document.querySelector(".hg-ambient-glow-canvas")?.getAttribute("data-frames") ?? null,
    setPaused: (paused: boolean) => { state.paused = paused; },
    setEnded: (ended: boolean) => { state.ended = ended; },
    fire: (event: string) => { video.dispatchEvent(new Event(event)); },
    hide: (hidden: boolean) => {
      Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
      document.dispatchEvent(new Event("visibilitychange"));
    },
    debug: () => ({
      hasRvfc: typeof (video as unknown as { requestVideoFrameCallback?: unknown }).requestVideoFrameCallback,
      paused: video.paused, ended: video.ended, readyState: video.readyState, hidden: document.hidden, draws,
    }),
  } satisfies GlowProbe,
});

function Harness() {
  const hostRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    hostRef.current?.appendChild(video);
    video.style.width = "320px";
    video.style.height = "180px";
    video.style.background = "#123";
  }, []);
  return (
    <div>
      <div ref={hostRef} style={{ position: "relative", width: 320, height: 180, background: "#000" }}>
        <AmbientGlow videoRef={videoRef} active />
      </div>
      {/* cover 必须是「不渲染 glow」；contain 仍然渲染 */}
      <div data-surface="cover"><VideoSurface src="https://fixture.invalid/cover.m3u8" ambientGlow fit="cover" active autoPlay={false} muted /></div>
      <div data-surface="contain"><VideoSurface src="https://fixture.invalid/contain.m3u8" ambientGlow fit="contain" active autoPlay={false} muted /></div>
    </div>
  );
}

createRoot(document.querySelector("#root")!).render(<Harness />);
