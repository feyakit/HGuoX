import { createRoot } from "react-dom/client";
import { PlaybackProgress } from "../src/features/playback/PlaybackProgress";
import { createPlaybackClock } from "../src/features/playback/playbackClock";
import "../src/index.css";

/*
 * 3.1.3 组 D 的探针：进度条走合成层。
 *
 * 同一条轨道的两种写法并排放：
 *   legacy  —— 3.1.2 的实现：条状 width:%，位置点 left:%（每次 timeupdate 都改布局属性）
 *   new     —— 现在的实现：条状 width:100% + scaleX，位置点 translate3d
 * 驱动脚本用 CDP 的 Performance.getMetrics 取 LayoutCount：同一批 60 次 tick，
 * legacy 每帧一次布局，new 应该几乎不产生布局。
 */

const clock = createPlaybackClock();

function Harness() {
  return (
    <div style={{ padding: 0, width: 320 }}>
      <div data-track="bar" style={{ position: "relative", width: 320, height: 10, background: "#222" }}>
        {/* 对照：旧写法 */}
        <div data-legacy-bar style={{ position: "absolute", top: 0, left: 0, height: 10, width: "0%", background: "#80bbdf" }} />
        <PlaybackProgress clock={clock} duration={100} preview={null}
          style={{ position: "absolute", top: 0, left: 0, height: 10, background: "#7C5CFF" }} />
      </div>
      <div data-track="dot" style={{ position: "relative", width: 320, height: 20, background: "#111" }}>
        {/* 对照：旧写法（left:%） */}
        <div data-legacy-dot style={{ position: "absolute", top: "50%", left: "0%", width: 10, height: 10,
          transform: "translate(-50%, -50%)", background: "#999" }} />
        <PlaybackProgress clock={clock} duration={100} preview={null} position
          style={{ position: "absolute", top: "50%", width: 10, height: 10, transform: "translate(-50%, -50%)", background: "#fff" }} />
      </div>
    </div>
  );
}

type Probe = {
  legacyTick: (pct: number) => void;
  newTick: (pct: number) => void;
  geometry: () => Record<string, string>;
};

const legacyBar = () => document.querySelector<HTMLElement>("[data-legacy-bar]")!;
const legacyDot = () => document.querySelector<HTMLElement>("[data-legacy-dot]")!;

Object.assign(window, {
  __progressProbe: {
    /* 旧实现：直接改 width / left，与 3.1.2 的 React style 写的是同样两个属性 */
    legacyTick: (pct) => {
      legacyBar().style.width = `${pct}%`;
      legacyDot().style.left = `${pct}%`;
    },
    /* 新实现：只发布 clock 值，组件内部走 scaleX / translate3d */
    newTick: (pct) => { clock.publish(pct); },
    geometry: () => {
      const bar = document.querySelector<HTMLElement>('[data-track="bar"] > div:last-child')!;
      const dotWrapper = document.querySelector<HTMLElement>('[data-track="dot"] > div:last-child')!;
      const dot = dotWrapper.firstElementChild as HTMLElement;
      return {
        barWidth: getComputedStyle(bar).width,
        barTransform: getComputedStyle(bar).transform,
        barTransition: getComputedStyle(bar).transitionProperty,
        dotWrapperTransform: getComputedStyle(dotWrapper).transform,
        dotLeft: getComputedStyle(dot).left,
        legacyBarWidth: getComputedStyle(legacyBar()).width,
        legacyDotLeft: getComputedStyle(legacyDot()).left,
      };
    },
  } satisfies Probe,
});

createRoot(document.querySelector("#root")!).render(<Harness />);
