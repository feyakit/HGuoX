import { useSyncExternalStore, type HTMLAttributes } from "react";
import { fmtTime } from "../../shared/api/api";
import type { PlaybackClock } from "./playbackClock";

/**
 * Only these small subscribers repaint on timeupdate, not the entire Feed.
 *
 * 进度必须只走合成层：3.1.2 之前条状用 `width: %`、位置点用 `left: %`，每次 timeupdate
 * 都改布局属性 → 整棵控制条 reflow + repaint（拖动/播放时最明显，低端机每 250ms 掉一帧）。
 * 现在条状是 `width:100% + scaleX(v)`、位置点是 `translate3d(v%,0,0)`，都只走 GPU 合成。
 */
export function PlaybackProgress({ clock, duration, preview, position = false, ...props }: HTMLAttributes<HTMLDivElement> & {
  clock: PlaybackClock; duration: number; preview: number | null; position?: boolean;
}) {
  const time = useSyncExternalStore(clock.subscribe, clock.getSnapshot, clock.getSnapshot);
  const scrubbing = preview !== null && preview !== undefined;
  const value = Math.max(0, Math.min(1, scrubbing ? preview : (duration > 0 ? time / duration : 0)));
  if (position) {
    /* 位置点放在 100% 宽的包裹层里平移：百分比才相对轨道，而不是相对 10px 的点本身。
       拖动中直接跟手（无过渡），播放中才补 .25s 线性过渡。 */
    return (
      <div
        className="absolute inset-0 pointer-events-none"
        style={{
          transform: `translate3d(${value * 100}%, 0, 0)`,
          transition: scrubbing ? "none" : "transform .25s linear",
        }}
      >
        <div {...props} style={{ ...props.style, left: 0 }} />
      </div>
    );
  }
  return (
    <div
      {...props}
      style={{ ...props.style, width: "100%", transformOrigin: "left center", transform: `scaleX(${value})` }}
    />
  );
}

export function PlaybackTime({ clock, ...props }: HTMLAttributes<HTMLSpanElement> & { clock: PlaybackClock }) {
  const time = useSyncExternalStore(clock.subscribe, clock.getSnapshot, clock.getSnapshot);
  return <span {...props}>{fmtTime(time)}</span>;
}
