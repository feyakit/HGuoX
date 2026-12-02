/**
 * 应用内升级验收台（3.1.1：设置页「检查更新」→ 下载并安装，不跳浏览器）。
 *
 * 真的 Settings 页 + 真 CSS + 真 ToastHost，只 mock Tauri IPC 与 `hg:update-progress` 事件。
 * 平台由 UA 决定（`platform` 在模块加载时算出来），所以脚本要给安卓 / 桌面 / iOS 各开一个 context。
 *
 *   ?scenario=ok        下载成功（进度 20% → 55% → 100%，大小 12.3 MB）
 *   ?scenario=midway    第一次下载中途失败，第二次成功（验证重试）
 *   ?scenario=cancel    下载挂住，直到 `update_cancel` 被调用才 reject（验证取消）
 *   ?scenario=size      校验失败：「大小不符」
 *   ?scenario=sha       校验失败：「指纹不符」
 *   ?scenario=notapk    下载到的不是安装包
 *   ?scenario=perm      首次安装返回 need_permission（走「安装未知应用」引导）
 *   ?scenario=noupdate  release 与当前版本相同（没有更新）
 *   ?asset=0            Android 但这次 release 没给本平台出包（退回旧逻辑）
 *
 * 断言只看用户能看到的东西：行内 sub 文案、弹窗按钮文案、toast、以及真的调了哪些命令。
 */
import { createRoot } from "react-dom/client";
import { AppProvider } from "../src/shared/model/store";
import Settings from "../src/features/settings/Settings";
import { ToastHost } from "../src/shared/ui/ui";
import "../src/index.css";

const q = new URLSearchParams(location.search);
const SCENARIO = q.get("scenario") || "ok";
const HAS_ASSET = q.get("asset") !== "0";

const APK_BYTES = 12_845_056; // 12.25 MiB → 界面写 12.3 MB
const APK_URL = "https://github.com/feyakit/HGuoX/releases/download/v3.1.1/HGuoX-3.1.1-arm64.apk";
const APK_SHA = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const APK_PATH = "/data/user/0/com.dusk.player/cache/updates/HGuoX-3.1.1-arm64.apk";

type Call = { cmd: string; args: Record<string, unknown> };
const calls: Call[] = [];
const toasts: string[] = [];

/* 事件通道：listen() 会把回调注册进 transformCallback，脚本再按 id 派发 payload。 */
const callbacks = new Map<number, (event: unknown) => void>();
let nextCallback = 1;
let listenerId = 0;
let eventId = 0;
const emitProgress = (downloaded: number) => {
  const cb = callbacks.get(listenerId);
  if (!cb) return;
  cb({ event: "hg:update-progress", id: ++eventId, payload: { downloaded, total: APK_BYTES, done: downloaded >= APK_BYTES } });
};

const UPDATE = {
  current: "3.1.0",
  latest: SCENARIO === "noupdate" ? "3.1.0" : "3.1.1",
  tag: "v3.1.1",
  has_update: SCENARIO !== "noupdate",
  url: "https://github.com/feyakit/HGuoX/releases/tag/v3.1.1",
  name: "HGuoX 3.1.1",
  published_at: "2026-12-01T00:00:00Z",
  notes: "应用内升级",
  asset: HAS_ASSET ? { name: "HGuoX-3.1.1-arm64.apk", url: APK_URL, size: APK_BYTES, sha256: APK_SHA } : null,
};

let downloadAttempts = 0;
let installAttempts = 0;
let cancelRequested = false;

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function download(): Promise<unknown> {
  downloadAttempts += 1;
  const attempt = downloadAttempts;
  await sleep(30);
  emitProgress(Math.floor(APK_BYTES * 0.2));
  await sleep(40);
  emitProgress(Math.floor(APK_BYTES * 0.55));
  /* 停一下，让「下载中 55%」这段文案在 DOM 里待够，脚本才抓得到（真机上这里是几十秒） */
  await sleep(350);
  switch (SCENARIO) {
    case "midway":
      if (attempt === 1) throw "update_network: 下载中断（模拟断网）";
      emitProgress(APK_BYTES);
      return { path: APK_PATH, bytes: APK_BYTES, sha256: APK_SHA };
    case "cancel":
      /* 一直拖着，直到 update_cancel 落地 */
      for (let i = 0; i < 100 && !cancelRequested; i += 1) {
        emitProgress(Math.floor(APK_BYTES * 0.6));
        await sleep(20);
      }
      throw "update_cancelled: 已取消下载";
    case "size":
      throw "update_size_mismatch: 实际下载 1048576 字节 ≠ Release 声明 12845056 字节";
    case "sha":
      throw "update_sha256_mismatch: 指纹 abc ≠ Release 声明 def";
    case "notapk":
      throw "update_not_apk: 下载到的不是安装包（可能被拦截页替换）";
    default:
      emitProgress(APK_BYTES);
      return { path: APK_PATH, bytes: APK_BYTES, sha256: APK_SHA };
  }
}

async function invoke(cmd: string, args: Record<string, unknown> = {}) {
  calls.push({ cmd, args });
  switch (cmd) {
    case "check_update":
      return UPDATE;
    case "plugin:event|listen":
      listenerId = Number(args.handler);
      return 1;
    case "plugin:event|unlisten":
      listenerId = 0;
      return null;
    case "update_download":
      return download();
    case "update_cancel":
      cancelRequested = true;
      return null;
    case "update_cleanup":
      return null;
    case "update_install":
      installAttempts += 1;
      if (SCENARIO === "perm" && installAttempts === 1) return { status: "need_permission" };
      return { status: "launched" };
    case "open_url":
      return null;
    case "line_state":
      return { base: "https://fixture.invalid", default: "https://fixture.invalid", fixed: [], custom: false, manual: false };
    case "playback_log_status":
      return { enabled: false, path: null, error: null };
    case "app_boot":
      return { user: null, logged_in: false, base: "https://fixture.invalid" };
    case "debug_log":
    case "net_log":
      return null;
    default:
      return null;
  }
}

Object.assign(window, {
  __TAURI_INTERNALS__: {
    invoke,
    transformCallback: (cb: (event: unknown) => void) => {
      const id = nextCallback;
      nextCallback += 1;
      callbacks.set(id, cb);
      return id;
    },
    convertFileSrc: (p: string) => p,
  },
  __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
  __updFixture: { calls, toasts, update: UPDATE, reset: () => { calls.length = 0; toasts.length = 0; } },
});

/* toast 文案是用户可见的判据之一，直接截 store 的 push 不如从 DOM 里读；
   但失败场景要看「有没有出现某句提示」，所以顺带记一份。 */
const push = window.setInterval(() => {
  const slot = document.querySelector('[role="status"]');
  const text = slot?.textContent?.trim() || "";
  if (text && !toasts.includes(text)) toasts.push(text);
}, 30);
window.addEventListener("pagehide", () => window.clearInterval(push));

createRoot(document.querySelector("#root")!).render(
  <AppProvider>
    <Settings wide={false} onBack={() => {}} />
    <ToastHost />
  </AppProvider>,
);
