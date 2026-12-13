import { useContext, useEffect, useLayoutEffect, useImperativeHandle, useRef, forwardRef, useState } from "react";
import Hls from "hls.js";
import AmbientGlow from "./AmbientGlow";
import { disposeBalanceVolume, setBalanceVolume } from "./balanceVolume";
import { platform } from "../../shared/api/api";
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
  onEnded?: () => void;
  onError?: (msg: string) => void;
  onClick?: () => void;
  className?: string;
};

/** 只负责「播」：hls.js + video 元素，控制条由外层渲染。 */
const VideoSurface = forwardRef<VideoHandle, Props>(function VideoSurface(
  { src, poster, autoPlay = true, active = true, measurementKey = src, diagnosticContext = {}, muted = false, loop = false, fit = "contain", volume = 1, rate = 1,
    onTime, onDuration, onSize, onPlaying, onPause, onWaiting, onEnded, onError, onClick, className = "", transparentBg = false, ambientGlow = false, balanceVolume = false },
  ref,
) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const latestSource = useRef(src); latestSource.current = src;
  const attachedSource = useRef<string | null>(null);
  const hlsRef = useRef<Hls | null>(null);
  const recoveryRef = useRef<HlsRecovery | null>(null);
  const nearEndFiredRef = useRef(false);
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
      if (hlsRef.current) { try { hlsRef.current.startLoad(target); } catch { /* ignore */ } }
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
      if (hlsRef.current) { try { hlsRef.current.startLoad(0); } catch { /* ignore */ } }
      try { v.currentTime = 0; trace("replay.rewind"); }
      catch (e) { trace("replay.rejected", { error_name: (e as Error).name }); }
      activity.play("replay");
    },
    trace,
    rate: (r: number) => { const v = videoRef.current; if (v) v.playbackRate = r; },
    mute: (m: boolean) => { const v = videoRef.current; if (v) v.muted = m; },
    volume: (vol: number) => { const v = videoRef.current; if (v) v.volume = vol; },
  }), []);

  useEffect(() => {
    const video = videoRef.current;
    if (!video || !src || suspended) return;
    attachedSource.current = null;
    setReady(false);
    reportedSizeRef.current = { key: "", w: 0, h: 0 };
    nearEndFiredRef.current = false;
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
      v.volume = volume;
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
        maxBufferLength: 30,
        maxMaxBufferLength: 60,
        backBufferLength: 30,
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
           重新武装起来，先停后开等于没停（第一版就这么漏了 600 次/分）。 */
        syncHlsTaskLoops(hls, { video: el, idle: !el || !activity.isActive() });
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
      hls.on(Hls.Events.FRAG_BUFFERED, () => { recovery.buffered(); syncTaskLoops(); });
      hls.on(Hls.Events.ERROR, (_e, data) => recovery.error(data));
    } else {
      disconnectNative = connectNativeMedia(video, source, {
        isCurrent: () => latestSource.current === src && videoRef.current === video,
        onReady: () => { if (activity.isPlayWanted() && !resume) activity.play("native_autoplay", true); },
        onError: message => { trace("source.transport_error"); onError?.(message); },
      });
    }

    return () => {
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
  }, [active]);

  // iOS 内联播放：部分 WKWebView 只认 HTML 属性
  useEffect(() => {
    const v = videoRef.current;
    if (v) v.setAttribute("webkit-playsinline", "true");
  }, []);

  useEffect(() => { if (videoRef.current) videoRef.current.muted = muted; }, [muted]);
  useEffect(() => { if (videoRef.current) videoRef.current.volume = volume; }, [volume]);
  useEffect(() => { if (videoRef.current) videoRef.current.playbackRate = rate; }, [rate]);

  const reapply = (v: HTMLVideoElement) => {
    v.volume = volume;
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
    if (hlsRef.current || suspendedRef.current) return;
    onError?.(mediaErrorMessage(videoRef.current?.error ?? null));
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
      style={{ opacity: ready ? 1 : 0, transition: "opacity .35s", ...(transparentBg || ambientGlow ? { backgroundColor: "transparent" } : null) }}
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
      onPlay={() => { if (activity.isActive()) onPlaying?.(); }}
      onPause={() => onPause?.()}
      onWaiting={() => onWaiting?.()}
      onPlaying={(e) => {
        reportSize(e.target as HTMLVideoElement);
        if (activity.isActive()) onPlaying?.();
      }}
      onEnded={() => { if (activity.isActive()) onEnded?.(); }}
      onError={handleVideoError}
    />
    </div>
  );
});

export default VideoSurface;
