/**
 * A1（上游 #583）夹具台：只验两条守卫，不起播放器、不碰网络。
 *
 *   ① 片尾兜底判据 `nearEndReached(duration, currentTime)` —— 亚秒级伪时长（0.5s、
 *      未就绪的 0 / NaN）绝不能再判成「播完」，真片尾（60s 播到 59.75s）必须照旧判成「播完」。
 *   ② `mediaSnapshot` 在 readyState < 1 时**不许读** v.seekable（WebKitGTK 会被这次读
 *      把 duration 缓存成 0）；readyState >= 1 时必须照旧读。
 *
 * 两条都用夹具，不依赖哪个内核：② 的夹具是一个带计数 getter 的假元素 —— 只要代码碰了
 * seekable，计数就不是 0，这是比「值看起来对」更强的证据。
 */
import { mediaSnapshot } from "../src/shared/diagnostics/playbackDiagnostics";
import { nearEndReached } from "../src/features/playback/VideoSurface";

type Case = { dur: number; t: number; label: string; expect: boolean; legacyExpect: boolean };

/* legacy 列＝改前的判据 `d && Number.isFinite(d) && currentTime > d - 0.3`（等价于 d>0 && t>d-0.3） */
const legacy = (dur: number, t: number) => !!dur && Number.isFinite(dur) && t > dur - 0.3;

const CASES: Case[] = [
  { label: "亚秒伪时长 0.5s，首帧 0.25s（上游记录的首帧连跳现场）", dur: 0.5, t: 0.25, expect: false, legacyExpect: true },
  { label: "亚秒伪时长 0.5s，播到 0.45s", dur: 0.5, t: 0.45, expect: false, legacyExpect: true },
  { label: "metadata 未到达：duration=0", dur: 0, t: 0, expect: false, legacyExpect: false },
  { label: "metadata 未到达：duration=NaN", dur: Number.NaN, t: 0, expect: false, legacyExpect: false },
  { label: "metadata 未到达：duration=Infinity（直播/未知）", dur: Infinity, t: 3, expect: false, legacyExpect: false },
  { label: "刚过守卫线：1.0s 整（不判片尾，边界外）", dur: 1, t: 0.9, expect: false, legacyExpect: true },
  { label: "1.2s 短片，播到 1.0s（>1.2-0.3 → 真片尾）", dur: 1.2, t: 1.0, expect: true, legacyExpect: true },
  { label: "正常 60s 片，播到 59.8s（旧行为必须保留）", dur: 60, t: 59.8, expect: true, legacyExpect: true },
  { label: "正常 60s 片，播到 59.0s（没到片尾）", dur: 60, t: 59.0, expect: false, legacyExpect: false },
  { label: "正常 60s 片，播到 0.2s（首帧）", dur: 60, t: 0.2, expect: false, legacyExpect: false },
];

const results = CASES.map(c => ({
  label: c.label,
  dur: c.dur,
  t: c.t,
  legacy: legacy(c.dur, c.t),
  actual: nearEndReached(c.dur, c.t),
  legacyExpect: c.legacyExpect,
  expect: c.expect,
  pass: nearEndReached(c.dur, c.t) === c.expect && legacy(c.dur, c.t) === c.legacyExpect,
}));

/** 假 <video>：真 DOM 元素（getComputedStyle 只认 Element），把 mediaSnapshot 会读的字段改判据。 */
const fakeElement = (readyState: number) => {
  const spy = { seekableReads: 0 };
  const el = document.createElement("video");
  const seekable = { length: 1, start: () => 0, end: () => 61.5 };
  Object.defineProperties(el, {
    readyState: { configurable: true, get: () => readyState },
    currentTime: { configurable: true, get: () => 12.5 },
    paused: { configurable: true, get: () => false },
    seeking: { configurable: true, get: () => false },
    duration: { configurable: true, get: () => (readyState >= 1 ? 61.5 : 0) },
    buffered: { configurable: true, get: () => ({ length: 1, start: () => 0, end: () => 20 }) },
    seekable: { configurable: true, get: () => { spy.seekableReads += 1; return seekable; } },
  });
  return { el, spy };
};

const snapshotCases = [0, 1, 2, 4].map((readyState) => {
  const { el, spy } = fakeElement(readyState);
  const snap = mediaSnapshot(el, null) as unknown as { ready: number; seekable: unknown[]; duration: number | null };
  return {
    readyState,
    seekableReads: spy.seekableReads,
    seekable: snap.seekable,
    duration: snap.duration,
    /** readyState < 1：不许读 seekable；>= 1：必须读，且拿到那一段 */
    pass: readyState < 1 ? spy.seekableReads === 0 && snap.seekable.length === 0 : spy.seekableReads === 1 && snap.seekable.length === 1,
  };
});

Object.assign(window, {
  __nearEnd: {
    results,
    snapshotCases,
    ok: () => results.every(r => r.pass) && snapshotCases.every(c => c.pass),
  },
});

/* 只为了给 vite 一个挂载点：本页不需要 React 渲染 */
document.querySelector("#root")!.textContent = results.every(r => r.pass) && snapshotCases.every(c => c.pass) ? "ok" : "fail";
