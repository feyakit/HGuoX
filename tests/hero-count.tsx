/* hero 张数 / 几何验收台（W118 · v3.0.23）。
 *
 * 真机现场（小米九 3.0.22）：进页 hero 3 部 → 下拉刷新 8 部，而且 hero 变窄。
 * 这里按 `src/main.tsx` 的真实挂载方式把整棵树挂起来（只把 Tauri IPC 换成夹具），
 * banners 的**条数 / 到达延迟 / 是否自带剧名**由 URL 参数控制：
 *
 *   ?banners=8&delay=0&titles=0   → 官网 8 条、立即到、标题为空（剧名要阶段二补全）
 *   ?banners=3&delay=0            → 官网 3 条
 *   ?banners=0                    → 官网返回 0 条（走口碑榜回退）
 *   ?banners=8&delay=1500         → 官网 1.5s 后才到（首帧只能出骨架）
 *
 * `window.heroFixture` 暴露给 `scripts/test-hero-count.mjs`：DOM 度量、首帧时间线、
 * api_home 调用次数（证明"下拉刷新真的打了一枪 force"）。
 */
import React from "react";
import { createRoot } from "react-dom/client";
import App from "../src/app/App";
import StartupGate from "../src/app/startup/LaunchAnimation";
import { AppProvider } from "../src/shared/model/store";
import { armBootBudget, api } from "../src/shared/api/api";
import "../src/index.css";

type Args = Record<string, unknown>;

const q = new URLSearchParams(location.search);
const BANNERS = Math.max(0, Math.min(20, Number(q.get("banners") ?? 8) || 0));
const DELAY = Math.max(0, Number(q.get("delay") ?? 0) || 0);
/* 剧名补全（阶段二）的延迟：把「banners 已到、剧名还没补」的窗口拉长，
   用来取证「旧代码在这个窗口里只有 3 部（被无剧名过滤掉），补全一到就变 8 部」。 */
const DDELAY = Math.max(0, Number(q.get("ddelay") ?? 260) || 0);
const TITLES = q.get("titles") === "1";

const at = () => Math.round(performance.now());
const history: { cmd: string; args: Args; at: number }[] = [];
const errors: string[] = [];

const feedCards = (count: number) => ({
  items: Array.from({ length: count }, (_, index) => ({
    id: 900 + index,
    title: `默认流剧 ${index + 1}`,
    cover: `https://pic.invalid/poster-${900 + index}.jpg`,
    tags: ["都市"],
    score: 8.2 - index * 0.1,
    hot: 1000 - index,
    episode_count: 12,
    total_episodes: 12,
    is_finished: true,
    is_original: 0,
    is_hot: index === 0 ? 1 : 0,
    like_count: 10,
    comment_count: 2,
    collect_count: 3,
  })),
  pagination: { page: 1, pages: 1, size: 21, total: count },
});

/** 官网 /api/home：banners 条数可变；`title` 决定「剧名是否随 banner 一起来」 */
const homePayload = () => ({
  source: "api/home",
  banners: Array.from({ length: BANNERS }, (_, index) => ({
    id: index + 1,
    video_id: 13781 + index,
    image: `/upload_01/banner-${index}.jpg`,
    image_url: `https://pic.invalid/banner-${index}.jpg`,
    score: 9.1 - index * 0.1,
    desc: `官网主推 ${index + 1}`,
    title: TITLES ? `官网横幅剧 ${index + 1}` : null,
    tags: TITLES ? ["逆袭"] : null,
    episode_count: TITLES ? 24 : null,
    total_episodes: TITLES ? 24 : null,
    is_finished: TITLES ? false : null,
  })),
});

const wait = (ms: number) => new Promise<void>((resolve) => window.setTimeout(resolve, ms));

/** 时间线：每 50ms 记一次 hero 的「张数 / 是否骨架 / 外框高度」，用来抓首帧跳动 */
const timeline: { t: number; slides: number; skeleton: boolean; h: number; w: number; active: number }[] = [];
const sample = () => {
  const slides = document.querySelectorAll(".hg-spotlight-slide").length;
  const skeleton = !!document.querySelector("[data-hero-skeleton]");
  const shell = document.querySelector(".hg-spotlight-shell") as HTMLElement | null;
  const rect = shell?.getBoundingClientRect();
  const active = [...document.querySelectorAll(".hg-spotlight-slide")].findIndex((el) => el.getAttribute("data-active") === "true");
  timeline.push({
    t: at(), slides, skeleton, active,
    h: Math.round((rect?.height ?? 0) * 100) / 100,
    w: Math.round((rect?.width ?? 0) * 100) / 100,
  });
  if (timeline.length > 600) timeline.shift();
};

function handle(cmd: string, args: Args): Promise<unknown> {
  switch (cmd) {
    case "app_boot":
      return Promise.resolve({ user: null, logged_in: false, base: "https://fixture.invalid" });
    case "debug_log":
    case "net_log":
      return Promise.resolve();
    case "net_boot_budget":
      return Promise.resolve(args.ms ?? 0);
    case "line_state":
      return Promise.resolve({
        base: "https://fixture.invalid",
        default: "https://huangguoai.com",
        fixed: [],
        custom: false,
        manual: false,
      });
    case "line_failover":
    case "line_failover_next":
      return Promise.resolve({ switched: false, base: "", reason: "all-down" });
    case "net_diag":
      return Promise.resolve({});
    case "app_self_test":
      return Promise.resolve({ ok: true });
    case "plugin:event|listen":
    case "plugin:event|unlisten":
      return Promise.resolve(1);
    default:
      break;
  }
  if (cmd === "api_feed") return wait(220).then(() => feedCards(6));
  if (cmd === "api_home") {
    return wait(DELAY).then(() => {
      fixture.bannerResolvedAt = at();
      return homePayload();
    });
  }
  if (cmd === "api_home_details") {
    const ids = (args.ids as number[]) ?? [];
    return wait(DDELAY).then(() => ({
      items: ids.map((id) => ({
        video_id: id,
        title: `补全剧名 ${id}`,
        tags: ["悬疑"],
        episode_count: 24,
        total_episodes: 24,
        is_finished: false,
        cover: null,
      })),
    }));
  }
  if (cmd === "api_video") {
    const id = Number(args.id);
    return wait(120).then(() => ({
      id,
      title: `详情 ${id}`,
      cover: `https://pic.invalid/poster-${id}.jpg`,
      tags: ["都市"],
      episode_count: 12,
      total_episodes: 12,
      is_finished: true,
      description: "",
      category: "短剧",
      episodes: [],
    }));
  }
  if (cmd === "api_rank") return wait(120).then(() => ({ type: String(args.kind ?? ""), items: [] }));
  if (cmd === "api_original_videos") return wait(120).then(() => ({ ...feedCards(2), items: [] }));
  if (cmd === "api_topics") return wait(120).then(() => ({ items: [] }));
  if (cmd === "api_tags") return wait(120).then(() => ({ categories: [] }));
  if (cmd === "api_hot_tags") return wait(120).then(() => ({ items: [] }));
  if (cmd === "api_me") return wait(120).then(() => ({ user: null }));
  errors.push(`未预期的 IPC：${cmd} ${JSON.stringify(args)}`);
  return Promise.reject(`Unexpected IPC: ${cmd}`);
}

const rectOf = (el: Element | null) => {
  if (!el) return null;
  const r = el.getBoundingClientRect();
  const cs = getComputedStyle(el as HTMLElement);
  return {
    x: Math.round(r.x * 100) / 100,
    y: Math.round(r.y * 100) / 100,
    w: Math.round(r.width * 100) / 100,
    h: Math.round(r.height * 100) / 100,
    radius: cs.borderTopLeftRadius,
  };
};

const fixture = {
  history,
  errors,
  timeline,
  ready: false,
  config: { banners: BANNERS, delay: DELAY, titles: TITLES },
  bannerResolvedAt: 0,
  at,
  /** 当前 hero 的完整几何 + 张数 + 溢出检查 */
  snapshot() {
    const shell = document.querySelector(".hg-spotlight-shell");
    const viewport = document.querySelector(".hg-spotlight-viewport");
    const track = document.querySelector(".hg-spotlight-track");
    /* 量**当前这一张**（轮播到第 N 张时第一张已经在视口外，量它没有意义） */
    const card = document.querySelector('.hg-spotlight-slide[data-active="true"] .ios-button.hg-spotlight') ?? document.querySelector(".ios-button.hg-spotlight");
    const slides = document.querySelectorAll(".hg-spotlight-slide");
    const bars = document.querySelectorAll(".hg-spotlight-bar");
    const counter = document.querySelector(".hg-spotlight-count");
    return {
      t: at(),
      skeleton: !!document.querySelector("[data-hero-skeleton]"),
      slides: slides.length,
      active: [...slides].findIndex((el) => el.getAttribute("data-active") === "true"),
      bars: bars.length,
      barsCompact: !!document.querySelector(".hg-spotlight-bars.is-compact"),
      barsOn: [...bars].findIndex((el) => (el as HTMLElement).dataset.on === "true"),
      counterText: (counter?.textContent ?? "").replace(/\s+/g, " ").trim(),
      titles: [...slides].map((s) => (s.querySelector(".hg-spotlight-title")?.textContent ?? "").trim()),
      shell: rectOf(shell),
      viewport: rectOf(viewport),
      card: rectOf(card),
      cardRadius: card ? getComputedStyle(card).borderTopLeftRadius : null,
      trackScrollW: track ? track.scrollWidth : 0,
      viewportClientW: viewport ? (viewport as HTMLElement).clientWidth : 0,
      docScrollW: document.documentElement.scrollWidth,
      innerW: window.innerWidth,
      heroRatioVar: viewport ? getComputedStyle(viewport as HTMLElement).getPropertyValue("--hg-hero-ratio").trim() : "",
      apiHomeCalls: history.filter((row) => row.cmd === "api_home").length,
    };
  },
  resetTimeline() { timeline.length = 0; },
};

Object.assign(window, {
  heroFixture: fixture,
  __TAURI_INTERNALS__: {
    invoke(cmd: string, args: Args = {}) {
      history.push({ cmd, args, at: at() });
      return handle(cmd, args);
    },
    transformCallback: () => 0,
  },
});

window.setInterval(sample, 50);

function Boot() {
  fixture.ready = true;
  return <App />;
}

createRoot(document.getElementById("root")!).render(
  <StartupGate>
    <AppProvider>
      <Boot />
    </AppProvider>
  </StartupGate>,
);

armBootBudget();
