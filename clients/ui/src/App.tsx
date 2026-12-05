// 共享前端入口：选定通信桥后交给状态层与界面骨架。

import { useMemo } from "react";
import { createActiveBridge } from "./bridge";
import { useMeshStore } from "./state/useMeshStore";
import { AppShell } from "./views/AppShell";
import styles from "./App.module.css";

export function App() {
  const bridge = useMemo(() => createActiveBridge(), []);
  const store = useMeshStore(bridge);
  return (
    <div className={styles.root}>
      <AppShell store={store} />
    </div>
  );
}
