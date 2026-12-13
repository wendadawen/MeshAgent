// 前端入口：选定通信桥并建立 Hub 连接，同步本地偏好，渲染带异常隔离边界的应用骨架。

import { useEffect } from "react";
import { createBridge } from "./bridge";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { startConnection } from "./state/connection";
import { useApplyPrefs } from "./state/prefs";
import { useMesh } from "./state/store";
import { AppShell } from "./views/AppShell";

const bridge = createBridge();

function PrefsSync() {
  useApplyPrefs();
  return null;
}

export function App() {
  useEffect(() => startConnection(bridge), []);
  return (
    <ErrorBoundary
      onReset={() =>
        useMesh.setState({
          dialog: null,
          lightbox: null,
          settingsPage: null,
          mode: "chat",
          narrowView: "list",
        })
      }
    >
      <PrefsSync />
      <AppShell />
    </ErrorBoundary>
  );
}
