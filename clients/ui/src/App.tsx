// 前端入口：选定通信桥并建立 Hub 连接，同步本地偏好，渲染带异常隔离边界的应用骨架。

import { useEffect } from "react";
import { loadBridge } from "./bridge";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { isEditableTarget, isNativeImeEvent } from "./components/keys";
import { startConnection } from "./state/connection";
import { reportError } from "./state/errors";
import { refreshHub } from "./state/hubSync";
import { useApplyPrefs } from "./state/prefs";
import { createEmptyHubState, useMesh } from "./state/store";
import { AppShell } from "./views/AppShell";

const KB_NAV_KEYS = new Set([
  "Tab",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "Home",
  "End",
]);

/** 仅在真实键盘导航时开启全局焦点环标记，触屏/鼠标点击或程序化 .focus() 绝不挂出残留蓝框。 */
function useKeyboardFocusModality() {
  useEffect(() => {
    const root = document.documentElement;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey || isNativeImeEvent(e)) return;
      if (!KB_NAV_KEYS.has(e.key)) return;
      if (e.key !== "Tab" && isEditableTarget(e.target)) return;
      root.dataset.kbFocus = "1";
    };
    const clear = () => {
      delete root.dataset.kbFocus;
    };
    const onVis = () => {
      if (document.hidden) clear();
    };
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("pointerdown", clear, true);
    window.addEventListener("mousedown", clear, true);
    window.addEventListener("touchstart", clear, true);
    window.addEventListener("blur", clear);
    document.addEventListener("visibilitychange", onVis);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("pointerdown", clear, true);
      window.removeEventListener("mousedown", clear, true);
      window.removeEventListener("touchstart", clear, true);
      window.removeEventListener("blur", clear);
      document.removeEventListener("visibilitychange", onVis);
      clear();
    };
  }, []);
}

function PrefsSync() {
  useApplyPrefs();
  useKeyboardFocusModality();
  return null;
}

export function App() {
  useEffect(() => {
    let active = true;
    let stop: (() => void) | undefined;
    void loadBridge()
      .then((bridge) => {
        if (active) stop = startConnection(bridge);
      })
      .catch((err: unknown) => {
        if (active) reportError(err);
      });
    return () => {
      active = false;
      stop?.();
    };
  }, []);
  return (
    <ErrorBoundary
      onReset={() => {
        const prev = useMesh.getState();
        const wasConnected = prev.connection.state === "connected";
        useMesh.setState({
          ...createEmptyHubState(),
          sessionLoadGen: prev.sessionLoadGen + 1,
          newChat: null,
          dialog: null,
          lightbox: null,
          settingsPage: null,
          mode: "chat",
          narrowView: "list",
        });
        if (wasConnected) void refreshHub(true).catch((err: unknown) => reportError(err));
      }}
    >
      <PrefsSync />
      <AppShell />
    </ErrorBoundary>
  );
}
