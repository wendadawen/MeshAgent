// 前端入口：选定通信桥并建立 Hub 连接，同步本地偏好，渲染应用骨架。

import { useEffect } from "react";
import { createBridge } from "./bridge";
import { startLink } from "./state/link";
import { useApplyPrefs } from "./state/prefs";
import { AppShell } from "./views/AppShell";

const bridge = createBridge();

export function App() {
  useApplyPrefs();
  useEffect(() => startLink(bridge), []);
  return <AppShell />;
}
