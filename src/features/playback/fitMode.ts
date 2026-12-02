import { readStorage, STORAGE_KEYS } from "../../shared/storage/storage";

/** 播放画面的两种贴合方式：
 *  - cover   全屏铺满：等比放大到铺满视口，超出部分裁掉（竖版源竖屏下就是 3.1.1 的观感）；
 *  - contain 适应留边：完整画面，多出来的方向留黑边。
 *  取值与 <video> 的 object-fit 一一对应，别改名。 */
export type FitMode = "cover" | "contain";

export const FIT_MODE_LABEL: Record<FitMode, string> = {
  cover: "全屏铺满",
  contain: "适应留边",
};

/** 用户手动选过的模式；null = 从没选过（此时不写盘，按片源比例取默认）。 */
export function readFitChoice(): FitMode | null {
  const raw = readStorage(STORAGE_KEYS.fitMode);
  return raw === "cover" || raw === "contain" ? raw : null;
}

/** 只写用户的选择：写失败（隐私模式/存储满）就只在本次会话生效，不回滚界面。 */
export function saveFitChoice(mode: FitMode): void {
  try { localStorage.setItem(STORAGE_KEYS.fitMode, mode); } catch { /* 存储不可用 */ }
}

/** 没选过时的默认：竖版片源 + 竖屏舞台 → 铺满（保持 3.1.1 观感），
 *  横版片源 / 已经横过来的全屏舞台 → 留边（画面完整，不裁主体）。 */
export function defaultFitMode(portraitSource: boolean, immersiveLandscape: boolean): FitMode {
  return portraitSource && !immersiveLandscape ? "cover" : "contain";
}

/** 用户的选择永远优先；没选过才回落到默认。切集/切剧不重置，就是因为这里只认存储值。 */
export function resolveFitMode(choice: FitMode | null, portraitSource: boolean, immersiveLandscape: boolean): FitMode {
  return choice ?? defaultFitMode(portraitSource, immersiveLandscape);
}

export function toggleFitMode(mode: FitMode): FitMode {
  return mode === "cover" ? "contain" : "cover";
}
