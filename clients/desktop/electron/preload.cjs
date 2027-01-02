// 沙箱预加载脚本：仅向渲染进程暴露严格收敛的 window.__MESH_ELECTRON__ 契约。

"use strict";

const { contextBridge, ipcRenderer } = require("electron");

const hostPlatform =
  process.platform === "darwin"
    ? "macos"
    : process.platform === "win32"
      ? "windows"
      : "linux";

contextBridge.exposeInMainWorld("__MESH_ELECTRON__", {
  platform: hostPlatform,
  async invoke(method, params) {
    const res = await ipcRenderer.invoke("mesh:core-invoke", method, params);
    if (res && res.ok) return res.value;
    throw (res && res.error) || { code: "unknown", detail: "桌面核心调用失败" };
  },
  onBridgeEvent(listener) {
    const handler = (_event, payload) => listener(payload);
    ipcRenderer.on("mesh:bridge-event", handler);
    // React 首屏挂载并开始订阅宿主事件后，回传本次导航的完整地址。
    ipcRenderer.send("mesh:ui-ready", location.href);
    return () => ipcRenderer.removeListener("mesh:bridge-event", handler);
  },
  onCoreRestart(listener) {
    const handler = (_event, generation) => listener(generation);
    ipcRenderer.on("mesh:core-restarted", handler);
    return () => ipcRenderer.removeListener("mesh:core-restarted", handler);
  },
  onHostResume(listener) {
    const handler = (_event, info) =>
      listener(info && info.nativeWoke ? { nativeWoke: true } : undefined);
    ipcRenderer.on("mesh:host-resume", handler);
    return () => ipcRenderer.removeListener("mesh:host-resume", handler);
  },
  window: {
    setBadge(count) {
      ipcRenderer.send("mesh:window-set-badge", count);
    },
    isFullScreen() {
      return ipcRenderer.invoke("mesh:window-is-fullscreen");
    },
    onFullScreenChange(listener) {
      const handler = (_event, fullscreen) => listener(Boolean(fullscreen));
      ipcRenderer.on("mesh:window-fullscreen", handler);
      return () => ipcRenderer.removeListener("mesh:window-fullscreen", handler);
    },
  },
  browser: {
    getState() {
      return ipcRenderer.invoke("mesh:browser-get-state");
    },
    subscribe(listener) {
      const handler = (_event, state) => listener(state);
      ipcRenderer.on("mesh:browser-state", handler);
      return () => ipcRenderer.removeListener("mesh:browser-state", handler);
    },
    setActiveSession(sessionId) {
      ipcRenderer.send("mesh:browser-set-session", sessionId ?? null);
    },
    setBounds(bounds) {
      ipcRenderer.send("mesh:browser-set-bounds", bounds);
    },
    setVisible(visible) {
      ipcRenderer.send("mesh:browser-set-visible", visible);
    },
    createTab(url, sessionId) {
      return ipcRenderer.invoke("mesh:browser-create-tab", url, sessionId);
    },
    closeTab(id) {
      return ipcRenderer.invoke("mesh:browser-close-tab", id);
    },
    activateTab(id) {
      return ipcRenderer.invoke("mesh:browser-activate-tab", id);
    },
    navigate(url, sessionId) {
      return ipcRenderer.invoke("mesh:browser-navigate", url, sessionId);
    },
    navAction(action, sessionId) {
      return ipcRenderer.invoke("mesh:browser-nav-action", action, sessionId);
    },
    toggleDevTools(sessionId) {
      return ipcRenderer.invoke("mesh:browser-toggle-devtools", sessionId);
    },
    closeAllTabs(sessionId) {
      return ipcRenderer.invoke("mesh:browser-close-all-tabs", sessionId);
    },
  },
});
