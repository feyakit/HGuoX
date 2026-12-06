import { createRoot } from "react-dom/client";
import { useCallback, useEffect, useMemo, useState } from "react";
import { Masonry, MediaCard, RankRow } from "../src/shared/ui/cards";
import { Img } from "../src/shared/ui/ui";
import { Modal } from "../src/shared/ui/ios/overlays";
import type { VideoCard } from "../src/shared/api/types";
import "../src/index.css";

/* v3.1.3 组 F/G 的量测夹具（只在 harness 里跑，不进产物）。
   mode=grid      60 张卡的长列表：滚动帧时间 / 长任务 / 卡片渲染次数
   mode=overlay   全屏视频 + 弹层：弹层打开时背后视频的帧时间
   mode=skeleton  骨架块：shimmer 扫光前后对比图
   mode=rank      榜单行：content-visibility 的滚动位置是否跳变 */

const MODE = new URLSearchParams(location.search).get("mode") ?? "grid";
const COUNT = Number(new URLSearchParams(location.search).get("n") ?? 60);

const base = {
  tags: ["都市", "逆袭"], author: { name: "作者" }, hot: 187000, like_count: 0, collect_count: 0,
  comment_count: 0, total_episodes: 0, episode_count: 12, score: 8.6, is_finished: false,
} as unknown as VideoCard;

const videos: VideoCard[] = Array.from({ length: COUNT }, (_, i) => ({
  ...base,
  id: i + 1,
  title: `测试剧集 ${i + 1}`,
  cover: `https://poster.hguox.test/p${(i % 6) + 1}.jpg`,
  is_original: i % 7 === 0 ? 1 : 0,
  is_hot: i % 5 === 0 ? 1 : 0,
} as VideoCard));

const rankItems = Array.from({ length: COUNT }, (_, i) => ({
  rank: i + 1, video_id: i + 1, title: `榜单条目 ${i + 1}`, cover: `https://poster.hguox.test/p${(i % 6) + 1}.jpg`,
  tags: ["都市", "逆袭", "甜宠"], score: 8.6, cate_name: "都市", episode_count: 12, metric_value: 1000 - i, metric_label: "热度",
}));

function GridBench() {
  const [tick, setTick] = useState(0);
  /* 刻意用内联箭头：真实页面（Discover / Category / Search）就是这么传的，
     这就是「memo 到底有没有用」的真实条件。 */
  const open = useCallback(() => {}, []);
  useEffect(() => {
    (window as any).__bench = {
      bump: (times = 1) => { for (let i = 0; i < times; i += 1) setTick(t => t + 1); },
      tick,
      counts: () => ({ ...(window as any).__cardRenders }),
    };
  });
  return (
    <div className="ios-page" style={{ position: "absolute", inset: 0, display: "flex", flexDirection: "column" }}>
      <div className="scroll-y" data-bench-scroller style={{ flex: 1, minHeight: 0 }}>
        <div style={{ height: 120 }} data-bench-top />
        <div style={{ padding: "0 16px" }}>
          <Masonry videos={videos} onOpen={open} wide={false} scopeKey="bench" />
        </div>
        <div style={{ height: 200 }} />
      </div>
    </div>
  );
}

function OverlayBench() {
  const [openState, setOpenState] = useState(false);
  useEffect(() => {
    (window as any).__bench = { open: () => setOpenState(true), close: () => setOpenState(false) };
  });
  return (
    <div className="ios-page" style={{ position: "fixed", inset: 0, overflow: "hidden" }}>
      <video id="bg-video" src="/bench-bg.mp4" autoPlay loop muted playsInline
        style={{ position: "absolute", inset: 0, width: "100%", height: "100%", objectFit: "cover" }} />
      <Modal open={openState} onClose={() => setOpenState(false)} label="筛选面板">
        <div className="ios-dialog-heading"><h2>筛选</h2></div>
        <p style={{ padding: "0 20px 20px", color: "#c9c9d4" }}>
          题材 · 都市 / 逆袭 / 甜宠 / 复仇 / 战神 / 神豪 / 重生 / 穿越
        </p>
        <div style={{ padding: "0 20px 24px", display: "grid", gap: 8 }}>
          {Array.from({ length: 6 }, (_, i) => (
            <span key={i} className="ios-filter-pill" style={{ display: "block" }}>{`条件 ${i + 1}`}</span>
          ))}
        </div>
      </Modal>
    </div>
  );
}

function RankBench() {
  const open = useCallback(() => {}, []);
  return (
    <div className="ios-page" style={{ position: "absolute", inset: 0, display: "flex", flexDirection: "column" }}>
      <div className="scroll-y" data-bench-scroller style={{ flex: 1, minHeight: 0 }}>
        <div style={{ padding: "16px" }}>
          {/* 结构与 Search.tsx 的「榜单」一致（hg-rank-row-v2 是产品里真正在用的那一份） */}
          <div className="flex flex-col gap-2.5" data-ui="rank-list">
            {rankItems.map(item => (
              <button key={item.video_id} className="ios-button hg-rank-row-v2" onClick={open}>
                <span className="hg-rank-idx">{String(item.rank).padStart(2, "0")}</span>
                <span className="hg-rank-thumb"><Img src={item.cover} alt="" /></span>
                <span className="flex-1 min-w-0">
                  <span className="block text-[14px] font-bold text-on truncate">{item.title}</span>
                  <span className="block mt-1 text-[11px] text-mut truncate">都市 · 逆袭 · 甜宠</span>
                </span>
              </button>
            ))}
          </div>
        </div>
      </div>
    </div>
  );
}

function SkeletonBench() {
  return (
    <div className="ios-page" style={{ padding: 16 }}>
      <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 14 }}>
        {Array.from({ length: 6 }, (_, i) => (
          <div key={i} className="shimmer" style={{ height: 228, borderRadius: 18 }} data-skel />
        ))}
      </div>
      <div className="shimmer" style={{ height: 64, marginTop: 16, borderRadius: 12 }} data-skel />
    </div>
  );
}

const view = MODE === "overlay" ? <OverlayBench /> : MODE === "skeleton" ? <SkeletonBench /> : MODE === "rank" ? <RankBench /> : <GridBench />;
createRoot(document.querySelector("#root")!).render(view);
