/**
 * 「正在播放」轻量信号（3.1.1）。
 *
 * 只回答一个问题：**用户此刻是不是在看片**（有活跃播放会话，且真的在放）。
 * `autoLine.ts` 用它决定「线路全部不可用」要不要打扰用户 —— 正在播的时候探活失败
 * 只可能是「API 域名这条链路」的事，跟正在播的媒体 CDN 不是一条链路，
 * 弹出来纯属噪音（3.1.0 用户真机截图：画面在动、toast 在弹）。
 *
 * 为什么不用「DOM 里有没有 <video>」：播放页卸载动画、抖音模式预挂的下一条、
 * 结束卡的预览片都会留下 video 元素，判据会一直是真。这里看的是元素自己的状态：
 * `!paused && !ended`，而且要求宿主页面是 active（被上层页面盖住时播放器自己会 pause）。
 *
 * 维护方只有一处：`VideoSurface`（全应用真正的播放宿主，播/停事件都由它派发）。
 */
import { useEffect, type RefObject } from "react";

type Session = { playing: boolean };

const sessions = new Set<Session>();

/** 有没有任何一个播放会话在放（正在看片） */
export function isPlaybackActive(): boolean {
  for (const session of sessions) if (session.playing) return true;
  return false;
}

/** 播放器挂一次即可：把 <video> 的播/停折成会话状态；卸载即摘掉，不留残影。 */
export function usePlaybackSignal(videoRef: RefObject<HTMLVideoElement | null>, active: boolean): void {
  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    const session: Session = { playing: false };
    sessions.add(session);
    const sync = () => {
      session.playing = active && !video.paused && !video.ended;
    };
    /* play/playing 起，pause/ended/emptied 落；waiting（缓冲）不动状态 ——
       卡一下不该让提示突然变得「该弹了」。 */
    const events = ["play", "playing", "pause", "ended", "emptied"] as const;
    for (const name of events) video.addEventListener(name, sync);
    sync();
    return () => {
      for (const name of events) video.removeEventListener(name, sync);
      sessions.delete(session);
    };
  }, [videoRef, active]);
}
