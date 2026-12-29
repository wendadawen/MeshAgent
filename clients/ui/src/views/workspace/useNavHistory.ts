// 工作区跨文件阅读位置历史栈（后退/前进）：仅靠快捷键（macOS ⌃- / ⌃⇧-，其他 Alt+← / Alt+→）与鼠标物理侧键触发，零多余顶栏按钮。

import { useCallback, useEffect, useMemo, useRef } from "react";
import { hasBlockingOverlay, isEditableTarget, isNativeImeEvent } from "../../components/keys";
import { capabilities } from "../../state/connection";

export interface NavLocation {
  path: string;
  line?: number;
}

export interface NavHistoryState {
  entries: readonly NavLocation[];
  index: number;
}

export const MAX_NAV_HISTORY = 50;
const SIDE_BUTTON_DEDUP_MS = 60;

export function createNavHistory(): NavHistoryState {
  return { entries: [], index: -1 };
}

function normalizeNavLocation(loc: NavLocation): NavLocation | null {
  const path = loc.path.trim();
  if (!path) return null;
  const line =
    typeof loc.line === "number" && Number.isFinite(loc.line) && loc.line >= 1
      ? Math.trunc(loc.line)
      : undefined;
  return line !== undefined ? { path, line } : { path };
}

function sameNavLocation(a: NavLocation | undefined, b: NavLocation): boolean {
  return Boolean(a && a.path === b.path && (a.line ?? 0) === (b.line ?? 0));
}

/** 压入新阅读位置：连续相同位置自动去重，截断前方分叉并按上限裁剪。 */
export function pushNavLocation(
  state: NavHistoryState,
  raw: NavLocation,
  max = MAX_NAV_HISTORY,
): NavHistoryState {
  const loc = normalizeNavLocation(raw);
  if (!loc) return state;
  const current = state.index >= 0 ? state.entries[state.index] : undefined;
  if (sameNavLocation(current, loc)) return state;
  const base = state.index >= 0 ? state.entries.slice(0, state.index + 1) : [];
  const next = [...base, loc];
  const trimmed = next.length > max ? next.slice(next.length - max) : next;
  return { entries: trimmed, index: trimmed.length - 1 };
}

/** 在阅读位置栈中后退（-1）或前进（+1）；触达边界时返回 target=null。 */
export function stepNavHistory(
  state: NavHistoryState,
  delta: -1 | 1,
): { state: NavHistoryState; target: NavLocation | null } {
  const nextIdx = state.index + delta;
  if (nextIdx < 0 || nextIdx >= state.entries.length) {
    return { state, target: null };
  }
  return {
    state: { entries: state.entries, index: nextIdx },
    target: state.entries[nextIdx] ?? null,
  };
}

/** 判断当前宿主是否 macOS（与 useShellShortcuts 保持单一真源，避免读取死属性或误判 iPadOS）。 */
export function isMacPlatform(): boolean {
  return capabilities().platform === "macos";
}

/** 识别 VS Code 风格阅读历史快捷键：macOS 为 Ctrl+- / Ctrl+Shift+-，非 macOS 为 Alt+← / Alt+→。 */
export function matchNavShortcut(e: KeyboardEvent, isMac: boolean): -1 | 1 | null {
  if (isMac) {
    if (e.ctrlKey && !e.metaKey && !e.altKey) {
      if (e.code === "Minus" || e.key === "-" || e.key === "_") {
        return e.shiftKey ? 1 : -1;
      }
    }
    return null;
  }
  if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
    if (e.key === "ArrowLeft") return -1;
    if (e.key === "ArrowRight") return 1;
  }
  return null;
}

/**
 * 按会话维护阅读位置历史，并在 FilesTab 激活且焦点不在文本输入控件时接管快捷键与鼠标侧键。
 * 切会话或切 Hub（scopeKey 变化）时自动清空历史栈。
 */
export function useNavHistory(opts: {
  scopeKey: string;
  active: boolean;
  onNavigate: (target: NavLocation, jumpTick: number) => void;
}) {
  const { scopeKey, active, onNavigate } = opts;
  const stateRef = useRef<NavHistoryState>(createNavHistory());
  const scopeRef = useRef(scopeKey);
  const jumpTickRef = useRef(0);
  const onNavigateRef = useRef(onNavigate);
  onNavigateRef.current = onNavigate;
  const lastSideBtnRef = useRef<{ button: number; at: number } | null>(null);

  if (scopeRef.current !== scopeKey) {
    scopeRef.current = scopeKey;
    stateRef.current = createNavHistory();
  }

  const push = useCallback((loc: NavLocation) => {
    stateRef.current = pushNavLocation(stateRef.current, loc);
  }, []);

  const step = useCallback((delta: -1 | 1): boolean => {
    const res = stepNavHistory(stateRef.current, delta);
    if (!res.target) return false;
    stateRef.current = res.state;
    jumpTickRef.current += 1;
    onNavigateRef.current(res.target, jumpTickRef.current);
    return true;
  }, []);

  useEffect(() => {
    if (!active) return;

    const isInsideWorkspacePanel = (target: EventTarget | null) =>
      target instanceof Element && Boolean(target.closest("[data-workspace-panel]"));

    const onKeyDown = (e: KeyboardEvent) => {
      if (
        e.defaultPrevented ||
        isNativeImeEvent(e) ||
        isEditableTarget(e.target) ||
        isEditableTarget(document.activeElement) ||
        hasBlockingOverlay()
      ) {
        return;
      }
      if (!isInsideWorkspacePanel(e.target) && !isInsideWorkspacePanel(document.activeElement)) {
        return;
      }
      const delta = matchNavShortcut(e, isMacPlatform());
      if (delta === null) return;
      if (step(delta)) {
        e.preventDefault();
        e.stopPropagation();
      }
    };

    const handleSideButton = (e: MouseEvent, fromAuxClick: boolean) => {
      if (e.button !== 3 && e.button !== 4) return;
      if (isEditableTarget(e.target) || hasBlockingOverlay()) return;
      if (!isInsideWorkspacePanel(e.target)) return;
      const now = typeof performance !== "undefined" ? performance.now() : Date.now();
      const prev = lastSideBtnRef.current;
      if (
        fromAuxClick &&
        prev &&
        prev.button === e.button &&
        now - prev.at <= SIDE_BUTTON_DEDUP_MS
      ) {
        lastSideBtnRef.current = null;
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      if (step(e.button === 3 ? -1 : 1)) {
        if (!fromAuxClick) {
          lastSideBtnRef.current = { button: e.button, at: now };
        }
        e.preventDefault();
        e.stopPropagation();
      }
    };

    const onMouseUp = (e: MouseEvent) => handleSideButton(e, false);
    const onAuxClick = (e: MouseEvent) => handleSideButton(e, true);

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("mouseup", onMouseUp);
    window.addEventListener("auxclick", onAuxClick);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("mouseup", onMouseUp);
      window.removeEventListener("auxclick", onAuxClick);
    };
  }, [active, step]);

  return useMemo(() => ({ push, step }), [push, step]);
}
