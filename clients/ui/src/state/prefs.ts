// 只存在本 Link 的偏好（持久化到本地）：主题、字号、发送键、可拖动尺寸与按 Hub 隔离的本机目录/权限记忆。

import { useEffect } from "react";
import { create } from "zustand";
import { createJSONStorage, persist } from "zustand/middleware";
import type { PermissionMode } from "./types";

export type ThemePref = "system" | "light" | "dark";
export type SendKey = "enter" | "mod";

export interface NotifyPrefs {
  approval: boolean;
  done: boolean;
  failed: boolean;
  sound: boolean;
}

/** 仅留本 Link 的新建会话默认项（模型偏好归 Hub 跨端共享，不存本地）。 */
interface LastChoice {
  permission: PermissionMode;
  dir: string | null;
}

interface Prefs {
  theme: ThemePref;
  fontScale: number;
  sendKey: SendKey;
  sideWidth: number;
  sideCollapsed: boolean;
  panelWidth: number;
  panelExpanded: boolean;
  panelMaximized: boolean;
  inputMin: number;
  /** 上次选中的 Hub 编号（重启后自动回到该 Hub）。 */
  lastHubId: string | null;
  notify: NotifyPrefs;
  last: LastChoice;
  /** 按 Hub 隔离的「上次新建会话选择」，防止多台电脑间目录与账号串台。 */
  lastByHub: Record<string, LastChoice>;
  set: (
    patch: Partial<Omit<Prefs, "set" | "setNotify" | "setLastForHub" | "clearHubPrefs">>,
  ) => void;
  setNotify: (patch: Partial<NotifyPrefs>) => void;
  setLastForHub: (hubId: string | null, next: LastChoice) => void;
  clearHubPrefs: (hubId: string) => void;
}

export const SIZE = {
  side: { def: 268, min: 220, max: 440 },
  panel: { def: 420, min: 280 },
} as const;

const PREFS_STORAGE_KEY = "meshagent.v4.prefs";
const FONT_SCALE_MIN = 0.75;
const FONT_SCALE_MAX = 1.5;
const PANEL_WIDTH_MAX = 1600;
const INPUT_MIN_MAX = 800;
const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const isSafeKey = (key: string): boolean => !UNSAFE_KEYS.has(key);
const nullRecord = <T>(): Record<string, T> => Object.create(null) as Record<string, T>;

const DEFAULT_NOTIFY: NotifyPrefs = {
  approval: true,
  done: true,
  failed: true,
  sound: false,
};

const DEFAULT_LAST: LastChoice = {
  permission: "auto",
  dir: null,
};

type PersistedPrefs = Omit<
  Prefs,
  "panelMaximized" | "set" | "setNotify" | "setLastForHub" | "clearHubPrefs"
>;

const SCALAR_KEYS = [
  "theme",
  "fontScale",
  "sendKey",
  "sideWidth",
  "sideCollapsed",
  "panelWidth",
  "panelExpanded",
  "inputMin",
  "lastHubId",
] as const;

const NOTIFY_KEYS = ["approval", "done", "failed", "sound"] as const;

const clampPositive = (val: unknown, fallback: number, min: number, max: number): number =>
  typeof val === "number" && Number.isFinite(val) && val > 0
    ? Math.min(max, Math.max(min, val))
    : fallback;

const clampNonNeg = (val: unknown, fallback: number, max: number): number =>
  typeof val === "number" && Number.isFinite(val) && val >= 0 ? Math.min(max, val) : fallback;

function sanitizeNotify(raw: unknown, fallback: NotifyPrefs = DEFAULT_NOTIFY): NotifyPrefs {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return { ...fallback };
  const obj = raw as Record<string, unknown>;
  return {
    approval: typeof obj.approval === "boolean" ? obj.approval : fallback.approval,
    done: typeof obj.done === "boolean" ? obj.done : fallback.done,
    failed: typeof obj.failed === "boolean" ? obj.failed : fallback.failed,
    sound: typeof obj.sound === "boolean" ? obj.sound : fallback.sound,
  };
}

function mergeChoice(raw: Partial<LastChoice> | undefined, base: LastChoice): LastChoice {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return { ...base };
  return {
    permission:
      raw.permission === "ask" || raw.permission === "auto" ? raw.permission : base.permission,
    dir: typeof raw.dir === "string" && raw.dir ? raw.dir : null,
  };
}

function sameChoice(a: LastChoice | undefined, b: LastChoice | undefined): boolean {
  if (!a || !b) return a === b;
  return a.permission === b.permission && a.dir === b.dir;
}

function toSafeLastByHub(raw: unknown): Record<string, LastChoice> {
  const out = nullRecord<LastChoice>();
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return out;
  for (const [id, item] of Object.entries(raw as Record<string, unknown>)) {
    if (!isSafeKey(id)) continue;
    out[id] = mergeChoice(item as Partial<LastChoice> | undefined, DEFAULT_LAST);
  }
  return out;
}

function sanitizePersistedFields(raw: unknown, base: PersistedPrefs): PersistedPrefs {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return base;
  const src = raw as Record<string, unknown>;
  return {
    theme: src.theme === "light" || src.theme === "dark" ? src.theme : "system",
    fontScale: clampPositive(src.fontScale, 1, FONT_SCALE_MIN, FONT_SCALE_MAX),
    sendKey: src.sendKey === "mod" ? "mod" : "enter",
    sideWidth: clampPositive(src.sideWidth, SIZE.side.def, SIZE.side.min, SIZE.side.max),
    sideCollapsed: typeof src.sideCollapsed === "boolean" ? src.sideCollapsed : false,
    panelWidth: clampPositive(src.panelWidth, SIZE.panel.def, SIZE.panel.min, PANEL_WIDTH_MAX),
    panelExpanded: typeof src.panelExpanded === "boolean" ? src.panelExpanded : false,
    inputMin: clampNonNeg(src.inputMin, 0, INPUT_MIN_MAX),
    lastHubId: typeof src.lastHubId === "string" && src.lastHubId.trim() ? src.lastHubId : null,
    notify: sanitizeNotify(src.notify),
    last: mergeChoice(src.last as Partial<LastChoice> | undefined, DEFAULT_LAST),
    lastByHub: toSafeLastByHub(src.lastByHub),
  };
}

const DEFAULT_PERSISTED: PersistedPrefs = {
  theme: "system",
  fontScale: 1,
  sendKey: "enter",
  sideWidth: SIZE.side.def,
  sideCollapsed: false,
  panelWidth: SIZE.panel.def,
  panelExpanded: false,
  inputMin: 0,
  lastHubId: null,
  notify: DEFAULT_NOTIFY,
  last: DEFAULT_LAST,
  lastByHub: nullRecord<LastChoice>(),
};

/** 结合当前 Hub 历史与全局默认偏好生成新建会话初始值（纯函数，避免在 Zustand selector 中构造新引用）。 */
export function resolveLastChoice(
  hubChoice: Partial<LastChoice> | undefined,
  fallback: LastChoice,
): LastChoice {
  return hubChoice
    ? mergeChoice(hubChoice, DEFAULT_LAST)
    : { ...mergeChoice(fallback, DEFAULT_LAST), dir: null };
}

function mergePersistedPrefs(persisted: unknown, current: Prefs): Prefs {
  if (!persisted || typeof persisted !== "object" || Array.isArray(persisted)) return current;
  const clean = sanitizePersistedFields(persisted, {
    theme: current.theme,
    fontScale: current.fontScale,
    sendKey: current.sendKey,
    sideWidth: current.sideWidth,
    sideCollapsed: current.sideCollapsed,
    panelWidth: current.panelWidth,
    panelExpanded: current.panelExpanded,
    inputMin: current.inputMin,
    lastHubId: current.lastHubId,
    notify: current.notify,
    last: current.last,
    lastByHub: current.lastByHub,
  });
  return {
    ...current,
    ...clean,
    panelMaximized: false,
  };
}

function parseEnvelope(raw: string | null): { state: PersistedPrefs; version: number } | null {
  if (!raw) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const env = parsed as Record<string, unknown>;
    if (!env.state || typeof env.state !== "object" || Array.isArray(env.state)) return null;
    return {
      state: sanitizePersistedFields(env.state, DEFAULT_PERSISTED),
      version: typeof env.version === "number" ? env.version : 0,
    };
  } catch {
    return null;
  }
}

/** 仅用本页改动过的字段覆盖磁盘值，防止修改无关偏好时销毁其他标签页刚保存的变更。 */
function mergeIncrementalPrefs(
  next: PersistedPrefs,
  disk: PersistedPrefs,
  baseline: PersistedPrefs,
): PersistedPrefs {
  const out: Record<string, unknown> = { ...next };
  for (const key of SCALAR_KEYS) {
    if (next[key] === baseline[key] && disk[key] !== baseline[key]) {
      out[key] = disk[key];
    }
  }
  const notify: NotifyPrefs = { ...next.notify };
  for (const key of NOTIFY_KEYS) {
    if (next.notify[key] === baseline.notify[key] && disk.notify[key] !== baseline.notify[key]) {
      notify[key] = disk.notify[key];
    }
  }
  const last =
    sameChoice(next.last, baseline.last) && !sameChoice(disk.last, baseline.last)
      ? disk.last
      : next.last;
  const lastByHub = nullRecord<LastChoice>();
  const allHubs = new Set([...Object.keys(disk.lastByHub), ...Object.keys(next.lastByHub)]);
  for (const id of allHubs) {
    if (!isSafeKey(id)) continue;
    const inDisk = Object.prototype.hasOwnProperty.call(disk.lastByHub, id);
    const inNext = Object.prototype.hasOwnProperty.call(next.lastByHub, id);
    const inBase = Object.prototype.hasOwnProperty.call(baseline.lastByHub, id);
    if (inDisk && !inNext && !inBase) {
      lastByHub[id] = disk.lastByHub[id]!;
    } else if (
      inDisk &&
      inNext &&
      inBase &&
      sameChoice(next.lastByHub[id], baseline.lastByHub[id]) &&
      !sameChoice(disk.lastByHub[id], baseline.lastByHub[id])
    ) {
      lastByHub[id] = disk.lastByHub[id]!;
    } else if (inNext) {
      lastByHub[id] = next.lastByHub[id]!;
    }
  }
  return {
    ...(out as Omit<PersistedPrefs, "notify" | "last" | "lastByHub">),
    notify,
    last,
    lastByHub,
  };
}

let lastPersistedSnapshot: PersistedPrefs | null = null;

/** 捕获 localStorage 异常（隐私模式/配额不足）并在写入前按字段增量合并多标签页变更。 */
const safePrefsStorage = createJSONStorage(() => ({
  getItem: (name) => {
    if (typeof window === "undefined") return null;
    try {
      const raw = window.localStorage.getItem(name);
      lastPersistedSnapshot = parseEnvelope(raw)?.state ?? null;
      return raw;
    } catch {
      return null;
    }
  },
  setItem: (name, value) => {
    if (typeof window === "undefined") return;
    try {
      const incoming = parseEnvelope(value);
      const disk = parseEnvelope(window.localStorage.getItem(name));
      let serialized = value;
      if (incoming && disk && lastPersistedSnapshot) {
        const merged = mergeIncrementalPrefs(incoming.state, disk.state, lastPersistedSnapshot);
        lastPersistedSnapshot = merged;
        serialized = JSON.stringify({ state: merged, version: incoming.version });
      } else if (incoming) {
        lastPersistedSnapshot = incoming.state;
      }
      window.localStorage.setItem(name, serialized);
    } catch {
      // 隐私模式或配额不足时静默降级为内存态，不中断业务操作
    }
  },
  removeItem: (name) => {
    if (typeof window === "undefined") return;
    lastPersistedSnapshot = null;
    try {
      window.localStorage.removeItem(name);
    } catch {
      // 隐私模式或禁写时静默忽略
    }
  },
}));

export const usePrefs = create<Prefs>()(
  persist(
    (set) => ({
      theme: "system",
      fontScale: 1,
      sendKey: "enter",
      sideWidth: SIZE.side.def,
      sideCollapsed: false,
      panelWidth: SIZE.panel.def,
      panelExpanded: false,
      panelMaximized: false,
      inputMin: 0,
      lastHubId: null,
      notify: { ...DEFAULT_NOTIFY },
      last: { ...DEFAULT_LAST },
      lastByHub: nullRecord<LastChoice>(),
      set: (patch) => set(patch),
      setNotify: (patch) =>
        set((s) => ({ notify: sanitizeNotify({ ...s.notify, ...patch }, s.notify) })),
      setLastForHub: (hubId, next) =>
        set((s) => {
          const safeNext = mergeChoice(next, DEFAULT_LAST);
          if (!hubId || !isSafeKey(hubId)) return { last: safeNext };
          const nextByHub = Object.assign(nullRecord<LastChoice>(), s.lastByHub);
          nextByHub[hubId] = safeNext;
          return { last: safeNext, lastByHub: nextByHub };
        }),
      clearHubPrefs: (hubId) =>
        set((s) => {
          const hasLast =
            isSafeKey(hubId) && Object.prototype.hasOwnProperty.call(s.lastByHub, hubId);
          const matchHub = s.lastHubId === hubId;
          if (!hasLast && !matchHub) return s;
          const nextLastByHub = hasLast
            ? Object.assign(nullRecord<LastChoice>(), s.lastByHub)
            : s.lastByHub;
          if (hasLast) delete nextLastByHub[hubId];
          return {
            ...(hasLast ? { lastByHub: nextLastByHub } : {}),
            ...(matchHub ? { lastHubId: null } : {}),
          };
        }),
    }),
    {
      name: PREFS_STORAGE_KEY,
      storage: safePrefsStorage,
      partialize: ({ panelMaximized: _panelMaximized, ...persisted }) => persisted,
      merge: mergePersistedPrefs,
    },
  ),
);

if (typeof window !== "undefined") {
  window.addEventListener("storage", (event: StorageEvent) => {
    if (event.key !== null && event.key !== PREFS_STORAGE_KEY) return;
    void usePrefs.persist.rehydrate();
  });
}

/** 将亮暗主题同步给移动宿主系统状态栏与导航栏（不支持的平台直接返回空清理函数）。 */
export function bindSystemThemeSync(bridge: {
  setSystemTheme?: (dark: boolean) => void;
}): () => void {
  const applyHost = bridge.setSystemTheme;
  if (!applyHost || typeof window === "undefined") return () => undefined;
  const media = window.matchMedia?.("(prefers-color-scheme: dark)");
  let lastDark: boolean | null = null;
  const sync = () => {
    const theme = usePrefs.getState().theme;
    const dark = theme === "system" ? Boolean(media?.matches) : theme === "dark";
    if (dark === lastDark) return;
    lastDark = dark;
    applyHost(dark);
  };
  sync();
  const offStore = usePrefs.subscribe((state, prev) => {
    if (state.theme !== prev.theme) sync();
  });
  media?.addEventListener?.("change", sync);
  return () => {
    offStore();
    media?.removeEventListener?.("change", sync);
  };
}

/** 把主题、字号与可拖动尺寸同步到根元素（仅订阅样式字段，避免置顶/切 Hub 触发根组件重绘）。 */
export function useApplyPrefs() {
  const theme = usePrefs((s) => s.theme);
  const fontScale = usePrefs((s) => s.fontScale);
  const sideWidth = usePrefs((s) => s.sideWidth);
  const panelWidth = usePrefs((s) => s.panelWidth);
  const inputMin = usePrefs((s) => s.inputMin);

  useEffect(() => {
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    let raf1: number | null = null;
    let raf2: number | null = null;
    const clearSwitchTimers = () => {
      if (raf1 !== null) window.cancelAnimationFrame(raf1);
      if (raf2 !== null) window.cancelAnimationFrame(raf2);
      raf1 = null;
      raf2 = null;
    };
    const apply = () => {
      const next = theme === "system" ? (media.matches ? "dark" : "light") : theme;
      const root = document.documentElement;
      const prev = root.dataset.theme;
      if (prev && prev !== next) {
        clearSwitchTimers();
        root.classList.add("theme-switching");
        root.dataset.theme = next;
        // 双 rAF 确保新主题色在新一帧完成绘制后再恢复过渡，避免全屏灰闪。
        raf1 = window.requestAnimationFrame(() => {
          raf1 = null;
          raf2 = window.requestAnimationFrame(() => {
            raf2 = null;
            root.classList.remove("theme-switching");
          });
        });
      } else {
        root.dataset.theme = next;
      }
    };
    apply();
    media.addEventListener("change", apply);
    return () => {
      media.removeEventListener("change", apply);
      clearSwitchTimers();
      document.documentElement.classList.remove("theme-switching");
    };
  }, [theme]);

  useEffect(() => {
    const root = document.documentElement.style;
    root.setProperty("--fz", String(clampPositive(fontScale, 1, FONT_SCALE_MIN, FONT_SCALE_MAX)));
    root.setProperty(
      "--side-w",
      `${clampPositive(sideWidth, SIZE.side.def, SIZE.side.min, SIZE.side.max)}px`,
    );
    root.setProperty(
      "--panel-w",
      `${clampPositive(panelWidth, SIZE.panel.def, SIZE.panel.min, PANEL_WIDTH_MAX)}px`,
    );
    root.setProperty("--input-min", `${clampNonNeg(inputMin, 0, INPUT_MIN_MAX)}px`);
  }, [fontScale, sideWidth, panelWidth, inputMin]);
}
