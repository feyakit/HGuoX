import { useEffect, useRef, type RefObject } from "react";
import { platform } from "../../shared/api/api";
import "../../styles/ambient-glow.css";

// Android WebView skips the full-screen 44px CSS blur pass and relies on GPU bilinear
// upscaling of an 8x5 sample grid at 4 Hz to avoid Skia tile corruption over <video> (#240).
const ANDROID_GLOW = platform === "android";
const SAMPLE_WIDTH = ANDROID_GLOW ? 8 : 32;
const SAMPLE_HEIGHT = ANDROID_GLOW ? 5 : 18;
const SAMPLE_INTERVAL_MS = ANDROID_GLOW ? 250 : 90;

type VideoFrameCallback = (now: number, metadata: unknown) => void;
type FrameVideo = HTMLVideoElement & {
  requestVideoFrameCallback?: (callback: VideoFrameCallback) => number;
  cancelVideoFrameCallback?: (handle: number) => void;
};

/** 从当前画面采样的低分辨率色晕（微光效果，上游 PR #192）。 */
export default function AmbientGlow({ videoRef, active }: {
  videoRef: RefObject<HTMLVideoElement | null>;
  active: boolean;
}) {
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    if (!active) return;
    const video = videoRef.current as FrameVideo | null;
    const canvas = canvasRef.current;
    if (!video || !canvas) return;

    const context = canvas.getContext("2d", { alpha: false });
    if (!context) return;

    let disposed = false;
    let frameHandle = 0;
    let fallbackTimer = 0;
    let lastDraw = 0;
    let drawn = 0;

    const stopFallback = () => {
      if (fallbackTimer) {
        window.clearInterval(fallbackTimer);
        fallbackTimer = 0;
      }
    };

    const draw = (force = false) => {
      if (disposed || document.hidden || video.readyState < 2 || !video.videoWidth || !video.videoHeight) return;
      /* 暂停/播完时画面不再变化：继续按 4Hz 回读视频纹理只会白烧 GPU 和电。
         由 seeked/loadeddata 触发的强制采样仍然执行，暂停时拖进度条色晕会跟着更新。 */
      if (!force && (video.paused || video.ended)) return;
      const now = performance.now();
      if (!force && now - lastDraw < SAMPLE_INTERVAL_MS) return;
      lastDraw = now;
      try {
        context.drawImage(video, 0, 0, SAMPLE_WIDTH, SAMPLE_HEIGHT);
        drawn += 1;
        /* 只在首帧写一次 dataset：每帧写属性会唤醒挂在 body 上的 MutationObserver
           （弹层背景同步），把渲染开销从 canvas 放大到整页。 */
        if (drawn === 1) canvas.dataset.frames = "1";
      } catch {
        /* 跨域污染的源采不了样：直接停掉采样，播放器照常可用 */
        disposed = true;
        stopFallback();
      }
    };

    const hasRvfc = typeof video.requestVideoFrameCallback === "function";

    /* rVFC 自己只在有新帧时回调，没有定时器可管；没有 rVFC 的 WebView 才用 interval，
       并且必须跟着 play/pause/ended/visibilitychange 启停。 */
    const syncFallback = () => {
      if (disposed || hasRvfc) return;
      if (document.hidden || video.paused || video.ended) {
        stopFallback();
      } else if (!fallbackTimer) {
        fallbackTimer = window.setInterval(() => draw(), SAMPLE_INTERVAL_MS);
      }
    };

    const schedule = () => {
      if (disposed || !hasRvfc) return;
      frameHandle = video.requestVideoFrameCallback!(() => {
        draw();
        schedule();
      });
    };

    const drawNow = () => {
      draw(true);
      syncFallback();
    };
    const onVisibility = () => {
      if (!document.hidden) draw(true);
      syncFallback();
    };

    video.addEventListener("loadeddata", drawNow);
    video.addEventListener("play", syncFallback);
    video.addEventListener("playing", drawNow);
    video.addEventListener("pause", syncFallback);
    video.addEventListener("ended", syncFallback);
    video.addEventListener("seeked", drawNow);
    document.addEventListener("visibilitychange", onVisibility);
    draw(true);
    schedule();
    syncFallback();

    return () => {
      disposed = true;
      if (frameHandle && video.cancelVideoFrameCallback) video.cancelVideoFrameCallback(frameHandle);
      stopFallback();
      video.removeEventListener("loadeddata", drawNow);
      video.removeEventListener("play", syncFallback);
      video.removeEventListener("playing", drawNow);
      video.removeEventListener("pause", syncFallback);
      video.removeEventListener("ended", syncFallback);
      video.removeEventListener("seeked", drawNow);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [active, videoRef]);

  return (
    <div className="hg-ambient-glow" data-ambient-glow="on" aria-hidden="true">
      <canvas ref={canvasRef} width={SAMPLE_WIDTH} height={SAMPLE_HEIGHT} className="hg-ambient-glow-canvas" />
    </div>
  );
}
