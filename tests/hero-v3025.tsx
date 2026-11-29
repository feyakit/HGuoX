/* hero 剧名 / 首屏性能验收台（W123 · v3.0.25）。
 *
 * 与 `tests/hero-count.tsx` 同一套挂载方式（整棵树 + IPC 夹具），只多了三个开关：
 *   ?banners=8&titles=0      官网 8 条且**全缺剧名**（剧名靠 api_home_details 补）
 *   ?feed=0                  首屏 feed 返回 0 条（网络抖动 / 首屏没回来）
 *   ?dfail=1                 api_home_details 失败（拿不到剧名）
 *   ?ddelay=260              剧名补全的延迟
 *
 * 性能口径（`window.heroPerf`）：
 *   · `start()/stop()`：requestAnimationFrame 采样，给帧间隔 p50/p95/max 与 >32ms 长帧数；
 *   · `images()`：hero 里每张 <img> 的 loading 属性 / 是否已解码到显存；
 *   · `layers()` 走 CDP（脚本侧），这里只给 DOM 侧计数。
 */
import React from "react";
import { createRoot } from "react-dom/client";
import App from "../src/app/App";
import StartupGate from "../src/app/startup/LaunchAnimation";
import { AppProvider } from "../src/shared/model/store";
import { armBootBudget } from "../src/shared/api/api";
import "../src/index.css";

type Args = Record<string, unknown>;

const q = new URLSearchParams(location.search);
const BANNERS = Math.max(0, Math.min(20, Number(q.get("banners") ?? 8) || 0));
const DELAY = Math.max(0, Number(q.get("delay") ?? 0) || 0);
const DDELAY = Math.max(0, Number(q.get("ddelay") ?? 260) || 0);
const TITLES = q.get("titles") === "1";
const FEED = Math.max(0, Number(q.get("feed") ?? 6) || 0);
const DFAIL = q.get("dfail") === "1";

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
  if (timeline.length > 800) timeline.shift();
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
  if (cmd === "api_feed") return wait(220).then(() => feedCards(FEED));
  if (cmd === "api_home") {
    return wait(DELAY).then(() => {
      fixture.bannerResolvedAt = at();
      return homePayload();
    });
  }
  if (cmd === "api_home_details") {
    const ids = (args.ids as number[]) ?? [];
    fixture.detailsCalls.push({ ids, at: at() });
    if (DFAIL) return wait(DDELAY).then(() => Promise.reject("fixture: api_home_details 故意失败"));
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

/* ── 帧时间采样：只在 start()/stop() 之间记录 ── */
const perf = {
  frames: [] as number[],
  sampling: false,
  probe: null as HTMLDivElement | null,
  /* headless 里没有 damage 就不产帧，rAF 会被掐成个位数：挂一个纯合成层的小动画
     （1s transform 循环）逼合成器每帧出图，帧间隔才量得准。改前改后同一段代码。 */
  start() {
    this.frames = [];
    this.sampling = true;
    const node = document.createElement("div");
    node.setAttribute("data-perf-probe", "");
    node.style.cssText = "position:fixed;left:0;top:0;width:1px;height:1px;opacity:0.01;pointer-events:none;animation:hgperf 1s linear infinite;";
    const style = document.createElement("style");
    style.textContent = "@keyframes hgperf{from{transform:translate3d(0,0,0)}to{transform:translate3d(1px,0,0)}}";
    node.appendChild(style);
    document.body.appendChild(node);
    this.probe = node;
    requestAnimationFrame((ts) => this.loop(ts));
  },
  stop() {
    this.sampling = false;
    this.probe?.remove();
    this.probe = null;
  },
  /* 必须用 rAF 回调自带的时间戳：在里面再取 performance.now() 等于「排帧时刻减排帧时刻」，
     量出来恒为 0（上一版就是这么错的）。 */
  loop(last: number) {
    if (!this.sampling) return;
    requestAnimationFrame((ts) => {
      if (!this.sampling) return;
      this.frames.push(ts - last);
      this.loop(ts);
    });
  },
  stats() {
    const rows = this.frames.filter((v) => v > 0).sort((a, b) => a - b);
    const pick = (p: number) => (rows.length ? Math.round(rows[Math.min(rows.length - 1, Math.floor(rows.length * p))] * 10) / 10 : 0);
    return {
      frames: rows.length,
      p50: pick(0.5),
      p95: pick(0.95),
      max: rows.length ? Math.round(rows[rows.length - 1] * 10) / 10 : 0,
      over32: rows.filter((v) => v > 32).length,
      over50: rows.filter((v) => v > 50).length,
      avg: rows.length ? Math.round((rows.reduce((a, b) => a + b, 0) / rows.length) * 10) / 10 : 0,
    };
  },
};

const fixture = {
  history,
  errors,
  timeline,
  perf,
  ready: false,
  detailsCalls: [] as { ids: number[]; at: number }[],
  config: { banners: BANNERS, delay: DELAY, ddelay: DDELAY, titles: TITLES, feed: FEED, dfail: DFAIL },
  bannerResolvedAt: 0,
  at,
  snapshot() {
    const shell = document.querySelector(".hg-spotlight-shell");
    const viewport = document.querySelector(".hg-spotlight-viewport");
    const track = document.querySelector(".hg-spotlight-track");
    const card = document.querySelector('.hg-spotlight-slide[data-active="true"] .ios-button.hg-spotlight') ?? document.querySelector(".ios-button.hg-spotlight");
    const slides = [...document.querySelectorAll(".hg-spotlight-slide")];
    const bars = document.querySelectorAll(".hg-spotlight-bar");
    const counter = document.querySelector(".hg-spotlight-count");
    const heroImgs = [...document.querySelectorAll(".hg-spotlight-slide img")] as HTMLImageElement[];
    return {
      t: at(),
      skeleton: !!document.querySelector("[data-hero-skeleton]"),
      slides: slides.length,
      active: slides.findIndex((el) => el.getAttribute("data-active") === "true"),
      bars: bars.length,
      barsCompact: !!document.querySelector(".hg-spotlight-bars.is-compact"),
      barsOn: [...bars].findIndex((el) => (el as HTMLElement).dataset.on === "true"),
      counterText: (counter?.textContent ?? "").replace(/\s+/g, " ").trim(),
      titles: slides.map((s) => (s.querySelector(".hg-spotlight-title")?.textContent ?? "").trim()),
      subs: slides.map((s) => (s.querySelector(".hg-spotlight-sub")?.textContent ?? "").replace(/\s+/g, " ").trim()),
      kickers: slides.map((s) => (s.querySelector(".hg-spotlight-kicker")?.textContent ?? "").replace(/\s+/g, " ").trim()),
      /* 只有「真拿到剧名」才算填上：占位文案不算 */
      titlesFilled: slides.map((s) => (s.querySelector(".hg-spotlight-title")?.textContent ?? "").trim()).filter((t) => t && t !== "官网主推").length,
      eagerImgs: heroImgs.filter((img) => img.loading === "eager").length,
      lazyImgs: heroImgs.filter((img) => img.loading === "lazy").length,
      decodedImgs: heroImgs.filter((img) => img.complete && img.naturalWidth > 0).length,
      /* 解码后 RGBA 显存估算：只算真的解出来的图（8 张全 eager 时这个数是改前的痛点） */
      decodedPx: heroImgs.reduce((sum, img) => sum + (img.complete ? img.naturalWidth * img.naturalHeight : 0), 0),
      decodedSizes: heroImgs.map((img) => (img.complete ? `${img.naturalWidth}x${img.naturalHeight}` : "-")),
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
      trackWillChange: track ? getComputedStyle(track as HTMLElement).willChange : "",
      nonActiveTransform: (() => {
        const slide = slides.find((el) => el.getAttribute("data-active") === "false");
        const img = slide?.querySelector("img");
        return img ? getComputedStyle(img).transform : "";
      })(),
    };
  },
  resetTimeline() { timeline.length = 0; },
  heroPerf: perf,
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
