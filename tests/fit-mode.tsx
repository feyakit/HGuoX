/**
 * 播放页「画面模式」验收台（3.1.2）：真 EpisodePlayer + 真 store + 真 CSS，只 mock Tauri IPC。
 *
 * 与 tests/player-modes.html 的区别：这里不桩 videoWidth/Height。片源走 `${LOCAL}/seg?...`，
 * 而 playbackSource() 把 /seg 判成 native 直连（engine=native、url 原样），所以脚本侧用
 * Playwright route 供一段真 VP9 webm，video 真的解码、真的有画面 —— 「cover 裁掉左右 / contain
 * 上下留边」可以直接在截图上量，不靠打桩元数据。
 *
 *   ?src=port|land   片源 1080×1920 / 1920×1080（决定 route 供哪一段）
 *   ?eps=N           集数（验「切集不重置」要有 ≥2 集）
 *   ?vids=N          播放列表长度（验「切剧不重置」要有 ≥2 部）
 *   ?endless=1       抖音/连播模式（上滑 = 下一部剧，验「切剧不重置」走这条真实路径）
 *   ?glow=0          关掉黑边微光（AmbientGlow）—— 量「黑边是否纯黑」时用；
 *                    默认开着，与真机观感一致（微光会把画面颜色淡淡铺到黑边上）
 */
import React from "react";
import { createRoot } from "react-dom/client";
import EpisodePlayer from "../src/features/playback/EpisodePlayer";
import { runBack } from "../src/shared/lib/back";
import { AppProvider, useStore } from "../src/shared/model/store";
import { ToastHost } from "../src/shared/ui/ui";
import { LOCAL } from "../src/shared/api/api";
import "../src/index.css";

const q = new URLSearchParams(location.search);
const SRC = q.get("src") === "land" ? "land" : "port";
const EPS = Math.max(1, Number(q.get("eps") || 3));
const VIDS = Math.max(1, Number(q.get("vids") || 1));
const ENDLESS = q.get("endless") === "1";
const GLOW = q.get("glow") !== "0";
const CUR_ID = 991;
const IDS = Array.from({ length: VIDS }, (_, i) => CUR_ID + i);

/** /seg = native 直连（playbackSource 的 direct 分支），脚本 route 这段 URL 就行 */
const PLAY_SRC = `${LOCAL}/seg?u=${SRC}`;

const video = (id: number, title: string) => ({
  id, title, cover: "", tags: [], score: 0, episode_count: EPS, total_episodes: EPS,
  is_finished: 1, is_original: 0, is_hot: 0, like_count: 0, comment_count: 0, collect_count: 0, description: "",
});
const DETAIL = {
  ...video(CUR_ID, "验收剧集"),
  episodes: Array.from({ length: EPS }, (_, i) => ({ ep_num: i + 1, title: `第${i + 1}集`, duration: 60, status: 1 })),
  author: { id: 1, name: "验收作者" },
  counts: { like: 0, collect: 0, comment: 0, hot: 0 },
};

const calls: { cmd: string; args: Record<string, unknown> }[] = [];
const invoke = (cmd: string, args: Record<string, unknown> = {}) => {
  calls.push({ cmd, args });
  if (cmd === "app_boot") return Promise.resolve({ user: { id: 7, nickname: "验收" }, logged_in: true, base: "https://fixture.invalid" });
  if (cmd === "debug_log" || cmd === "playback_log_write") return Promise.resolve();
  if (cmd === "playback_log_status") return Promise.resolve({ enabled: false, path: null, error: null });
  if (cmd === "api_video") return Promise.resolve({ ...DETAIL, id: Number(args.id ?? CUR_ID), title: `验收剧集${args.id ?? CUR_ID}` });
  if (cmd === "api_play") return Promise.resolve({
    id: Number(args.id ?? CUR_ID), ep_num: Number(args.ep ?? 1), duration: 60, title: "验收剧集",
    video_url: "", streams: { main: PLAY_SRC },
  });
  if (cmd === "api_like") return Promise.resolve({ ok: true });
  if (cmd === "api_related") return Promise.resolve({ items: [] });
  if (cmd === "api_feed") return Promise.resolve({ items: [], pagination: { page: 1, pages: 0 } });
  return Promise.resolve(null);
};

/* headless 里视频永远「暂停」：把暂停态与 play/pause 计数换掉，事件链走真的。
   初始按正在播放 —— 暂停态会在正中渲染「继续播放」按钮，污染 tap 落点。 */
const media = { play: 0, pause: 0, paused: false };
(() => {
  try {
    Object.defineProperty(HTMLMediaElement.prototype, "paused", {
      configurable: true,
      get() { return media.paused; },
    });
    const play = HTMLMediaElement.prototype.play;
    const pause = HTMLMediaElement.prototype.pause;
    HTMLMediaElement.prototype.play = function (...a: unknown[]) { media.play += 1; media.paused = false; return (play && play.apply(this, a as [])) || Promise.resolve(); };
    HTMLMediaElement.prototype.pause = function (...a: unknown[]) { media.pause += 1; media.paused = true; return pause && pause.apply(this, a as []); };
  } catch { /* ignore */ }
})();

Object.assign(window, { __TAURI_INTERNALS__: { invoke }, fitModeFixture: { calls, media }, __runBack: runBack });

/** 关微光 / 读 store 的小驱动（量黑边时不用去点设置页） */
function Driver() {
  const setAmbientGlow = useStore().setAmbientGlow;
  React.useEffect(() => { if (!GLOW) setAmbientGlow(false); }, [setAmbientGlow]);
  return null;
}

function Page() {
  return (
    <AppProvider>
      <div style={{ position: "relative", width: "100%", height: "100%", background: "#000" }}>
        <EpisodePlayer
          videoIds={IDS} startIndex={0} title="验收剧集" mode="context"
          endless={ENDLESS} kind="video" active bottomInset={0}
          onBack={() => { (window as unknown as { __back: number }).__back = ((window as unknown as { __back?: number }).__back || 0) + 1; }}
        />
      </div>
      <Driver />
      <ToastHost />
    </AppProvider>
  );
}

createRoot(document.querySelector("#root")!).render(<Page />);
