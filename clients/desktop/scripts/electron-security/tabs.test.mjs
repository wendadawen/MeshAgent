import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { registerHooks } from "node:module";
import test from "node:test";
import { dispatchTopLevelControlMethod } from "../../dist-electron/cdpBridgeTargets.js";

let targetInfo;
const views = [];
class FakeView {
  constructor({ webPreferences }) {
    views.push(this);
    this.preferences = webPreferences;
    this.webContents = Object.assign(new EventEmitter(), {
      debugger: {
        isAttached: () => true,
        sendCommand: async () => ({ targetInfo }),
      },
      isDestroyed: () => false,
      isFocused: () => false,
      getURL: () => "",
      getTitle: () => "",
      navigationHistory: { canGoBack: () => false, canGoForward: () => false },
      invalidate: () => {},
      setWindowOpenHandler: () => {},
      loadURL: async () => {},
      close: () => {
        this.closed = true;
      },
      setBackgroundThrottling: (value) => {
        this.throttled = value;
      },
    });
    this.throttled = webPreferences.backgroundThrottling ?? true;
  }
  setVisible(show) {
    this.visible = show;
  }
  getBounds() {
    return this.bounds;
  }
  setBounds(bounds) {
    this.bounds = bounds;
  }
}
globalThis.FakeView = FakeView;
const stub =
  "data:text/javascript," +
  encodeURIComponent(`
  export class BaseWindow {
    constructor(options){ if(options.show!==false || options.focusable!==false) throw Error("禁止显示"); }
    contentView = {addChildView(){},removeChildView(){}};
    isDestroyed(){return false}
  }
  export const WebContentsView = globalThis.FakeView, clipboard = {}, Menu = {};
  export const session = {fromPartition:()=>({
    setPermissionRequestHandler(){}, setPermissionCheckHandler(){},
    on(){}, webRequest:{onBeforeRequest(){}}
  })};
`);
const hooks = registerHooks({
  resolve(name, ctx, next) {
    return name === "electron"
      ? { url: stub, shortCircuit: true }
      : next(name, ctx);
  },
});
const { BrowserTabManager } =
  await import("../../dist-electron/browserManager.js");
hooks.deregister();
delete globalThis.FakeView;

function setup() {
  views.length = 0;
  targetInfo = { targetId: "page-a", browserContextId: "ctx", type: "page" };
  const win = {
    webContents: { isFocused: () => true, focus: () => {} },
    once: () => {},
    isVisible: () => false,
    contentView: { addChildView() {}, removeChildView() {} },
    isDestroyed: () => false,
  };
  const tabs = new BrowserTabManager(win, () => {}, { ports: () => new Set() });
  tabs.setActiveSession("s");
  return { tabs, win };
}

test("建页缺少目标或未能附着时销毁视图并报告错误", async () => {
  const { tabs } = setup();
  targetInfo = null;
  await assert.rejects(tabs.createTab(undefined, { fromAutomation: true }));
  assert.ok(views[0].closed);
  assert.equal(tabs.snapshot().tabs.length, 0);
  targetInfo = { targetId: "page-b", browserContextId: "ctx", type: "page" };
  let reply;
  await dispatchTopLevelControlMethod(
    { id: 1, method: "Target.createTarget" },
    {
      ownerId: "s",
      tabManager: tabs,
      sendClient: (value) => {
        reply = value;
      },
      isClosing: () => false,
      waitTargetAttached: async () => {
        throw Error("未附着");
      },
      closeOrphanTab: (tab) => tabs.closeTab(tab.id),
    },
  );
  assert.ok(reply.error);
  assert.ok(views[1].closed);
  assert.equal(tabs.snapshot().tabs.length, 0);
});

test("手动页和用户选中的页不能被配额回收", async () => {
  const { tabs } = setup();
  const a = await tabs.createTab(undefined, { fromAutomation: true });
  targetInfo = { ...targetInfo, targetId: "page-b" };
  await tabs.createTab();
  assert.equal(tabs.targetMetadata("page-b").meshReclaimable, false);
  assert.equal(tabs.targetMetadata("page-a").meshReclaimable, true);
  tabs.activateTab(a.id);
  assert.equal(tabs.targetMetadata("page-a").meshReclaimable, false);
  assert.equal(
    tabs.getSessionTabsForRemote("s").find((t) => t.active).id,
    a.id,
  );
});

test("自动化输入只隔离目标页，用户主动聚焦网页后不会被拉回", async () => {
  const { tabs, win } = setup();
  const attached = new Set();
  win.contentView.addChildView = (v) => attached.add(v);
  win.contentView.removeChildView = (v) => attached.delete(v);
  let pulled = 0;
  win.webContents.focus = () => {
    pulled++;
  };
  await tabs.createTab(undefined, { fromAutomation: true });
  const view = views[0];
  win.webContents.isFocused = () => false;
  view.webContents.emit("focus");
  assert.equal(pulled, 0);
  win.webContents.isFocused = () => true;
  const done = tabs.beginCommand("page-a", "Input.dispatchKeyEvent");
  assert.ok(!attached.has(view));
  done();
  assert.ok(attached.has(view));
  assert.equal(view.preferences.focusOnNavigation, false);
});

test("后台首帧有有效尺寸，并发命令全部完成才恢复节流", async () => {
  const { tabs } = setup();
  await tabs.createTab(undefined, {
    sessionId: "background",
    fromAutomation: true,
  });
  const view = views[0];
  assert.ok(view.bounds?.width > 1 && view.bounds?.height > 1);
  tabs.setActiveSession("background");
  tabs.setBounds({ x: 1350, y: 110, width: 520, height: 430 });
  tabs.setVisible(true);
  tabs.setActiveSession("s");
  const done = tabs.beginCommand("page-a", "Page.captureScreenshot");
  assert.deepEqual(view.bounds, { x: 0, y: 0, width: 520, height: 430 });
  assert.equal(view.visible, true);
  const other = tabs.beginCommand("page-a", "Runtime.evaluate");
  assert.equal(view.throttled, false);
  done();
  assert.equal(view.throttled, false);
  assert.equal(view.visible, false);
  other();
  assert.equal(view.throttled, true);
  tabs.setActiveSession("background");
  assert.equal(view.bounds.x, 1350);
});

test("网页崩溃后隐藏失效视图，手动刷新才恢复", async () => {
  const { tabs } = setup();
  tabs.setBounds({ x: 10, y: 20, width: 320, height: 240 });
  tabs.setVisible(true);
  await tabs.createTab();
  const view = views[0];
  const wc = view.webContents;
  let reload = 0;
  wc.reload = () => {
    reload++;
  };
  wc.emit("render-process-gone", {}, { reason: "crashed" });
  assert.equal(view.visible, false);
  assert.equal(tabs.snapshot().tabs[0].crashed, true);
  assert.equal(tabs.getSessionTabsForRemote("s")[0].crashed, true);
  assert.equal(reload, 0);
  tabs.navAction("reload");
  assert.equal(reload, 1);
  wc.emit("did-finish-load");
  assert.equal(view.visible, true);
  assert.equal(tabs.snapshot().tabs[0].crashed, false);
});
