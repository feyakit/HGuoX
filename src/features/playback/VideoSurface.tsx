import { useCallback, useContext, useEffect, useLayoutEffect, useImperativeHandle, useRef, forwardRef, useState } from "react";
import Hls from "hls.js";
import AmbientGlow from "./AmbientGlow";
import { disposeBalanceVolume, setBalanceVolume, setElementVolume } from "./balanceVolume";
import { isMobile, platform } from "../../shared/api/api";
import { PageCoveredContext } from "../../shared/model/pageVisibility";
import { connectNativeMedia, playbackSource } from "./mediaTransport";
import { mediaErrorMessage } from "./mediaErrors";
import { mediaHost, mediaResource, usePlayerDiagnostics } from "../../shared/diagnostics/playbackDiagnostics";
import { observeHls } from "../../shared/diagnostics/hlsDiag";
import { usePlaybackActivity } from "./usePlaybackActivity";
import { usePlaybackSignal } from "../../shared/model/playbackSignal";
import { useProxyPlaybackRecovery } from "./useProxyPlaybackRecovery";
import { createHlsRecovery, type HlsRecovery } from "./hlsRecovery";
import { forgetHlsTaskLoops, syncHlsTaskLoops } from "./hlsTaskLoop";

/**
 * 片尾兜底判据（导出只为夹具单测，业务只有 onTimeUpdate 一个调用点）。
 *
 * 亚秒级伪时长会让「靠近片尾」在首帧就成立：WebKitGTK 在 metadata 到达前会把 duration
 * 缓存成 0，某些源还会先报 0.5s 左右；`currentTime > d - 0.3` 于是从第一帧就为真 →
 * 一开播即判「播完」，连跳好几集。上游 #583 的修法是要求真实时长 > 1s。
 */
export function nearEndReached(duration: number, currentTime: number): boolean {
  return Number.isFinite(duration) && duration > 1 && currentTime > duration - 0.3;
}

/* ── 3.2.0 第二批（A5 #594 / A6 #549 / #552）常量 ───────────────────────────
   全部照上游 a8d7c8ef / a41492f8 / db1ecd53 的取值，不改语义：
   · PAUSE_STOP_LOAD_GRACE_MS：暂停多久后停流（6s）
   · PAUSE_STOP_LOAD_MAX_MS：暂停的硬上限，缓冲没攒够也停（12s）
   · PAUSE_RESUME_BUFFER_SECS：停流前至少要留这么多秒能干播完（续播不黑的关键）
*/
const PAUSE_STOP_LOAD_GRACE_MS = 6000;
const PAUSE_STOP_LOAD_MAX_MS = 12000;
const PAUSE_RESUME_BUFFER_SECS = 6;
const SEEK_WAIT_PROGRESS_SECONDS = 0.05;

/**
 * 低内存设备（≤2GB）：缓冲按最小档，避免 MSE 前置缓冲把解码器内存顶穿。
 * `deviceMemory` 只有 Chromium 系有（安卓 WebView / iOS WKWebView 新版都有，缺省按 4GB 算）。
 */
const LOW_MEM_DEVICE = isMobile
  && (((typeof navigator !== "undefined" ? (navigator as Navigator & { deviceMemory?: number }).deviceMemory : undefined) ?? 4) <= 2);

/** 元素当前播放位置之后已经缓冲了多少秒（跨 buffer 段找 currentTime 所在的那段）。 */
function bufferedAheadSeconds(video: HTMLVideoElement): number {
  const ranges = video.buffered;
  if (!ranges || ranges.length === 0) return 0;
  const t = Number.isFinite(video.currentTime) ? video.currentTime : 0;
  for (let i = 0; i < ranges.length; i += 1) {
    const start = ranges.start(i);
    const end = ranges.end(i);
    if (t >= start - 0.5 && t <= end + 0.5) return Math.max(0, end - t);
  }
  return 0;
}

/**
 * 目标时间点是否已经缓冲好（上游 #594 的 `isTimeBuffered`）。
 * 末尾 0.1s 的容差是给「片尾最后一片被截短」用的：`buffered.end < duration` 但已经能播。
 */
function isTimeBuffered(video: HTMLVideoElement, target: number): boolean {
  const buffered = video.buffered;
  if (!buffered || buffered.length === 0) return false;
  const dur = Number.isFinite(video.duration) && video.duration > 0 ? video.duration : 0;
  for (let i = 0; i < buffered.length; i += 1) {
    const start = buffered.start(i);
    const end = buffered.end(i);
    if (target >= start - 0.1 && (target <= end - 0.1 || (dur > 0 && end >= dur - 0.5 && target <= end + 0.1))) return true;
  }
  return false;
}

/**
 * 目标时间点是否正被一个**在途**分片覆盖（上游 #594 的 `isInFlightFragCovering`）。
 * 起播后第一片还没落地时 seek 到 0 附近，如果这时 `startLoad()` 会把在途首片 abort 掉，
 * 等于白扔掉已经下了一半的字节（切成两条 206、首帧更慢）——这正是「seek 中止首片」。
 */
function isInFlightFragCovering(hls: Hls, target: number): boolean {
  const frag = hls.inFlightFragments?.main?.frag;
  if (!frag || !Number.isFinite(frag.start)) return false;
  const duration = Number.isFinite(frag.duration) ? frag.duration : 0;
  return target >= frag.start - 0.5 && target <= frag.start + duration + 0.5;
}

/** 暂停时「现在就停流」安不安全：手上还有 ≥6s 能干播完（或已经到片尾）。 */
function hasPauseResumeBuffer(video: HTMLVideoElement): boolean {
  if (video.ended) return true;
  const ahead = bufferedAheadSeconds(video);
  if (ahead >= PAUSE_RESUME_BUFFER_SECS) return true;
  const d = video.duration;
  if (Number.isFinite(d) && d > 0) {
    const remaining = Math.max(0, d - video.currentTime);
    if (remaining <= 0.5 || ahead >= Math.max(0, remaining - 0.5)) return true;
  }
  return false;
}

export type VideoHandle = {
  el: () => HTMLVideoElement | null;
  play: () => void;
  retry: () => void;
  pause: () => void;
  toggle: () => void;
  seek: (t: number, source?: string) => void;
  /** 结束态“重新看第 1 集”：当前这条片源倒回 0 并立刻起播（与手动 seek 是两条路） */
  rewind: () => void;
  trace: (event: string, data?: Record<string, unknown>) => void;
  rate: (r: number) => void;
  mute: (m: boolean) => void;
  volume: (v: number) => void;
};

type Props = {
  src: string;
  poster?: string;
  autoPlay?: boolean;
  active?: boolean;
  measurementKey?: string;
  diagnosticContext?: Record<string, unknown>;
  muted?: boolean;
  loop?: boolean;
  fit?: "contain" | "cover";
  /** 背景透明：letterbox 时让视频不要自己把整块舞台涂黑，下面的层才看得见 */
  transparentBg?: boolean;
  /** 微光效果：从当前画面采样色晕铺在黑边（上游 PR #192），需要可读的播放源 */
  ambientGlow?: boolean;
  /** 平衡音量（POC，默认关）：把音频接进 Web Audio 做响度归一，见 balanceVolume.ts */
  balanceVolume?: boolean;
  /** 换源后重新套用，避免切集时音量/倍速被浏览器重置 */
  volume?: number;
  rate?: number;
  onTime?: (t: number) => void;
  onDuration?: (d: number) => void;
  onSize?: (w: number, h: number, measurementKey: string) => boolean | void;
  onPlaying?: () => void;
  onPause?: () => void;
  onWaiting?: () => void;
  onSeekWaitResolved?: () => void;
  onEnded?: () => void;
  onError?: (msg: string, nativeErrorCode?: number) => void;
  onClick?: () => void;
  className?: string;
};

/** 只负责「播」：hls.js + video 元素，控制条由外层渲染。 */
const VideoSurface = forwardRef<VideoHandle, Props>(function VideoSurface(
  { src, poster, autoPlay = true, active = true, measurementKey = src, diagnosticContext = {}, muted = false, loop = false, fit = "contain", volume = 1, rate = 1,
    onTime, onDuration, onSize, onPlaying, onPause, onWaiting, onSeekWaitResolved, onEnded, onError, onClick, className = "", transparentBg = false, ambientGlow = false, balanceVolume = false },
  ref,
) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const latestSource = useRef(src); latestSource.current = src;
  const attachedSource = useRef<string | null>(null);
  const hlsRef = useRef<Hls | null>(null);
  const recoveryRef = useRef<HlsRecovery | null>(null);
  const nearEndFiredRef = useRef(false);
  const seekWaitRef = useRef<{ src: string; position: number | null; advanced: boolean } | null>(null);
  /** 由下面挂载 hls 的那个 effect 填：让 activity / 可见性变化能重新校准 hls 内部 TaskLoop */
  const syncTaskLoopsRef = useRef<() => void>(() => {});
  /** 后台停加载是「我们停的」才由我们恢复，避免替 hls 决定它的加载状态 */
  const hiddenStoppedRef = useRef(false);
  const reportedSizeRef = useRef({ key: "", w: 0, h: 0 });
  const measurementRef = useRef({ key: measurementKey, onSize });
  measurementRef.current = { key: measurementKey, onSize };
  const [ready, setReady] = useState(false);
  const pageCovered = useContext(PageCoveredContext);
  const [inPip, setInPip] = useState(false);
  const suspended = pageCovered && !inPip;
  const suspendedRef = useRef(suspended);
  suspendedRef.current = suspended;
  const { trace, requestSeek } = usePlayerDiagnostics(videoRef, hlsRef, { ...diagnosticContext, active, resource: mediaResource(src) });
  const activity = usePlaybackActivity(videoRef, hlsRef, { active, autoPlay, src, trace });
  const proxyRecovery = useProxyPlaybackRecovery(videoRef, src, activity, trace);
  /* 3.1.1：把「真的在放」这件事报给 playbackSignal，autoLine 靠它决定
     「线路全部不可用」要不要弹（正在播就只写日志）。 */
  usePlaybackSignal(videoRef, active);

  /* ── A6 #549：暂停 6s（最长 12s）后 hls.stopLoad()，暂停期间不再拉分片 ──────────
     改前只有「页面失活」会停流（usePlaybackActivity.ts:47），暂停时 loadingEnabled 仍为真，
     hls 会顺着 FRAG_LOADED 一节一节往下拖到缓冲上限（18s），暂停 1 分钟等于白拉半分钟流量。
     停流前先看手上还剩多少：`buffered.ahead >= 6s`（或已到片尾）才在 6s 时停，
     否则等到 12s 硬上限——这两个数字是「续播不黑」的全部依据。 */
  const activityRef = useRef(activity);
  activityRef.current = activity;
  const pauseStopTimerRef = useRef<number | undefined>(undefined);
  const pauseStopHardTimerRef = useRef<number | undefined>(undefined);
  const pauseStopGraceElapsedRef = useRef(false);
  const stoppedByPauseRef = useRef(false);

  const clearPauseStopTimers = useCallback(() => {
    if (pauseStopTimerRef.current !== undefined) { window.clearTimeout(pauseStopTimerRef.current); pauseStopTimerRef.current = undefined; }
    if (pauseStopHardTimerRef.current !== undefined) { window.clearTimeout(pauseStopHardTimerRef.current); pauseStopHardTimerRef.current = undefined; }
    pauseStopGraceElapsedRef.current = false;
  }, []);

  const maybeStopLoadForPause = useCallback((reason: string) => {
    const hls = hlsRef.current;
    const v = videoRef.current;
    if (
      !hls || !v
      || !hls.levels.length || !hls.loadingEnabled
      || !v.paused || v.seeking
      || suspendedRef.current
      || !activityRef.current.isActive()
    ) {
      clearPauseStopTimers();
      return;
    }
    clearPauseStopTimers();
    stoppedByPauseRef.current = true;
    try { hls.stopLoad(); } catch { /* ignore */ }
    trace("hls.pause_stop_load", { reason, buffered_ahead: Number(bufferedAheadSeconds(v).toFixed(2)) });
  }, [clearPauseStopTimers, trace]);

  const schedulePauseStop = useCallback(() => {
    const hls = hlsRef.current;
    const v = videoRef.current;
    if (
      !hls || !v
      || !hls.levels.length || !hls.loadingEnabled
      || !v.paused || v.seeking
      || suspendedRef.current
      || !activityRef.current.isActive()
    ) return;
    if (pauseStopTimerRef.current !== undefined || pauseStopHardTimerRef.current !== undefined) return;
    pauseStopGraceElapsedRef.current = false;
    pauseStopTimerRef.current = window.setTimeout(() => {
      pauseStopTimerRef.current = undefined;
      const curHls = hlsRef.current;
      const curV = videoRef.current;
      if (
        curHls !== hls || !curV
        || !curHls.levels.length || !curHls.loadingEnabled
        || !curV.paused || curV.seeking
        || suspendedRef.current
        || !activityRef.current.isActive()
      ) {
        clearPauseStopTimers();
        return;
      }
      pauseStopGraceElapsedRef.current = true;
      if (hasPauseResumeBuffer(curV)) maybeStopLoadForPause("grace_buffered");
    }, PAUSE_STOP_LOAD_GRACE_MS);
    pauseStopHardTimerRef.current = window.setTimeout(() => {
      pauseStopHardTimerRef.current = undefined;
      if (hlsRef.current !== hls) return;
      maybeStopLoadForPause("max_grace");
    }, PAUSE_STOP_LOAD_MAX_MS);
  }, [clearPauseStopTimers, maybeStopLoadForPause]);

  /** 续播：只有「我们自己停的」或显式给了目标时间才重新 startLoad，别替 hls 决定它的加载状态。 */
  const resumeLoadFromPause = useCallback((targetTime?: number) => {
    clearPauseStopTimers();
    const wasStoppedByPause = stoppedByPauseRef.current;
    stoppedByPauseRef.current = false;
    const hls = hlsRef.current;
    const v = videoRef.current;
    if (
      !hls || !v
      || !hls.levels.length || hls.loadingEnabled
      || suspendedRef.current
      || !activityRef.current.isActive()
    ) return;
    if (!wasStoppedByPause && targetTime === undefined && v.paused) return;
    const target = targetTime !== undefined && Number.isFinite(targetTime)
      ? targetTime
      : (v.currentTime > 0 ? v.currentTime : (hls.config.startPosition >= 0 ? hls.config.startPosition : -1));
    try { hls.startLoad(target); trace("hls.pause_resume_load", { target }); } catch { /* ignore */ }
  }, [clearPauseStopTimers, trace]);

  useEffect(() => {
    const v = videoRef.current;
    if (!v) return;
    const syncPip = () => setInPip(document.pictureInPictureElement === v);
    v.addEventListener("enterpictureinpicture", syncPip);
    v.addEventListener("leavepictureinpicture", syncPip);
    syncPip();
    return () => {
      v.removeEventListener("enterpictureinpicture", syncPip);
      v.removeEventListener("leavepictureinpicture", syncPip);
    };
  }, []);

  const reportSize = (v: HTMLVideoElement | null) => {
    if (!v || v !== videoRef.current || attachedSource.current !== latestSource.current || v.readyState < 1) return;
    const w = v.videoWidth || 0;
    const h = v.videoHeight || 0;
    const current = measurementRef.current;
    if (w > 0 && h > 0 && (current.key !== reportedSizeRef.current.key || w !== reportedSizeRef.current.w || h !== reportedSizeRef.current.h)) {
      // A parent may reject an event during an item transition. Keep it eligible
      // for the next metadata/resize event instead of losing the size forever.
      if (current.onSize?.(w, h, current.key) !== false) {
        reportedSizeRef.current = { key: current.key, w, h };
      }
    }
  };

  useLayoutEffect(() => {
    // Re-emit existing metadata when the same source becomes current again.
    // A newly selected source is ignored until its transport has been attached.
    reportedSizeRef.current = { key: "", w: 0, h: 0 };
    reportSize(videoRef.current);
  }, [measurementKey, src, active]);

  useImperativeHandle(ref, () => ({
    el: () => videoRef.current,
    play: () => activity.play("handle"),
    retry: () => { if (activity.isActive()) proxyRecovery.retry("manual", true); },
    pause: () => activity.pause(),
    toggle: () => {
      const v = videoRef.current;
      if (!v) return;
      trace("toggle.request");
      if (v.paused) activity.play("toggle"); else activity.pause("toggle");
    },
    seek: (t: number, source = "handle") => {
      const v = videoRef.current;
      if (!v || !Number.isFinite(t)) return;
      // iOS 上直接赋到 duration 会卡在 ended 态，夹到结尾前 0.15s
      const dur = v.duration && Number.isFinite(v.duration) ? v.duration : 0;
      const target = dur > 0 ? Math.max(0, Math.min(dur - 0.15, t)) : Math.max(0, t);
      requestSeek(target, source);
      clearPauseStopTimers();
      stoppedByPauseRef.current = false;
      /* A5 #594：seek 不再无条件 startLoad。目标已经在缓冲里、或者正被一个在途分片覆盖时
         重开加载等于把那一半字节扔掉重下（起播后立刻 seek 到 0 附近就是这个场景），
         首帧反而更慢。只有「没在加载」或「目标什么都没盖住」才真的重开。 */
      const hls = hlsRef.current;
      if (hls && (!hls.loadingEnabled || (!isTimeBuffered(v, target) && !isInFlightFragCovering(hls, target)))) {
        try { hls.startLoad(target); } catch { /* ignore */ }
      }
      const resume = !v.paused;
      try { v.currentTime = target; trace("seek.assigned", { target, source }); }
      catch (e) { trace("seek.rejected", { error_name: (e as Error).name }); throw e; }
      if (resume) { const p = v.play(); if (p && p.catch) p.catch(() => {}); }
    },
    /* 结束态“重新看第 1 集”：把当前片源倒回 0 并起播。
       与上面的 seek() 是两条路 —— seek 只动位置、是否续播看当前 paused；
       这里无条件起播，并且**重新武装片尾兜底**（nearEndFiredRef 只在换源时复位，
       同一集重播若不复位，iOS 上第二次到片尾就不会再补 ended，结束卡就再也出不来）。 */
    rewind: () => {
      const v = videoRef.current;
      if (!v) return;
      nearEndFiredRef.current = false;
      requestSeek(0, "replay");
      clearPauseStopTimers();
      stoppedByPauseRef.current = false;
      if (hlsRef.current) { try { hlsRef.current.startLoad(0); } catch { /* ignore */ } }
      try { v.currentTime = 0; trace("replay.rewind"); }
      catch (e) { trace("replay.rejected", { error_name: (e as Error).name }); }
      activity.play("replay");
    },
    trace,
    rate: (r: number) => { const v = videoRef.current; if (v) v.playbackRate = r; },
    mute: (m: boolean) => { const v = videoRef.current; if (v) v.muted = m; },
    volume: (vol: number) => { const v = videoRef.current; if (v) setElementVolume(v, vol); },
  }), [clearPauseStopTimers]);

  useEffect(() => {
    const video = videoRef.current;
    if (!video || !src || suspended) return;
    attachedSource.current = null;
    setReady(false);
    reportedSizeRef.current = { key: "", w: 0, h: 0 };
    nearEndFiredRef.current = false;
    seekWaitRef.current = null;
    const resume = proxyRecovery.resume();
    const onVideoResize = () => reportSize(video);
    video.addEventListener("resize", onVideoResize);
    if (hlsRef.current) { hlsRef.current.destroy(); hlsRef.current = null; }

    const source = playbackSource(src, Hls.isSupported());
    let disconnectNative: (() => void) | undefined;
    /* hls TaskLoop 的监听器要在这里持有：清理函数在 if 分支之外 */
    let detachTaskLoops: (() => void) | undefined;
    let taskLoopOwner: (() => void) | null = null;
    trace("source.load", { engine: source.engine, auto_play: autoPlay, resource: mediaResource(src), host: mediaHost(src) });

    /* 换源时先把音量/倍速套回去：hls 重新 attach 后浏览器会把它们重置成默认值 */
    const applySettings = () => {
      const v = videoRef.current;
      if (!v) return;
      setElementVolume(v, volume);
      v.muted = muted;
      v.playbackRate = rate;
    };
    applySettings();
    attachedSource.current = src;

    if (source.engine === "hls.js") {
      const hls = new Hls({
        // 禁用从插播/内容引导 JSON 派生直连 URL 的可选功能。
        interstitialsController: undefined,
        contentSteeringController: undefined,
        enableInterstitialPlayback: false,
        // WKWebView 里 hls.js 的 worker 不稳，iOS 关掉
        enableWorker: platform !== "ios",
        // Prefer standard MSE on macOS; hls.js handles MMS-only fallback and seek recovery.
        preferManagedMediaSource: false,
        autoStartLoad: false,
        startPosition: resume?.time ?? -1,
        /* #552（只搬配置，不搬 Hls 实例池）：移动端 18s / 32s / 回看 12s，低内存设备 20MB / 12 / 20 / 6。
           桌面（浏览器 dev/preview）保留原来的 30 / 60 / 30。上游 db1ecd53 的同一组数字。 */
        ...(LOW_MEM_DEVICE
          ? { maxBufferSize: 20_000_000, maxBufferLength: 12, maxMaxBufferLength: 20, backBufferLength: 6 }
          : isMobile
            ? { maxBufferSize: 30_000_000, maxBufferLength: 18, maxMaxBufferLength: 32, backBufferLength: 12 }
            : { maxBufferLength: 30, maxMaxBufferLength: 60, backBufferLength: 30 }),
        maxBufferHole: 0.5,
        nudgeOffset: 0.25,
        nudgeMaxRetry: 6,
        manifestLoadingTimeOut: 20000,
        manifestLoadingMaxRetry: 4,
        fragLoadingTimeOut: 25000,
        fragLoadingMaxRetry: 6,
        fragLoadingRetryDelay: 400,
      });
      hlsRef.current = hls;
      const recovery = createHlsRecovery({
        hls, video, url: source.url,
        isCurrent: () => hlsRef.current === hls,
        isActive: activity.isActive,
        resumePlayback: () => activity.play("media_recovery", true),
        onFatal: data => {
          onError?.(`${data.type}/${data.details}`);
          if (data.type !== Hls.ErrorTypes.NETWORK_ERROR && data.type !== Hls.ErrorTypes.MEDIA_ERROR) {
            hls.destroy(); hlsRef.current = null;
          }
        },
      });
      recoveryRef.current = recovery;
      observeHls(hls, trace);
      hls.loadSource(source.url);
      hls.attachMedia(video);
      /* hls.js 的三个 TaskLoop（gap / stream / subtitle）默认一挂上就一直跑，
         暂停、播完、切后台全都不停（实测 1,380 次/分）。这里按播放状态给它们定周期：
         idle 全停，平稳期 gap 降 500ms，起播/seek 保持 100ms。见 hlsTaskLoop.ts。 */
      const syncTaskLoops = () => {
        if (hlsRef.current !== hls) return;
        const el = videoRef.current;
        const hidden = typeof document !== "undefined" && document.hidden;
        /* 页面隐藏时连加载也停掉：只停循环不够 —— hls 会顺着 FRAG_LOADED 一节一节往下拖
           （实测后台 60s 仍有 169 次/分 ABR 看门狗 + 持续拉分片）。回到前台再按当前位置续上。
           暂停不在这里处理（暂停要留缓冲，交给第二批的 #549）。 */
        if (hidden) {
          if (hls.loadingEnabled && el) {
            try { hls.stopLoad(); hiddenStoppedRef.current = true; trace("hls.hidden_stop_load", { t: Number(el.currentTime.toFixed(2)) }); } catch { /* ignore */ }
          }
        } else if (hiddenStoppedRef.current && el) {
          hiddenStoppedRef.current = false;
          try { hls.startLoad(el.currentTime > 0 ? el.currentTime : -1); trace("hls.hidden_resume_load", { t: Number(el.currentTime.toFixed(2)) }); } catch { /* ignore */ }
        }
        /* 停表/调速必须放在 startLoad/stopLoad **之后**：startLoad 会把 hls 自己的 100ms 循环
           重新武装起来，先停后开等于没停（第一版就这么漏了 600 次/分）。
           起播阶段（想播且 readyState < 3）带 starting=true，避免 video.play() 异步未落地时把首片加载掐停。 */
        const activeNow = activity.isActive();
        const starting = activeNow && activity.isPlayWanted() && !!el && !el.ended && el.readyState < 3;
        syncHlsTaskLoops(hls, { video: el, idle: !el || !activeNow, starting });
      };
      syncTaskLoopsRef.current = syncTaskLoops;
      taskLoopOwner = syncTaskLoops;
      const loopEvents = ["loadedmetadata", "loadeddata", "canplay", "canplaythrough", "play", "playing", "pause", "ended", "waiting", "seeking", "seeked", "progress", "emptied"];
      const onLoopEvent = () => syncTaskLoops();
      loopEvents.forEach(name => video.addEventListener(name, onLoopEvent));
      const onVisibility = () => syncTaskLoops();
      document.addEventListener("visibilitychange", onVisibility);
      detachTaskLoops = () => {
        loopEvents.forEach(name => video.removeEventListener(name, onLoopEvent));
        document.removeEventListener("visibilitychange", onVisibility);
        if (syncTaskLoopsRef.current === syncTaskLoops) syncTaskLoopsRef.current = () => {};
      };
      syncTaskLoops();
      hls.on(Hls.Events.MANIFEST_PARSED, () => {
        if (activity.isActive()) hls.startLoad(resume?.time ?? -1);
        if (autoPlay && !resume) activity.play("manifest_autoplay", true);
        syncTaskLoops();
      });
      hls.on(Hls.Events.FRAG_BUFFERED, () => {
        recovery.buffered();
        /* 暂停中刚落地的一片可能正好把缓冲攒够 6s：这时立刻停流，别等 12s 硬上限 */
        const el = videoRef.current;
        if (pauseStopGraceElapsedRef.current && el && el.paused && !el.seeking && hasPauseResumeBuffer(el)) {
          maybeStopLoadForPause("buffer_ready");
        }
        syncTaskLoops();
      });
      hls.on(Hls.Events.ERROR, (_e, data) => recovery.error(data));
    } else {
      disconnectNative = connectNativeMedia(video, source, {
        isCurrent: () => latestSource.current === src && videoRef.current === video,
        onReady: () => { if (activity.isPlayWanted() && !resume) activity.play("native_autoplay", true); },
        onError: message => { trace("source.transport_error"); onError?.(message); },
      });
    }

    return () => {
      clearPauseStopTimers();
      stoppedByPauseRef.current = false;
      const releasingCovered = suspendedRef.current && latestSource.current === src;
      if (releasingCovered) proxyRecovery.stash("page_covered");
      attachedSource.current = null;
      disconnectNative?.();
      video.removeEventListener("resize", onVideoResize);
      recoveryRef.current?.dispose(); recoveryRef.current = null;
      trace("source.cleanup", releasingCovered ? { suspended: true } : undefined);
      detachTaskLoops?.();
      if (taskLoopOwner && syncTaskLoopsRef.current === taskLoopOwner) syncTaskLoopsRef.current = () => {};
      forgetHlsTaskLoops(hlsRef.current);
      if (hlsRef.current) { hlsRef.current.destroy(); hlsRef.current = null; }
      if (releasingCovered) {
        // Release Chromium/Android WebView MediaCodec & SurfaceTexture while covered by a stack page.
        video.srcObject = null;
        video.removeAttribute("src");
        video.load();
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [src, proxyRecovery.revision, suspended]);

  useLayoutEffect(() => {
    recoveryRef.current?.activityChanged();
    // 活跃/被压住切换后重新校准 hls 内部 TaskLoop（不活跃就该停表）
    syncTaskLoopsRef.current();
    /* 页面失活由 usePlaybackActivity 直接 stopLoad；**恢复活跃时如果仍是暂停态**，
       要把「暂停 6s 停流」重新排上（否则从列表页回来停在那儿会一直拉流）。 */
    if (!active) {
      clearPauseStopTimers();
      stoppedByPauseRef.current = false;
    } else {
      const v = videoRef.current;
      if (v && v.paused && !v.seeking && hlsRef.current?.levels.length && hlsRef.current.loadingEnabled) schedulePauseStop();
    }
  }, [active, clearPauseStopTimers, schedulePauseStop]);

  // iOS 内联播放：部分 WKWebView 只认 HTML 属性
  useEffect(() => {
    const v = videoRef.current;
    if (v) v.setAttribute("webkit-playsinline", "true");
  }, []);

  useEffect(() => { if (videoRef.current) videoRef.current.muted = muted; }, [muted]);
  useEffect(() => { if (videoRef.current) setElementVolume(videoRef.current, volume); }, [volume]);
  useEffect(() => { if (videoRef.current) videoRef.current.playbackRate = rate; }, [rate]);

  const reapply = (v: HTMLVideoElement) => {
    setElementVolume(v, volume);
    v.muted = muted;
    v.playbackRate = rate;
  };

  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    setBalanceVolume(video, balanceVolume && active);
    /* 卸载/切源时必须把 AudioNode、具名监听和 50ms 定时器一起拆掉：
       只 setBalanceVolume(false) 会把 dry 路径留着、定时器停掉但节点常驻，
       切几次集之后 Web Audio 图越堆越多（耗电、偶发爆音）。 */
    return () => disposeBalanceVolume(video);
  }, [balanceVolume, active]);

  const handleVideoError = () => {
    if (hlsRef.current || suspendedRef.current || !attachedSource.current || attachedSource.current !== latestSource.current) return;
    const video = videoRef.current;
    const error = video?.error ?? null;
    onError?.(mediaErrorMessage(error), video?.getAttribute("src") ? error?.code : undefined);
  };

  return (
    <div className="relative isolate h-full w-full">
      {/* fit=cover 时视频铺满整块舞台，黑边本来就不存在，色晕无处可铺，采样纯属白烧 GPU */}
      {ambientGlow && active && fit !== "cover" && <AmbientGlow videoRef={videoRef} active={active} />}
    <video
      ref={videoRef}
      poster={poster}
      playsInline
      /* 微光要读画面像素：src 是本地媒体代理（LOCAL /hls、/seg），而页面源是
         http://tauri.localhost（安卓）/tauri://localhost —— **跨源**。不加 crossOrigin，
         canvas 会被判污染，drawImage 抛 SecurityError，微光静默不生效（安卓上一直是这个状态）。
         所以只要开微光就加 anonymous：MSE(blob:) 路径这个属性无副作用，
         本地代理在 lib.rs 会按请求 Origin 回 Access-Control-Allow-Origin（无 Origin 时回 *），
         /img 不受影响（它走 <img>，本来就有跨源能力）。 */
      crossOrigin={ambientGlow ? "anonymous" : undefined}
      preload="auto"
      muted={muted}
      loop={loop}
      onClick={onClick}
      /* 注意：项目里并没有 .bg-black 这个工具类（构建产物里查不到），
         <video> 的黑底是浏览器默认样式。所以这里必须用内联样式显式改掉，
         否则 letterbox 下视频会自己把整块舞台涂黑，把下面的虚化盖死。 */
      /* A5 #594：改前是双向 350ms —— 未就绪那一侧也带过渡，换集瞬间会先把上一集的画面
         淡出成白/黑底再淡入，用户看到的是「闪一下」。现在未就绪直接 none（瞬间归零），
         只有就绪这一侧留 120ms 单向淡入。 */
      style={{ opacity: ready ? 1 : 0, transition: ready ? "opacity .12s ease-out" : "none", ...(transparentBg || ambientGlow ? { backgroundColor: "transparent" } : null) }}
      className={`relative z-[1] w-full h-full ${transparentBg || ambientGlow ? "hg-video-transparent" : ""} ${fit === "cover" ? "object-cover" : "object-contain"} ${className}`}
      onLoadedData={(e) => {
        const v = e.target as HTMLVideoElement;
        setReady(true);
        reapply(v);
        reportSize(v);
      }}
      onTimeUpdate={(e) => {
        const v = e.target as HTMLVideoElement;
        reportSize(v);
        /* 上游 #682：部分 WebView 在拖动到已缓冲片尾后发 waiting，恢复播放时不再补发 playing。
           单次跳点不算续播：要求 seeked 后观察到连续两次真实进度推进再清转圈。 */
        const seekWait = seekWaitRef.current;
        if (seekWait && seekWait.src === src && seekWait.position !== null
          && activity.isActive() && !v.paused && !v.seeking && !v.ended && v.readyState >= 2) {
          const delta = v.currentTime - seekWait.position;
          if (delta >= SEEK_WAIT_PROGRESS_SECONDS) {
            if (seekWait.advanced) {
              seekWaitRef.current = null;
              onSeekWaitResolved?.();
            } else {
              seekWait.position = v.currentTime;
              seekWait.advanced = true;
            }
          } else if (delta <= -SEEK_WAIT_PROGRESS_SECONDS) {
            seekWait.position = v.currentTime;
            seekWait.advanced = false;
          }
        }
        onTime?.(v.currentTime);
        // iOS 有时不触发 ended：靠近片尾自己补一次，保证自动连播
        if (!nearEndFiredRef.current && nearEndReached(v.duration, v.currentTime)) {
          nearEndFiredRef.current = true;
          onEnded?.();
        }
      }}
      onLoadedMetadata={(e) => {
        const v = e.target as HTMLVideoElement;
        reapply(v);
        onDuration?.(v.duration || 0);
        reportSize(v);
      }}
      onCanPlay={(e) => {
        /* HAVE_CURRENT_DATA 以上就认为「有画面了」：iOS/Android 有些内核 loadeddata 来得晚，
           只认 loadeddata 会让 fadeIn 一直停在 opacity:0。上游 #594 同一处。 */
        const v = e.target as HTMLVideoElement;
        if (v.readyState >= 2) setReady(true);
      }}
      onPlay={(e) => {
        const v = e.target as HTMLVideoElement;
        resumeLoadFromPause();
        /* A5 #594：`play` 只代表「播放请求被接受」，不代表已经有画面。改前这里无条件
           onPlaying → 外层先把转圈灭掉，随后 `waiting` 再把它点亮，就是「转圈先灭再亮」。
           现在必须有货可播（readyState>=3）且不在 seek 中才报。 */
        if (activity.isActive()) {
          if (v.readyState >= 3 && !v.seeking) onPlaying?.();
        }
      }}
      onPause={() => { schedulePauseStop(); onPause?.(); }}
      onWaiting={(e) => {
        const v = e.target as HTMLVideoElement;
        if (onSeekWaitResolved) {
          seekWaitRef.current = v.seeking && !suspendedRef.current && attachedSource.current === latestSource.current
            ? { src, position: null, advanced: false } : null;
        }
        onWaiting?.();
      }}
      onSeeking={(e) => {
        if (seekWaitRef.current) seekWaitRef.current.position = null;
        /* 用户拖原生进度条 / PiP 里 seek：如果此刻是我们停过流，按新位置续上 */
        resumeLoadFromPause((e.target as HTMLVideoElement).currentTime);
      }}
      onSeeked={(e) => {
        const v = e.target as HTMLVideoElement;
        const seekWait = seekWaitRef.current;
        if (seekWait && seekWait.src === src) {
          seekWait.position = v.currentTime;
          seekWait.advanced = false;
        }
        if (v.paused) schedulePauseStop();
      }}
      onPlaying={(e) => {
        seekWaitRef.current = null;
        clearPauseStopTimers();
        stoppedByPauseRef.current = false;
        setReady(true);
        reportSize(e.target as HTMLVideoElement);
        if (activity.isActive()) onPlaying?.();
      }}
      onEnded={() => { seekWaitRef.current = null; schedulePauseStop(); if (activity.isActive()) onEnded?.(); }}
      onError={handleVideoError}
    />
    </div>
  );
});

export default VideoSurface;
