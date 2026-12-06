export type PlaybackClock = {
  getSnapshot: () => number;
  subscribe: (listener: () => void) => () => void;
  publish: (time: number) => void;
};

export function createPlaybackClock(): PlaybackClock {
  // Keep high-frequency progress out of Feed's page-sized React state tree.
  let time = 0;
  const listeners = new Set<() => void>();

  return {
    getSnapshot: () => time,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    publish: (next) => {
      if (!Number.isFinite(next) || next === time) return;
      time = next;
      listeners.forEach((listener) => listener());
    },
  };
}

export type PreviewStore = {
  getSnapshot: () => number | null;
  subscribe: (listener: () => void) => () => void;
  publish: (time: number | null) => void;
};

/**
 * 拖动预览时间走独立订阅：进度条（写）和时间码（读）各自订阅，
 * 预览值不进控制条组件的 state，拖动时不会把按钮/菜单一起重渲。
 */
export function createPreviewStore(): PreviewStore {
  let time: number | null = null;
  const listeners = new Set<() => void>();

  return {
    getSnapshot: () => time,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    publish: (next) => {
      if (next === time) return;
      time = next;
      listeners.forEach((listener) => listener());
    },
  };
}
