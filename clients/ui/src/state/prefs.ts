// 只存在本 Link 的偏好（持久化到本地）：主题、字号、发送键、可拖动尺寸与按 Hub 隔离的本机目录/权限记忆。

import { useEffect } from "react";
import { create } from "zustand";
import { createJSONStorage, persist } from "zustand/middleware";
import { readLocalRawResult } from "./boundedStorage";
import type { PermissionMode } from "./types";

export type ThemePref = "system" | "light" | "dark";
export type SendKey = "enter" | "mod";
export type DiffLayout = "unified" | "split";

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
  /** 代码视图自动换行覆盖：null 表示跟随默认（窄屏开、桌面关）。 */
  codeWrap: boolean | null;
  /** Diff 审阅布局偏好（仅容器够宽时生效 split，窄屏始终 unified）。 */
  diffLayout: DiffLayout;
  /** 桌面宽屏双栏工作区是否展开左侧目录树。 */
  filesTreePinned: boolean;
  /** 宽屏「文件」左侧目录树宽度（px）。 */
  filesTreeWidth: number;
  /** 宽屏「Git」左侧提交图谱宽度（px）。 */
  gitSidebarWidth: number;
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
  panel: { def: 520, min: 280 },
  filesTree: { def: 260, min: 180, max: 520 },
  gitSidebar: { def: 300, min: 220, max: 560 },
} as const;

const PREFS_STORAGE_KEY = "meshagent.v4.prefs";
const FONT_SCALE_MIN = 0.75;
const FONT_SCALE_MAX = 1.5;
export const PANEL_WIDTH_MAX = 1600;
const INPUT_MIN_MAX = 800;
const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const isSafeKey = (key: string): boolean => !UNSAFE_KEYS.has(key);
const hasOwn = (obj: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(obj, key);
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
  "codeWrap",
  "diffLayout",
  "filesTreePinned",
  "filesTreeWidth",
  "gitSidebarWidth",
  "lastHubId",
] as const;

const NOTIFY_KEYS = ["approval", "done", "failed", "sound"] as const;

const clampPositive = (val: unknown, fallback: number, min: number, max: number): number =>
  typeof val === "number" && Number.isFinite(val) && val > 0
    ? Math.min(max, Math.max(min, val))
    : fallback;

const clampSize = (val: unknown, spec: { def: number; min: number; max: number }): number =>
  clampPositive(val, spec.def, spec.min, spec.max);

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
    sideWidth: clampSize(src.sideWidth, SIZE.side),
    sideCollapsed: typeof src.sideCollapsed === "boolean" ? src.sideCollapsed : false,
    panelWidth: clampPositive(src.panelWidth, SIZE.panel.def, SIZE.panel.min, PANEL_WIDTH_MAX),
    panelExpanded: typeof src.panelExpanded === "boolean" ? src.panelExpanded : false,
    inputMin: clampNonNeg(src.inputMin, 0, INPUT_MIN_MAX),
    codeWrap: typeof src.codeWrap === "boolean" ? src.codeWrap : null,
    diffLayout: src.diffLayout === "unified" ? "unified" : "split",
    filesTreePinned: typeof src.filesTreePinned === "boolean" ? src.filesTreePinned : true,
    filesTreeWidth: clampSize(src.filesTreeWidth, SIZE.filesTree),
    gitSidebarWidth: clampSize(src.gitSidebarWidth, SIZE.gitSidebar),
    lastHubId:
      typeof src.lastHubId === "string" && src.lastHubId.trim() && isSafeKey(src.lastHubId)
        ? src.lastHubId
        : null,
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
  codeWrap: null,
  diffLayout: "split",
  filesTreePinned: true,
  filesTreeWidth: SIZE.filesTree.def,
  gitSidebarWidth: SIZE.gitSidebar.def,
  lastHubId: null,
  notify: DEFAULT_NOTIFY,
  last: DEFAULT_LAST,
  lastByHub: nullRecord<LastChoice>(),
};

/** 解析当前视口下代码视图是否自动换行（未手动覆盖时窄屏默认开启、桌面默认关闭）。 */
export function resolveCodeWrap(pref: boolean | null, narrow: boolean): boolean {
  return pref === null ? narrow : pref;
}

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
  const {
    panelMaximized,
    set: _set,
    setNotify: _setNotify,
    setLastForHub: _setLastForHub,
    clearHubPrefs: _clearHubPrefs,
    ...base
  } = current;
  return { ...current, ...sanitizePersistedFields(persisted, base), panelMaximized };
}

function parseEnvelope(raw: string | null): { state: PersistedPrefs; version: number } | null {
  if (!raw) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const env = parsed as Record<string, unknown>;
    if (!env.state || typeof env.state !== "object" || Array.isArray(env.state)) return null;
    const version = env.version === undefined ? 0 : env.version;
    if (typeof version !== "number" || !Number.isFinite(version) || version !== 0) return null;
    return {
      state: sanitizePersistedFields(env.state, DEFAULT_PERSISTED),
      version,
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
    const inDisk = hasOwn(disk.lastByHub, id);
    const inNext = hasOwn(next.lastByHub, id);
    const inBase = hasOwn(baseline.lastByHub, id);
    if (inDisk && !inNext && !inBase) {
      lastByHub[id] = disk.lastByHub[id]!;
    } else if (
      !inDisk &&
      inNext &&
      inBase &&
      sameChoice(next.lastByHub[id], baseline.lastByHub[id])
    ) {
      // 其他标签页已删除该 Hub 偏好且本页未改动，不复活已删条目。
      continue;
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
let suppressPersistWrite = false;

/** 捕获 localStorage 异常（隐私模式/配额不足）并在写入成功后再提交基线快照，避免失败污染基线。 */
const safePrefsStorage = createJSONStorage(() => ({
  getItem: (name) => {
    const read = readLocalRawResult(name);
    if (!read.ok) return null;
    if (read.value === null) {
      // 键已被删除（含他窗删键后直接触发 rehydrate()）：返回默认态以同步清空内存，不反写磁盘。
      lastPersistedSnapshot = null;
      return JSON.stringify({ state: DEFAULT_PERSISTED, version: 0 });
    }
    const parsed = parseEnvelope(read.value);
    if (!parsed) {
      lastPersistedSnapshot = null;
      return null;
    }
    lastPersistedSnapshot = parsed.state;
    return read.value;
  },
  setItem: (name, value) => {
    if (typeof window === "undefined" || suppressPersistWrite) return;
    try {
      const incoming = parseEnvelope(value);
      const disk = parseEnvelope(window.localStorage.getItem(name));
      let serialized = value;
      let nextSnapshot = incoming?.state ?? null;
      if (incoming && disk) {
        const baseline = lastPersistedSnapshot ?? DEFAULT_PERSISTED;
        const merged = mergeIncrementalPrefs(incoming.state, disk.state, baseline);
        nextSnapshot = merged;
        serialized = JSON.stringify({ state: merged, version: incoming.version });
      }
      window.localStorage.setItem(name, serialized);
      // 仅在底层写入成功后更新基线快照，配额失败绝不污染后续增量合并。
      if (nextSnapshot) lastPersistedSnapshot = nextSnapshot;
    } catch {
      // 隐私模式或配额不足时静默降级为内存态，不中断业务操作
    }
  },
  removeItem: (name) => {
    if (typeof window === "undefined") return;
    try {
      window.localStorage.removeItem(name);
      lastPersistedSnapshot = null;
    } catch {
      // 隐私模式或禁写时静默忽略
    }
  },
}));

export const usePrefs = create<Prefs>()(
  persist(
    (set) => ({
      ...DEFAULT_PERSISTED,
      panelMaximized: false,
      notify: { ...DEFAULT_NOTIFY },
      last: { ...DEFAULT_LAST },
      lastByHub: nullRecord<LastChoice>(),
      set: (patch) =>
        set((s) => {
          const safePatch = { ...patch };
          if (hasOwn(patch, "codeWrap")) {
            safePatch.codeWrap = typeof patch.codeWrap === "boolean" ? patch.codeWrap : null;
          }
          if (hasOwn(patch, "diffLayout")) {
            safePatch.diffLayout = patch.diffLayout === "unified" ? "unified" : "split";
          }
          if (hasOwn(patch, "filesTreePinned")) {
            safePatch.filesTreePinned =
              typeof patch.filesTreePinned === "boolean" ? patch.filesTreePinned : true;
          }
          if (hasOwn(patch, "filesTreeWidth")) {
            safePatch.filesTreeWidth = clampSize(patch.filesTreeWidth, SIZE.filesTree);
          }
          if (hasOwn(patch, "gitSidebarWidth")) {
            safePatch.gitSidebarWidth = clampSize(patch.gitSidebarWidth, SIZE.gitSidebar);
          }
          if (hasOwn(patch, "lastHubId")) {
            safePatch.lastHubId =
              typeof patch.lastHubId === "string" &&
              patch.lastHubId.trim() &&
              isSafeKey(patch.lastHubId)
                ? patch.lastHubId
                : null;
          }
          if (hasOwn(patch, "lastByHub")) {
            safePatch.lastByHub = toSafeLastByHub(patch.lastByHub);
          }
          return { ...s, ...safePatch };
        }),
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
    const read = readLocalRawResult(PREFS_STORAGE_KEY);
    if (!read.ok) return;
    if (read.value === null) {
      // 其他标签页删除了偏好键，静默重置内存态但不反写 localStorage。
      lastPersistedSnapshot = null;
      suppressPersistWrite = true;
      try {
        usePrefs.setState({
          ...DEFAULT_PERSISTED,
          notify: { ...DEFAULT_NOTIFY },
          last: { ...DEFAULT_LAST },
          lastByHub: nullRecord<LastChoice>(),
          panelMaximized: usePrefs.getState().panelMaximized,
        });
      } finally {
        suppressPersistWrite = false;
      }
      return;
    }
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
  const filesTreeWidth = usePrefs((s) => s.filesTreeWidth);
  const gitSidebarWidth = usePrefs((s) => s.gitSidebarWidth);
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
    root.setProperty("--side-w", `${clampSize(sideWidth, SIZE.side)}px`);
    root.setProperty(
      "--panel-w",
      `${clampPositive(panelWidth, SIZE.panel.def, SIZE.panel.min, PANEL_WIDTH_MAX)}px`,
    );
    root.setProperty("--files-tree-w", `${clampSize(filesTreeWidth, SIZE.filesTree)}px`);
    root.setProperty("--git-sidebar-w", `${clampSize(gitSidebarWidth, SIZE.gitSidebar)}px`);
    root.setProperty("--input-min", `${clampNonNeg(inputMin, 0, INPUT_MIN_MAX)}px`);
  }, [fontScale, sideWidth, panelWidth, filesTreeWidth, gitSidebarWidth, inputMin]);
}
