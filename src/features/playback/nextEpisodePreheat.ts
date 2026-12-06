/**
 * 下一集预热（3.1.4 组 E 第 2、3 步）。
 *
 * 为什么要有：`api_play` 的地址预取 v3.0.20 就有了（EpisodePlayer 里那条 prefetch effect），
 * 但它只把**地址**提前拿到手，媒体本身还得等切过去才开始要：master m3u8 → 变体清单 →
 * `#EXT-X-KEY` → 首个分片，四段往返全落在「切到下一集」那一刻。短剧一集也就 1–2 分钟，
 * 这四段往返就是用户眼里那一下黑屏转圈。
 *
 * 这里做的事：在**当前集快播完**的时候，按播放器接下来会用到的那条 URL 序列先走一遍，
 * 把字节打进本地代理（Rust `media.rs` 的 `PL_CACHE` / `SEG_CACHE`）里。
 * 关键是**URL 必须逐字等于播放器稍后会请求的 URL**（同一 `u=` 参数），否则缓存键对不上，
 * 白热一场 —— 所以这里只顺着代理改写后的清单里的 URI 往下走，不自己拼地址。
 *
 * 三条纪律：
 * ① 只在真正在播（playingKey 跟上、未暂停、页面可见、非省流量模式）时热；
 * ② 同一集只热一次（attempted 集合），且全局限速，避免频繁 seek 反复触发；
 * ③ 任何失败都静默（只写 debug.log），绝不 toast、绝不影响当前集播放。
 */
import { LOCAL, logLine, playlist } from "../../shared/api/api";

/** 播到「还剩这么多秒」时开始热。短剧一集 1–2 分钟，18s 够热完（实测 3 段往返 ~1.5s）。 */
export const PREHEAT_LEAD_SECONDS = 18;
/** 两次尝试之间的最小间隔：拖动进度条在片尾来回蹭时不至于连发。 */
const ATTEMPT_COOLDOWN_MS = 1500;
/** 单次预热的整体超时：链路慢就放弃，别挂着占带宽。 */
const PREHEAT_TIMEOUT_MS = 12_000;

export type HlsVariant = { uri: string; width: number; height: number; bandwidth: number };
export type MediaEntry = { map: string; key: string; first: string };

const attr = (line: string, name: string): string => {
  const m = new RegExp(`${name}=("[^"]*"|[^,]*)`).exec(line);
  if (!m) return "";
  return m[1].replace(/^"|"$/g, "").trim();
};
const absolute = (base: string, uri: string): string => {
  try { return new URL(uri, base).toString(); } catch { return uri; }
};
const firstUriLine = (lines: string[], from: number): string => {
  for (let i = from; i < lines.length; i += 1) {
    const line = lines[i].trim();
    if (line && !line.startsWith("#")) return line;
  }
  return "";
};

/** 解析 master 清单里的变体。不是 master（没有 `#EXT-X-STREAM-INF`）就返回空数组。 */
export function parseVariants(master: string, base: string): HlsVariant[] {
  const lines = master.split(/\r?\n/);
  const out: HlsVariant[] = [];
  lines.forEach((raw, i) => {
    if (!raw.startsWith("#EXT-X-STREAM-INF")) return;
    const uri = firstUriLine(lines, i + 1);
    if (!uri) return;
    const [w, h] = attr(raw, "RESOLUTION").split("x").map((v) => Number.parseInt(v, 10));
    out.push({
      uri: absolute(base, uri),
      width: Number.isFinite(w) ? w : 0,
      height: Number.isFinite(h) ? h : 0,
      bandwidth: Number.parseInt(attr(raw, "BANDWIDTH"), 10) || 0,
    });
  });
  return out;
}

/**
 * 按「舞台像素 × devicePixelRatio」挑变体：取**能盖住目标高度**的最小一档，
 * 都不够就取最高的。挑高了对弱网是负担，挑低了切集首帧糊 —— 与 hls.js 起步档的取向一致。
 */
export function pickVariant(variants: HlsVariant[], targetPx: number): HlsVariant | null {
  if (!variants.length) return null;
  const byHeight = [...variants].sort((a, b) => a.height - b.height);
  if (!(targetPx > 0)) return byHeight[0];
  return byHeight.find((v) => v.height >= targetPx) || byHeight[byHeight.length - 1];
}

/** hls.js 默认 `abrEwmaDefaultEstimate`：起步档取「码率不超过它」的最高一档，都不超过就取最低一档。 */
const START_ESTIMATE_BPS = 500_000;

/**
 * 播放器**起步**会用的那一档 —— 与 `pickVariant`（按 dpr 挑）经常不是同一档：
 * hls.js 起步按保守估速选档（实测起步在最低档，播一两个分片后才升到 dpr 档）。
 * 首帧省下来的时间几乎全在这一档上，所以两种都热：先起步档（用户立刻要的），再 dpr 档（升档不二次卡）。
 */
export function startVariant(variants: HlsVariant[]): HlsVariant | null {
  if (!variants.length) return null;
  const byRate = [...variants].sort((a, b) => a.bandwidth - b.bandwidth);
  const affordable = byRate.filter((v) => !v.bandwidth || v.bandwidth <= START_ESTIMATE_BPS);
  return affordable.length ? affordable[affordable.length - 1] : byRate[0];
}

/** 从媒体清单里取 AES key 与首个分片的 URI（用清单里原样的地址，别自己拼）。 */
export function parseMediaEntry(playlistText: string, base: string): MediaEntry {
  const lines = playlistText.split(/\r?\n/);
  let key = "";
  for (const raw of lines) {
    if (raw.startsWith("#EXT-X-KEY") && /METHOD\s*=\s*AES-128/i.test(raw)) {
      const uri = attr(raw, "URI");
      if (uri) { key = absolute(base, uri); break; }
    }
  }
  const mapAttr = lines.find((raw) => raw.startsWith("#EXT-X-MAP")) || "";
  const mapUri = mapAttr ? attr(mapAttr, "URI") : "";
  const first = firstUriLine(lines, 0);
  return {
    map: mapUri ? absolute(base, mapUri) : "",
    key,
    first: first ? absolute(base, first) : "",
  };
}

export type PreheatPlan = { master: string; variants: HlsVariant[]; picked: HlsVariant | null; entry: MediaEntry };

type Deps = {
  /** 写 debug.log；默认走 api 的 logLine */
  log?: (msg: string) => void;
  /** 舞台渲染高度 × devicePixelRatio */
  targetPx: () => number;
  /** 允许预热吗（在播 / 未暂停 / 页面可见） */
  allowed: () => boolean;
};

export type Preheater = {
  /** 当前集播到片尾 N 秒内时由播放器调用；同一集只生效一次 */
  maybeWarm: (input: { key: string; streamUrl: string }) => void;
  /** 清空 attempted（换剧 / 换账号 / 换线路时用） */
  reset: () => void;
  /** 已尝试过的 key（测试与日志用） */
  attempted: () => string[];
};

/** iOS/macOS 的媒体基址是自定义 scheme（`hg://`），JS 里 fetch 不管用，整条预热跳过。 */
const FETCHABLE = LOCAL.startsWith("http");

export function createPreheater(deps: Deps): Preheater {
  const attempted = new Set<string>();
  const log = deps.log || logLine;
  let lastAttempt = 0;
  let inflight: AbortController | null = null;

  const fetchText = async (url: string, signal: AbortSignal) => {
    const res = await fetch(url, { cache: "force-cache", signal });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return res.text();
  };

  /** 热一档变体：清单 → EXT-X-MAP → AES key → 首片，顺序与 hls.js 真正的请求顺序一致。 */
  const warmVariant = async (listUrl: string, listText: string | null, signal: AbortSignal) => {
    const uri = listUrl;
    const text = listText ?? await fetchText(uri, signal);
    const entry = parseMediaEntry(text, uri);
    if (entry.map) await fetch(entry.map, { cache: "force-cache", signal }).catch(() => {});
    if (entry.key) await fetch(entry.key, { cache: "force-cache", signal }).catch(() => {});
    if (!entry.first) throw new Error("清单里没有分片");
    await fetch(entry.first, { cache: "force-cache", signal }).then((r) => r.arrayBuffer()).catch(() => {});
    return { uri, map: !!entry.map, key: !!entry.key };
  };

  const warm = async (streamUrl: string, signal: AbortSignal) => {
    const started = Date.now();
    const masterUrl = playlist(streamUrl);
    const masterText = await fetchText(masterUrl, signal);
    const variants = parseVariants(masterText, masterUrl);
    /* 单码率/已是媒体清单：没有变体，就按 master 这一份直接热。 */
    if (!variants.length) {
      const one = await warmVariant(masterUrl, masterText, signal);
      log(`[preheat] warm ok single map=${one.map ? "y" : "n"} key=${one.key ? "y" : "n"} ms=${Date.now() - started}`);
      return;
    }
    const start = startVariant(variants);
    const picked = pickVariant(variants, deps.targetPx());
    /* 起步档先热（用户切过去立刻要的就是它），再热 dpr 档防升档二次等待。 */
    const first = await warmVariant(start!.uri, null, signal);
    if (picked && picked.uri !== start!.uri) await warmVariant(picked.uri, null, signal).catch(() => null);
    log(`[preheat] warm ok start=${start!.height} dpr=${picked?.height ?? 0} map=${first.map ? "y" : "n"} key=${first.key ? "y" : "n"} ms=${Date.now() - started}`);
  };

  return {
    maybeWarm({ key, streamUrl }) {
      if (!FETCHABLE || !streamUrl) return;
      if (attempted.has(key)) return;
      if (Date.now() - lastAttempt < ATTEMPT_COOLDOWN_MS) return;
      if (!deps.allowed()) return;
      const connection = (navigator as Navigator & { connection?: { saveData?: boolean } }).connection;
      if (connection?.saveData) return;
      attempted.add(key);
      lastAttempt = Date.now();
      inflight?.abort();
      const controller = new AbortController();
      inflight = controller;
      const timer = window.setTimeout(() => controller.abort(), PREHEAT_TIMEOUT_MS);
      warm(streamUrl, controller.signal)
        .catch((e) => { if (!controller.signal.aborted) log(`[preheat] skip ${(e as Error).message}`); })
        .finally(() => window.clearTimeout(timer));
    },
    reset() {
      attempted.clear();
      inflight?.abort();
      inflight = null;
      lastAttempt = 0;
    },
    attempted: () => [...attempted],
  };
}
