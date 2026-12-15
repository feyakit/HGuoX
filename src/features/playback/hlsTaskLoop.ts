/**
 * hls.js 内部 TaskLoop（GapController / StreamController / SubtitleStreamController）的显式调速与停表。
 *
 * 为什么要有这个文件：hls.js 一旦 attachMedia / startLoad，这三个控制器就各自挂上
 * 100ms / 100ms / 500ms 的自循环，**暂停、播完、页面切后台都不停**。实测（scripts/test-timer-wakeups.mjs）
 * 暂停与后台仍有 1,380 次/分回调 —— 全是空转的唤醒，换来的只有耗电。
 *
 * 上游 #556 / #601 的做法就是由应用层接管这三个循环（我们树里没有这一层）：
 *   · 暂停 / 播完 / 页面隐藏 / 被上层页压住 → 三个循环全停；
 *   · 平稳播放（readyState>=3、单段缓冲、前探 >= 4s）→ gap 降到 500ms；
 *   · 起播、seek、缓冲不足 → 保持 100ms，避免转圈重现。
 *
 * 只调 TaskLoop 的公开方法（hasInterval / setInterval / clearInterval / clearNextTick），
 * 全是 hls.js 1.6.x 的稳定 API；控制器拿不到就静默跳过 —— 升版最坏退化成「今天的行为」，
 * 不会把播放弄坏。hls.js 的 setInterval 在已有定时器时返回 false（不重建），所以调速要
 * 先 clearInterval 再 setInterval。
 */
import type Hls from "hls.js";

export const GAP_TICK_MS = 100;
export const GAP_STEADY_TICK_MS = 500;
export const GAP_STEADY_BUFFER_SECS = 4;
export const STREAM_TICK_MS = 100;
export const SUBTITLE_TICK_MS = 500;

export interface HlsTaskLoopLike {
  hasInterval?: () => boolean;
  setInterval?: (millis: number) => boolean;
  clearInterval?: () => boolean;
  clearNextTick?: () => boolean;
}

interface HlsGapControllerLike extends HlsTaskLoopLike {
  media?: HTMLMediaElement | null;
}

const gapMs = new WeakMap<object, number>();
const streamMs = new WeakMap<object, number>();
const subtitleMs = new WeakMap<object, number>();

/**
 * 把一条 TaskLoop 调到 targetMs；targetMs <= 0 表示停表。
 *
 * `tracked` 记着「这条循环上次被我们设成了多少毫秒」—— hls.js 自己的 hasInterval()
 * 只能看出有没有定时器，看不出周期，所以周期得我们自己记。停表时把记账清掉，
 * 下次重新起表一律按调用方给的周期走，不继承旧值。
 */
export function setHlsTaskLoopInterval(
  ctrl: HlsTaskLoopLike,
  targetMs: number,
  tracked: WeakMap<object, number>,
  defaultRunningMs: number,
): void {
  if (!ctrl.setInterval || !ctrl.clearInterval) return;
  const running = ctrl.hasInterval ? ctrl.hasInterval() : false;
  if (targetMs <= 0) {
    if (!ctrl.hasInterval || running) ctrl.clearInterval();
    ctrl.clearNextTick?.();
    tracked.set(ctrl, 0);
    return;
  }
  const current = running ? (tracked.get(ctrl) ?? defaultRunningMs) : 0;
  if (!running || current !== targetMs) {
    if (running) ctrl.clearInterval();
    ctrl.setInterval(targetMs);
    tracked.set(ctrl, targetMs);
  }
}

function controller<T extends HlsTaskLoopLike>(hls: Hls | null, key: string): T | null {
  if (!hls || typeof hls !== "object") return null;
  const candidate = (hls as unknown as Record<string, unknown>)[key];
  if (!candidate || typeof candidate !== "object") return null;
  const ctrl = candidate as T;
  if (typeof ctrl.setInterval !== "function" || typeof ctrl.clearInterval !== "function") return null;
  return ctrl;
}

export const getHlsGapController = (hls: Hls | null) => controller<HlsGapControllerLike>(hls, "gapController");
export const getHlsStreamController = (hls: Hls | null) => controller<HlsTaskLoopLike>(hls, "streamController");
/* hls.js 1.6.19 里这个字段名是拼错的 `subtititleStreamController`（三个 ti，dist/hls.mjs:35805/35873）。
   两种拼法都试，免得升版后被改名/改回来就静默失效。 */
export const getHlsSubtitleStreamController = (hls: Hls | null) => controller<HlsTaskLoopLike>(hls, "subtitleStreamController")
  ?? controller<HlsTaskLoopLike>(hls, "subtititleStreamController");

/** video 元素当前播放位置还能往前放多少秒（取包含 currentTime 的那一段的 end - currentTime） */
export function bufferedAheadSeconds(v: HTMLVideoElement | null | undefined): number {
  if (!v) return 0;
  const ranges = v.buffered;
  for (let i = 0; i < ranges.length; i += 1) {
    if (ranges.start(i) - 0.5 <= v.currentTime && ranges.end(i) > v.currentTime) return ranges.end(i) - v.currentTime;
  }
  return 0;
}

export type HlsTaskLoopInput = {
  video: HTMLVideoElement | null | undefined;
  /** 暂停 / 播完 / 页面隐藏 / 被上层页压住：三个循环全停 */
  idle: boolean;
  /** 前台起播中（用户想播且尚未达到 HAVE_FUTURE_DATA）：忽略 video.play() 生效前的瞬时 paused=true */
  starting?: boolean;
};

/**
 * 按当前播放状态给三个 TaskLoop 定周期。幂等：同一状态下反复调用不会重建定时器。
 *
 * 只看 video 元素（不看 React 状态）：调用点可以是 play/pause/ended/visibilitychange/
 * FRAG_BUFFERED 任何一个，谁先到都对结果一致。
 */
export function syncHlsTaskLoops(hls: Hls | null, { video, idle, starting = false }: HlsTaskLoopInput): void {
  if (!hls) return;
  const gap = getHlsGapController(hls);
  const stream = getHlsStreamController(hls);
  const subtitle = getHlsSubtitleStreamController(hls);
  const paused = !!video?.paused && !starting;
  const stopped = idle || !video || video.ended || paused || (typeof document !== "undefined" && document.hidden);

  try {
    if (gap) {
      const steady = !stopped
        && video!.readyState >= 3
        && !video!.seeking
        && video!.buffered.length === 1
        && bufferedAheadSeconds(video) >= GAP_STEADY_BUFFER_SECS;
      setHlsTaskLoopInterval(gap, stopped ? 0 : (steady ? GAP_STEADY_TICK_MS : GAP_TICK_MS), gapMs, GAP_TICK_MS);
    }
    if (stream) {
      // loadingEnabled 为 false 时 hls 自己已经 stopLoad 了，别再替它起表
      setHlsTaskLoopInterval(stream, stopped || !hls.loadingEnabled ? 0 : STREAM_TICK_MS, streamMs, STREAM_TICK_MS);
    }
    if (subtitle) {
      const subtitleArmed = typeof (subtitle as { hasInterval?: () => boolean }).hasInterval === "function"
        ? subtitle.hasInterval!()
        : true;
      if (stopped) setHlsTaskLoopInterval(subtitle, 0, subtitleMs, SUBTITLE_TICK_MS);
      else if (subtitleArmed) setHlsTaskLoopInterval(subtitle, SUBTITLE_TICK_MS, subtitleMs, SUBTITLE_TICK_MS);
      // 没起过表（没有字幕轨）就不要替 hls 起：它自己会在选轨时 setInterval
    }
  } catch { /* 内部结构变了就放手，最坏回到 hls 的默认行为 */ }
}

/** hls 实例销毁前把记账清干净，避免 WeakMap 里留下已死的键（WeakMap 会自动回收，这里只是让「新实例同周期」不误判） */
export function forgetHlsTaskLoops(hls: Hls | null): void {
  const gap = getHlsGapController(hls);
  const stream = getHlsStreamController(hls);
  const subtitle = getHlsSubtitleStreamController(hls);
  if (gap) gapMs.delete(gap);
  if (stream) streamMs.delete(stream);
  if (subtitle) subtitleMs.delete(subtitle);
}
