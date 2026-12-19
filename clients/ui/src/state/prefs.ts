// 只存在本 Link 的偏好（持久化到本地）：主题、字号、发送键、可拖动尺寸与按 Hub 隔离的本机目录/权限记忆。

import { useEffect } from "react";
import { create } from "zustand";
import { persist } from "zustand/middleware";
import type { PermissionMode } from "./types";

export type ThemePref = "system" | "light" | "dark";
export type SendKey = "enter" | "mod";
type SidebarFilterPref = "project" | "active" | "recent";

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
  sidebarFilter: SidebarFilterPref;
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

function mergeChoice(raw: Partial<LastChoice> | undefined, base: LastChoice): LastChoice {
  if (!raw || typeof raw !== "object") return { ...base };
  return {
    permission:
      raw.permission === "ask" || raw.permission === "auto" ? raw.permission : base.permission,
    dir: typeof raw.dir === "string" && raw.dir ? raw.dir : null,
  };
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
  if (!persisted || typeof persisted !== "object") return current;
  const raw = persisted as Partial<Prefs>;
  const notify: NotifyPrefs =
    raw.notify && typeof raw.notify === "object"
      ? { ...DEFAULT_NOTIFY, ...raw.notify }
      : { ...DEFAULT_NOTIFY };
  const last = mergeChoice(raw.last, DEFAULT_LAST);
  const lastByHub: Record<string, LastChoice> = {};
  if (raw.lastByHub && typeof raw.lastByHub === "object") {
    for (const [id, item] of Object.entries(raw.lastByHub)) {
      lastByHub[id] = mergeChoice(item, DEFAULT_LAST);
    }
  }
  return {
    ...current,
    theme: raw.theme === "light" || raw.theme === "dark" ? raw.theme : "system",
    fontScale:
      typeof raw.fontScale === "number" && Number.isFinite(raw.fontScale)
        ? raw.fontScale
        : current.fontScale,
    sendKey: raw.sendKey === "mod" ? "mod" : "enter",
    sideWidth:
      typeof raw.sideWidth === "number" && Number.isFinite(raw.sideWidth)
        ? raw.sideWidth
        : current.sideWidth,
    sideCollapsed: typeof raw.sideCollapsed === "boolean" ? raw.sideCollapsed : false,
    panelWidth:
      typeof raw.panelWidth === "number" && Number.isFinite(raw.panelWidth)
        ? raw.panelWidth
        : current.panelWidth,
    panelExpanded: typeof raw.panelExpanded === "boolean" ? raw.panelExpanded : false,
    panelMaximized: typeof raw.panelMaximized === "boolean" ? raw.panelMaximized : false,
    sidebarFilter:
      raw.sidebarFilter === "active" || raw.sidebarFilter === "recent"
        ? raw.sidebarFilter
        : "project",
    inputMin:
      typeof raw.inputMin === "number" && Number.isFinite(raw.inputMin)
        ? raw.inputMin
        : current.inputMin,
    lastHubId: typeof raw.lastHubId === "string" ? raw.lastHubId : null,
    notify,
    last,
    lastByHub,
  };
}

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
      sidebarFilter: "project",
      inputMin: 0,
      lastHubId: null,
      notify: { ...DEFAULT_NOTIFY },
      last: { ...DEFAULT_LAST },
      lastByHub: {},
      set: (patch) => set(patch),
      setNotify: (patch) => set((s) => ({ notify: { ...s.notify, ...patch } })),
      setLastForHub: (hubId, next) =>
        set((s) => ({
          last: next,
          lastByHub: hubId ? { ...s.lastByHub, [hubId]: next } : s.lastByHub,
        })),
      clearHubPrefs: (hubId) =>
        set((s) => {
          const hasLast = hubId in s.lastByHub;
          const matchHub = s.lastHubId === hubId;
          if (!hasLast && !matchHub) return s;
          const nextLastByHub = hasLast ? { ...s.lastByHub } : s.lastByHub;
          if (hasLast) delete nextLastByHub[hubId];
          return {
            ...(hasLast ? { lastByHub: nextLastByHub } : {}),
            ...(matchHub ? { lastHubId: null } : {}),
          };
        }),
    }),
    {
      name: "meshagent.v4.prefs",
      merge: mergePersistedPrefs,
    },
  ),
);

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
    root.setProperty("--fz", String(fontScale));
    root.setProperty("--side-w", `${sideWidth}px`);
    root.setProperty("--panel-w", `${panelWidth}px`);
    root.setProperty("--input-min", `${inputMin}px`);
  }, [fontScale, sideWidth, panelWidth, inputMin]);
}
