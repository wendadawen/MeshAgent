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
    return () => ipcRenderer.removeListener("mesh:bridge-event", handler);
  },
  onHostResume(listener) {
    const handler = () => listener();
    ipcRenderer.on("mesh:host-resume", handler);
    return () => ipcRenderer.removeListener("mesh:host-resume", handler);
  },
  window: {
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
    setBounds(bounds) {
      ipcRenderer.send("mesh:browser-set-bounds", bounds);
    },
    setVisible(visible) {
      ipcRenderer.send("mesh:browser-set-visible", visible);
    },
    createTab(url) {
      return ipcRenderer.invoke("mesh:browser-create-tab", url);
    },
    closeTab(id) {
      return ipcRenderer.invoke("mesh:browser-close-tab", id);
    },
    activateTab(id) {
      return ipcRenderer.invoke("mesh:browser-activate-tab", id);
    },
    navigate(url) {
      return ipcRenderer.invoke("mesh:browser-navigate", url);
    },
    navAction(action) {
      return ipcRenderer.invoke("mesh:browser-nav-action", action);
    },
    toggleDevTools() {
      return ipcRenderer.invoke("mesh:browser-toggle-devtools");
    },
    closeAllTabs() {
      return ipcRenderer.invoke("mesh:browser-close-all-tabs");
    },
  },
});
