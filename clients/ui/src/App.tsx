// 前端入口：选定通信桥并建立 Hub 连接，同步本地偏好，渲染带异常隔离边界的应用骨架。

import { useEffect } from "react";
import { loadBridge } from "./bridge";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { startConnection } from "./state/connection";
import { reportError } from "./state/errors";
import { refreshHub } from "./state/hubSync";
import { useApplyPrefs } from "./state/prefs";
import { createEmptyHubState, useMesh } from "./state/store";
import { AppShell } from "./views/AppShell";

function PrefsSync() {
  useApplyPrefs();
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
