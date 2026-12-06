// 只存在本 Link 的偏好（持久化到本地）：主题、字号、发送键、可拖动尺寸、置顶与上次新建会话的选择。

import { useEffect } from "react";
import { create } from "zustand";
import { persist } from "zustand/middleware";
import type { PermissionMode, ProviderKind } from "./types";

export type ThemePref = "system" | "light" | "dark";
export type SendKey = "enter" | "mod";

export interface LastChoice {
  provider: ProviderKind;
  model: string | null;
  effort: string | null;
  fast: boolean;
  permission: PermissionMode;
  dir: string | null;
}

interface Prefs {
  theme: ThemePref;
  fontScale: number;
  sendKey: SendKey;
  sideWidth: number;
  panelWidth: number;
  treeHeight: number;
  inputMin: number;
  pinned: string[];
  /** 每个厂商自定义启用的模型 ID 列表；未配置该键时表示全部启用。 */
  enabledModels: Partial<Record<ProviderKind, string[]>>;
  last: LastChoice;
  set: (
    patch: Partial<Omit<Prefs, "set" | "togglePin" | "toggleModel" | "setEnabledModels">>,
  ) => void;
  togglePin: (sessionId: string) => void;
  toggleModel: (provider: ProviderKind, modelId: string, allIds: string[]) => void;
  setEnabledModels: (provider: ProviderKind, ids: string[] | null) => void;
}

export const SIZE = {
  side: { def: 268, min: 220, max: 440 },
  panel: { def: 420, min: 320 },
  tree: { def: 220, min: 72 },
} as const;

export const usePrefs = create<Prefs>()(
  persist(
    (set) => ({
      theme: "system",
      fontScale: 1,
      sendKey: "enter",
      sideWidth: SIZE.side.def,
      panelWidth: SIZE.panel.def,
      treeHeight: SIZE.tree.def,
      inputMin: 0,
      pinned: [],
      enabledModels: {},
      last: {
        provider: "cursor",
        model: null,
        effort: null,
        fast: false,
        permission: "auto",
        dir: null,
      },
      set: (patch) => set(patch),
      togglePin: (sessionId) =>
        set((s) => ({
          pinned: s.pinned.includes(sessionId)
            ? s.pinned.filter((id) => id !== sessionId)
            : [sessionId, ...s.pinned],
        })),
      toggleModel: (provider, modelId, allIds) =>
        set((s) => {
          const current = s.enabledModels[provider] ?? allIds;
          const next = current.includes(modelId)
            ? current.filter((id) => id !== modelId)
            : [...current, modelId];
          const updated = { ...s.enabledModels };
          if (allIds.every((id) => next.includes(id))) {
            delete updated[provider];
          } else {
            updated[provider] = next;
          }
          return { enabledModels: updated };
        }),
      setEnabledModels: (provider, ids) =>
        set((s) => {
          const updated = { ...s.enabledModels };
          if (ids === null) {
            delete updated[provider];
          } else {
            updated[provider] = ids;
          }
          return { enabledModels: updated };
        }),
    }),
    { name: "meshagent.prefs" },
  ),
);

/** 把主题、字号与可拖动尺寸同步到根元素（CSS 变量与 data-theme）。 */
export function useApplyPrefs() {
  const { theme, fontScale, sideWidth, panelWidth, treeHeight, inputMin } = usePrefs();

  useEffect(() => {
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      document.documentElement.dataset.theme =
        theme === "system" ? (media.matches ? "dark" : "light") : theme;
    };
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, [theme]);

  useEffect(() => {
    const root = document.documentElement.style;
    root.setProperty("--fz", String(fontScale));
    root.setProperty("--side-w", `${sideWidth}px`);
    root.setProperty("--panel-w", `${panelWidth}px`);
    root.setProperty("--tree-h", `${treeHeight}px`);
    root.setProperty("--input-min", `${inputMin}px`);
  }, [fontScale, sideWidth, panelWidth, treeHeight, inputMin]);
}
