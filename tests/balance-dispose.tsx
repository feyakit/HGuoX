/*
 * 3.1.3 组 C 的探针：平衡音量链的卸载。
 *
 * 旧实现把 play/pause/ended/loadstart 都挂在匿名函数上、没有 dispose，
 * 每次切源/切集都新建 7 个 AudioNode 且永不释放（Web Audio 图只增不减）。
 * 这里量的是「事」而不是「感觉」：
 *   ① 卸载后 video 上的监听数回到 0、7 个节点全部 disconnect；
 *   ② 重复 attach 不再抛 InvalidStateError（createMediaElementSource 只调一次）；
 *   ③ 二次 attach 之后状态回到 on，指标仍可读。
 *
 * 注意：这里用的是真实 Web Audio + 真实 <video>（blob 源），
 * 只有「用户手势解锁 AudioContext」这一步用 click 代替。
 */
import { disposeBalanceVolume, getBalanceVolumeMetrics, setBalanceVolume } from "../src/features/playback/balanceVolume";

type Counts = {
  videoAdds: number;
  videoRemoves: number;
  sources: number;
  disconnects: number;
};

const counts: Counts = { videoAdds: 0, videoRemoves: 0, sources: 0, disconnects: 0 };
let tracked: EventTarget | null = null;

const realAdd = EventTarget.prototype.addEventListener;
const realRemove = EventTarget.prototype.removeEventListener;
EventTarget.prototype.addEventListener = function patchedAdd(this: EventTarget, ...args: unknown[]) {
  if (this === tracked) counts.videoAdds += 1;
  return (realAdd as (...rest: unknown[]) => void).apply(this, args);
} as typeof EventTarget.prototype.addEventListener;
EventTarget.prototype.removeEventListener = function patchedRemove(this: EventTarget, ...args: unknown[]) {
  if (this === tracked) counts.videoRemoves += 1;
  return (realRemove as (...rest: unknown[]) => void).apply(this, args);
} as typeof EventTarget.prototype.removeEventListener;

const realCreateSource = AudioContext.prototype.createMediaElementSource;
AudioContext.prototype.createMediaElementSource = function patchedSource(this: AudioContext, ...args: unknown[]) {
  counts.sources += 1;
  return (realCreateSource as (...rest: unknown[]) => MediaElementAudioSourceNode).apply(this, args);
} as typeof AudioContext.prototype.createMediaElementSource;

const realDisconnect = AudioNode.prototype.disconnect;
AudioNode.prototype.disconnect = function patchedDisconnect(this: AudioNode, ...args: unknown[]) {
  counts.disconnects += 1;
  return (realDisconnect as (...rest: unknown[]) => void).apply(this, args);
} as typeof AudioNode.prototype.disconnect;

const wait = (ms: number) => new Promise((done) => setTimeout(done, ms));
const waitFor = async (check: () => boolean, ms = 3000) => {
  const started = Date.now();
  while (Date.now() - started < ms) {
    if (check()) return true;
    await wait(30);
  }
  return false;
};

function makeVideo(): HTMLVideoElement {
  const video = document.createElement("video");
  video.muted = true;
  /* 只有 blob:/data:/同源 才能采样，见 balanceVolume 的 canSampleElementAudio 守卫 */
  video.src = URL.createObjectURL(new Blob([new Uint8Array(64)], { type: "audio/wav" }));
  tracked = video;
  return video;
}

Object.assign(window, {
  __balanceDispose: {
    async run() {
      const video = makeVideo();
      document.body.appendChild(video);
      const log: string[] = [];

      setBalanceVolume(video, true);
      if (!await waitFor(() => video.dataset.balanceVolume === "on")) throw new Error(`attach 未到 on：${video.dataset.balanceVolume}`);
      const afterAttach = { ...counts, listeners: counts.videoAdds - counts.videoRemoves, state: video.dataset.balanceVolume };
      log.push("attach:on");

      /* 关掉开关（不是卸载）：链保留、监听保留，只是走 dry 路径 */
      setBalanceVolume(video, false);
      const afterDisable = { ...counts, listeners: counts.videoAdds - counts.videoRemoves, state: video.dataset.balanceVolume };

      /* 1) 仍在文档里就 dispose：React StrictMode 的「卸载再挂载」场景，不许拆节点 */
      disposeBalanceVolume(video);
      await wait(30);
      const afterDisposeConnected = { ...counts, listeners: counts.videoAdds - counts.videoRemoves, state: video.dataset.balanceVolume };
      const metricsStillLive = getBalanceVolumeMetrics(video);

      /* 2) 真离开文档再 dispose：监听/节点必须清零 */
      video.remove();
      disposeBalanceVolume(video);
      await wait(30);
      const afterUnmount = { ...counts, listeners: counts.videoAdds - counts.videoRemoves, state: video.dataset.balanceVolume };
      const metricsAfterUnmount = getBalanceVolumeMetrics(video);

      /* 3) 同一个元素二次 attach：不许抛错，也不许再建 source 节点 */
      document.body.appendChild(video);
      let reattachError: string | null = null;
      try {
        setBalanceVolume(video, true);
        if (!await waitFor(() => video.dataset.balanceVolume === "on")) throw new Error(`二次 attach 未到 on：${video.dataset.balanceVolume}`);
      } catch (error) {
        reattachError = String((error as Error)?.message ?? error);
      }
      const afterReattach = { ...counts, listeners: counts.videoAdds - counts.videoRemoves, state: video.dataset.balanceVolume };
      const metricsAfterReattach = getBalanceVolumeMetrics(video);

      video.remove();
      disposeBalanceVolume(video);
      await wait(30);
      const afterFinal = { ...counts, listeners: counts.videoAdds - counts.videoRemoves };

      return { afterAttach, afterDisable, afterDisposeConnected, metricsStillLive, afterUnmount, metricsAfterUnmount, reattachError, afterReattach, metricsAfterReattach, afterFinal, log };
    },
  },
});
