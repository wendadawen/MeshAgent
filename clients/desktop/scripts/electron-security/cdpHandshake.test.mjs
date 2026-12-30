// Electron CDP 隔离代理 Playwright connectOverCDP 握手回归测试（覆盖真实 playwright-core 握手与隔离边界）。

import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import { chromium } from "playwright-core";
import { WebSocket, WebSocketServer } from "ws";
import { startCdpIsolationProxy } from "../../dist-electron/cdpProxy.js";

function onceEvent(emitter, eventName) {
  return new Promise((resolve) => emitter.once(eventName, resolve));
}

function sendJsonRpc(ws, payload) {
  return new Promise((resolve, reject) => {
    const onMsg = (data) => {
      try {
        const msg = JSON.parse(String(data));
        if (msg.id === payload.id) {
          ws.off("message", onMsg);
          ws.off("error", onErr);
          resolve(msg);
        }
      } catch (err) {
        ws.off("message", onMsg);
        ws.off("error", onErr);
        reject(err);
      }
    };
    const onErr = (err) => {
      ws.off("message", onMsg);
      reject(err);
    };
    ws.on("message", onMsg);
    ws.once("error", onErr);
    ws.send(JSON.stringify(payload));
  });
}

test("cdpBridge: 真实 playwright-core connectOverCDP 握手成功且绝不向 Chromium 透传下载路径或泄露主窗口", async () => {
  let upstreamPort = 0;
  const contexts = new Set(["mesh-ctx-1"]);
  const upstreamMethods = [];

  const upstreamServer = http.createServer((req, res) => {
    if (req.url === "/json/version") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          Browser: "Chrome/134.0.0.0",
          "Protocol-Version": "1.3",
          "User-Agent": "Mozilla/5.0 Chrome/134.0.0.0",
          webSocketDebuggerUrl: `ws://127.0.0.1:${upstreamPort}/devtools/browser`,
        }),
      );
      return;
    }
    res.writeHead(404);
    res.end();
  });

  const upstreamWss = new WebSocketServer({ server: upstreamServer });
  upstreamWss.on("connection", (ws) => {
    ws.on("message", (data) => {
      const msg = JSON.parse(String(data));
      upstreamMethods.push(msg);
      if (msg.method === "Browser.getVersion") {
        ws.send(
          JSON.stringify({
            id: msg.id,
            result: {
              protocolVersion: "1.3",
              product: "Chrome/134.0.0.0",
              revision: "0",
              userAgent: "Mozilla/5.0 Chrome/134.0.0.0",
              jsVersion: "13.4",
            },
          }),
        );
        return;
      }
      if (msg.method === "Target.setAutoAttach") {
        ws.send(JSON.stringify({ id: msg.id, result: {} }));
        return;
      }
      if (msg.method === "Target.getTargetInfo") {
        ws.send(
          JSON.stringify({
            id: msg.id,
            result: {
              targetInfo: {
                targetId: "browser-root",
                type: "browser",
                title: "should-not-leak",
                url: "meshagent://app/",
              },
            },
          }),
        );
        return;
      }
      ws.send(JSON.stringify({ id: msg.id, result: {} }));
    });
  });

  await new Promise((resolve) =>
    upstreamServer.listen(0, "127.0.0.1", resolve),
  );
  upstreamPort = upstreamServer.address().port;

  const tabManager = {
    isTargetAllowed: (tid) => tid === "owned-target",
    isTargetInfoAllowed: (info) => info?.targetId === "owned-target",
    hasTargetId: (tid) => tid === "owned-target",
    getMainBrowserContextId: () => "main-ctx",
    hasIsolatedContext: (id) => contexts.has(id),
    listIsolatedContextIds: () => Array.from(contexts),
    createIsolatedContext: () => "mesh-ctx-2",
    disposeIsolatedContext: async (id) => contexts.delete(id),
    hasPendingTabCreation: () => false,
    waitPendingTabCreations: async () => undefined,
    getBlockedPorts: () => new Set(),
    guardMainFocus: () => undefined,
    revokeTarget: () => undefined,
    closeTabByTargetId: async () => true,
    closeTab: async () => undefined,
    activateByTargetId: () => undefined,
    createTab: async () => ({ id: "tab-1", targetId: "owned-target" }),
  };

  const proxy = await startCdpIsolationProxy(upstreamPort, tabManager);
  const auth = { Authorization: `Bearer ${proxy.token}` };

  try {
    // 1. 真实 playwright-core connectOverCDP 完整握手必须成功。
    const browser = await chromium.connectOverCDP(
      `http://127.0.0.1:${proxy.port}`,
      { headers: auth },
    );
    assert.equal(browser.version(), "134.0.0.0");
    assert.equal(browser.contexts().length, 1);
    await browser.close();

    // 验证 Target.setAutoAttach 强制关闭 waitForDebuggerOnStart，且 Browser.setDownloadBehavior 从未透传上游。
    const autoAttach = upstreamMethods.find(
      (m) => m.method === "Target.setAutoAttach",
    );
    assert.equal(autoAttach?.params?.waitForDebuggerOnStart, false);
    assert.equal(
      upstreamMethods.some((m) => m.method === "Browser.setDownloadBehavior"),
      false,
    );

    // 2. 边界回归：无参 Target.getTargetInfo 脱敏；有参越权 Target.getTargetInfo 拒绝；
    //    Browser.setDownloadBehavior 仅放行默认/自有上下文为安全空确认，拒绝主窗口、他人上下文与非法 behavior。
    const ws = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/browser`,
      { headers: auth },
    );
    await onceEvent(ws, "open");
    try {
      assert.deepEqual(
        (await sendJsonRpc(ws, { id: 1, method: "Target.getTargetInfo" }))
          .result,
        {
          targetInfo: {
            targetId: "browser-root",
            type: "browser",
            title: "",
            url: "",
            attached: true,
            canAccessOpener: false,
          },
        },
      );
      assert.equal(
        (
          await sendJsonRpc(ws, {
            id: 2,
            method: "Target.getTargetInfo",
            params: { targetId: "main-target" },
          })
        ).error?.code,
        -32000,
      );
      assert.equal(
        (
          await sendJsonRpc(ws, {
            id: 3,
            method: "Target.getTargetInfo",
            params: { targetId: "" },
          })
        ).error?.code,
        -32000,
      );
      assert.deepEqual(
        (
          await sendJsonRpc(ws, {
            id: 4,
            method: "Browser.setDownloadBehavior",
            params: {
              behavior: "allowAndName",
              browserContextId: "mesh-ctx-1",
              downloadPath: "/tmp/playwright-artifacts-1",
            },
          })
        ).result,
        {},
      );
      assert.equal(
        (
          await sendJsonRpc(ws, {
            id: 5,
            method: "Browser.setDownloadBehavior",
            params: { behavior: "allow", browserContextId: "main-ctx" },
          })
        ).error?.code,
        -32000,
      );
      assert.equal(
        (
          await sendJsonRpc(ws, {
            id: 6,
            method: "Browser.setDownloadBehavior",
            params: { behavior: "allow", browserContextId: "unknown-ctx" },
          })
        ).error?.code,
        -32000,
      );
      assert.equal(
        (
          await sendJsonRpc(ws, {
            id: 7,
            method: "Browser.setDownloadBehavior",
            params: { behavior: "invalid" },
          })
        ).error?.code,
        -32602,
      );
      assert.equal(
        upstreamMethods.some((m) => m.method === "Browser.setDownloadBehavior"),
        false,
      );
    } finally {
      ws.close();
    }
  } finally {
    await proxy.close();
    for (const c of upstreamWss.clients) c.terminate();
    await new Promise((resolve) =>
      upstreamWss.close(() => upstreamServer.close(() => resolve())),
    );
  }
});
