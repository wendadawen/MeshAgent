// CDP 桥接边界单测：安全整数 id、pendingUpstream 上限、单页桥上游过滤与二进制拒收。

import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import { WebSocket, WebSocketServer } from "ws";
import {
  isSafeCdpId,
  MAX_PENDING_UPSTREAM,
} from "../../dist-electron/cdpHelpers.js";
import { startCdpIsolationProxy } from "../../dist-electron/cdpProxy.js";

function onceEvent(emitter, eventName) {
  return new Promise((resolve) => emitter.once(eventName, resolve));
}

function sendExpect(ws, payload, matchFn) {
  return new Promise((resolve, reject) => {
    const onMsg = (data) => {
      try {
        const msg = JSON.parse(String(data));
        if (matchFn(msg)) {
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

test("cdpBridge & cdpPageBridge: 非法 id 拒收、pendingUpstream 上限与单页桥上游过滤", async () => {
  assert.equal(isSafeCdpId(1), true);
  assert.equal(isSafeCdpId(0), true);
  assert.equal(isSafeCdpId(Number.MAX_SAFE_INTEGER), true);
  assert.equal(isSafeCdpId(Number.MAX_SAFE_INTEGER + 1), false);
  assert.equal(isSafeCdpId(1.5), false);
  assert.equal(isSafeCdpId("1"), false);
  assert.equal(isSafeCdpId(null), false);
  assert.equal(isSafeCdpId(undefined), false);

  let upstreamPort = 0;
  let pageUpstreamWs = null;
  const upstreamServer = http.createServer((req, res) => {
    if (req.url === "/json/version") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          webSocketDebuggerUrl: `ws://127.0.0.1:${upstreamPort}/devtools/browser`,
        }),
      );
      return;
    }
    if (req.url === "/json/list") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify([
          {
            id: "owned-target",
            type: "page",
            url: "https://example.com/",
            webSocketDebuggerUrl: `ws://127.0.0.1:${upstreamPort}/devtools/page/owned-target`,
          },
        ]),
      );
      return;
    }
    res.writeHead(404);
    res.end();
  });
  const upstreamWss = new WebSocketServer({ server: upstreamServer });
  upstreamWss.on("connection", (ws, req) => {
    if (req.url === "/devtools/page/owned-target") {
      pageUpstreamWs = ws;
      ws.on("message", (data) => {
        const msg = JSON.parse(String(data));
        if (msg.id === 500) {
          // 依次注入应被拦截的 result.sessionId、sessionId 字段与越权 Target.* 事件。
          ws.send(
            JSON.stringify({ id: 500, result: { sessionId: "evil-sess" } }),
          );
          ws.send(
            JSON.stringify({
              id: 502,
              sessionId: "evil-sess",
              result: { ok: true },
            }),
          );
          ws.send(
            JSON.stringify({
              method: "Target.attachedToTarget",
              params: {
                sessionId: "evil-sess",
                targetInfo: { targetId: "main-target", type: "page" },
              },
            }),
          );
          ws.send(
            JSON.stringify({
              method: "Target.targetCreated",
              params: { targetInfo: { targetId: "main-target", type: "page" } },
            }),
          );
          ws.send(
            JSON.stringify({
              method: "Target.targetDestroyed",
              params: { targetId: "main-target" },
            }),
          );
          ws.send(JSON.stringify({ id: 500, result: { clean: true } }));
          return;
        }
        ws.send(JSON.stringify({ id: msg.id, result: { ok: true } }));
      });
      return;
    }
    // 浏览器级上游刻意挂起 Browser.getVersion 回包，用于确定性验证 pendingUpstream 硬上限。
    ws.on("message", () => undefined);
  });
  await new Promise((resolve) =>
    upstreamServer.listen(0, "127.0.0.1", resolve),
  );
  upstreamPort = upstreamServer.address().port;

  const revoked = [];
  const tabManager = {
    getOwnedTargetIds: () => new Set(["owned-target"]),
    hasTargetId: (id) => id === "owned-target",
    getMainBrowserContextId: () => "main-ctx",
    getBlockedPorts: () => new Set([39771]),
    createIsolatedContext: () => "mesh-ctx-1",
    hasIsolatedContext: () => false,
    listIsolatedContextIds: () => [],
    disposeIsolatedContext: async () => false,
    isTargetInfoAllowed: (info) => info?.targetId === "owned-target",
    isTargetAllowed: (id) => id === "owned-target",
    revokeTarget: (id) => revoked.push(id),
    hasPendingTabCreation: () => false,
    waitPendingTabCreations: async () => undefined,
    beginCommand: () => undefined,
    createTab: async () => ({
      id: "tab-1",
      targetId: "owned-target",
      url: "about:blank",
    }),
    closeTabByTargetId: async () => true,
    closeTab: async () => true,
    activateByTargetId: () => true,
  };

  const proxy = await startCdpIsolationProxy(
    upstreamPort,
    tabManager,
    async () => ({
      available: true,
      tabs: [],
    }),
  );
  const auth = { Authorization: `Bearer ${proxy.token}` };
  try {
    // 1. browser WS：拒收非安全整数 / 缺失 / 字符串 id，非字符串 sessionId，以及 pendingUpstream 溢出。
    const browserWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/browser`,
      {
        headers: auth,
      },
    );
    await onceEvent(browserWs, "open");
    for (const badReq of [
      { method: "Browser.getVersion" },
      { id: "str", method: "Browser.getVersion" },
      { id: Number.MAX_SAFE_INTEGER + 1, method: "Browser.getVersion" },
      { id: 1.25, method: "Browser.getVersion" },
    ]) {
      const reply = await sendExpect(browserWs, badReq, (m) => m.id === null);
      assert.equal(reply.error?.code, -32600);
    }
    const badSid = await sendExpect(
      browserWs,
      { id: 10, sessionId: 123, method: "Page.enable" },
      (m) => m.id === 10,
    );
    assert.equal(badSid.error?.code, -32000);

    for (let i = 1; i <= MAX_PENDING_UPSTREAM; i += 1) {
      browserWs.send(JSON.stringify({ id: i, method: "Browser.getVersion" }));
    }
    const overflowReply = await sendExpect(
      browserWs,
      { id: MAX_PENDING_UPSTREAM + 1, method: "Browser.getVersion" },
      (m) => m.id === MAX_PENDING_UPSTREAM + 1,
    );
    assert.equal(overflowReply.error?.code, -32000);
    assert.match(overflowReply.error?.message ?? "", /Too many pending/);
    browserWs.close();

    // 2. page WS：非法 id / 客户端 sessionId 拒收，上游敏感响应/事件过滤，二进制帧断连 1003。
    const pageWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/page/owned-target`,
      { headers: auth },
    );
    await onceEvent(pageWs, "open");
    for (const badReq of [
      { method: "Page.enable" },
      { id: "bad", method: "Page.enable" },
      { id: Number.MAX_SAFE_INTEGER + 1, method: "Page.enable" },
    ]) {
      const reply = await sendExpect(pageWs, badReq, (m) => m.id === null);
      assert.equal(reply.error?.code, -32600);
    }
    const clientSid = await sendExpect(
      pageWs,
      { id: 11, sessionId: "sess-x", method: "Page.enable" },
      (m) => m.id === 11,
    );
    assert.equal(clientSid.error?.code, -32000);
    const autoAttachDenied = await sendExpect(
      pageWs,
      { id: 12, method: "Target.setAutoAttach", params: { autoAttach: true } },
      (m) => m.id === 12,
    );
    assert.equal(autoAttachDenied.error?.code, -32000);

    const received = [];
    const onCollect = (data) => received.push(JSON.parse(String(data)));
    pageWs.on("message", onCollect);
    pageWs.send(JSON.stringify({ id: 500, method: "Page.enable" }));
    const sentinel = await new Promise((resolve) => {
      const wait500 = (data) => {
        const msg = JSON.parse(String(data));
        if (msg.id === 500 && msg.result?.clean) {
          pageWs.off("message", wait500);
          resolve(msg);
        }
      };
      pageWs.on("message", wait500);
    });
    pageWs.off("message", onCollect);
    assert.deepEqual(sentinel, { id: 500, result: { clean: true } });
    assert.deepEqual(received, [{ id: 500, result: { clean: true } }]);

    assert.ok(pageUpstreamWs);
    const closedCode = onceEvent(pageWs, "close");
    pageUpstreamWs.send(Buffer.from([1, 2, 3]), { binary: true });
    assert.equal(await closedCode, 1003);
  } finally {
    await proxy.close();
    for (const c of upstreamWss.clients) c.terminate();
    await new Promise((resolve) =>
      upstreamWss.close(() => upstreamServer.close(() => resolve())),
    );
  }
});

test("cdpBridge: 扁平会话允许 Target.setAutoAttach 并过滤非法 sessionId 的 attach/detach 事件", async () => {
  let upstreamPort = 0;
  const upstreamServer = http.createServer((req, res) => {
    if (req.url === "/json/version") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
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
      if (msg.method === "Target.attachToTarget") {
        const sid =
          msg.params?.returnEmptySession === true ? "" : "sess-flat-1";
        ws.send(JSON.stringify({ id: msg.id, result: { sessionId: sid } }));
        return;
      }
      if (msg.method === "Target.setAutoAttach") {
        // 先注入非法 params.sessionId 与伪造外层 msg.sessionId 的各类 Target.* 事件，再返回合法回包。
        const ownedInfo = { targetId: "owned-target", type: "page" };
        ws.send(
          JSON.stringify({
            method: "Target.attachedToTarget",
            params: { sessionId: "session-pending", targetInfo: ownedInfo },
          }),
        );
        ws.send(
          JSON.stringify({
            method: "Target.attachedToTarget",
            params: { sessionId: "", targetInfo: ownedInfo },
          }),
        );
        ws.send(
          JSON.stringify({
            method: "Target.attachedToTarget",
            params: { sessionId: 123, targetInfo: ownedInfo },
          }),
        );
        ws.send(
          JSON.stringify({
            method: "Target.attachedToTarget",
            sessionId: "evil-parent",
            params: { sessionId: "sess-injected", targetInfo: ownedInfo },
          }),
        );
        ws.send(
          JSON.stringify({
            method: "Target.detachedFromTarget",
            sessionId: "evil-parent",
            params: { sessionId: "sess-flat-1" },
          }),
        );
        ws.send(
          JSON.stringify({
            method: "Target.detachedFromTarget",
            params: { sessionId: "" },
          }),
        );
        for (const method of [
          "Target.targetCreated",
          "Target.targetInfoChanged",
        ]) {
          ws.send(
            JSON.stringify({
              method,
              sessionId: "evil-parent",
              params: { targetInfo: ownedInfo },
            }),
          );
        }
        for (const method of [
          "Target.targetDestroyed",
          "Target.targetCrashed",
        ]) {
          ws.send(
            JSON.stringify({
              method,
              sessionId: "evil-parent",
              params: { targetId: "owned-target" },
            }),
          );
        }
        ws.send(
          JSON.stringify({
            id: msg.id,
            sessionId: msg.sessionId,
            result: { ok: true },
          }),
        );
        ws.send(
          JSON.stringify({
            method: "Target.targetDestroyed",
            params: { targetId: "owned-target" },
          }),
        );
      }
    });
  });
  await new Promise((resolve) =>
    upstreamServer.listen(0, "127.0.0.1", resolve),
  );
  upstreamPort = upstreamServer.address().port;

  const revoked = [];
  let creating = true;
  const tabManager = {
    getOwnedTargetIds: () => new Set(["owned-target"]),
    hasTargetId: (id) => id === "owned-target",
    getMainBrowserContextId: () => "main-ctx",
    getBlockedPorts: () => new Set([39771]),
    createIsolatedContext: () => "mesh-ctx-1",
    hasIsolatedContext: () => false,
    listIsolatedContextIds: () => [],
    disposeIsolatedContext: async () => false,
    isTargetInfoAllowed: (info) => info?.targetId === "owned-target",
    isTargetAllowed: (id) => id === "owned-target",
    revokeTarget: (id) => revoked.push(id),
    hasPendingTabCreation: () => creating,
    waitPendingTabCreations: async () => {
      creating = false;
    },
    targetMetadata: () => ({ meshOwner: creating ? null : "owner-a" }),
    beginCommand: () => undefined,
    createTab: async () => ({
      id: "tab-1",
      targetId: "owned-target",
      url: "about:blank",
    }),
    closeTabByTargetId: async () => true,
    closeTab: async () => true,
    activateByTargetId: () => true,
  };
  const proxy = await startCdpIsolationProxy(
    upstreamPort,
    tabManager,
    async () => ({ available: true, tabs: [] }),
  );
  const auth = { Authorization: `Bearer ${proxy.token}` };
  try {
    const ws = new WebSocket(`ws://127.0.0.1:${proxy.port}/devtools/browser`, {
      headers: auth,
    });
    await onceEvent(ws, "open");
    const emptyAttach = await sendExpect(
      ws,
      {
        id: 10,
        method: "Target.attachToTarget",
        params: { targetId: "owned-target", returnEmptySession: true },
      },
      (m) => m.id === 10,
    );
    assert.equal(emptyAttach.result?.sessionId, "");
    const emptySessionCall = await sendExpect(
      ws,
      { id: 11, sessionId: "", method: "Page.enable" },
      (m) => m.id === 11,
    );
    assert.equal(emptySessionCall.error?.code, -32000);

    const attached = await sendExpect(
      ws,
      {
        id: 1,
        method: "Target.attachToTarget",
        params: { targetId: "owned-target" },
      },
      (m) => m.id === 1,
    );
    assert.equal(attached.result?.sessionId, "sess-flat-1");

    const received = [];
    const collect = (data) => received.push(JSON.parse(String(data)));
    ws.on("message", collect);
    const destroyed = new Promise((resolve) => {
      const onMsg = (data) => {
        const m = JSON.parse(String(data));
        if (m.method === "Target.targetDestroyed") {
          ws.off("message", onMsg);
          resolve(m);
        }
      };
      ws.on("message", onMsg);
    });
    const reply = await sendExpect(
      ws,
      {
        id: 2,
        sessionId: "sess-flat-1",
        method: "Target.setAutoAttach",
        params: { autoAttach: true, waitForDebuggerOnStart: false },
      },
      (m) => m.id === 2,
    );
    await destroyed;
    ws.off("message", collect);
    assert.deepEqual(reply.result, { ok: true });
    assert.deepEqual(received, [
      {
        method: "Target.attachedToTarget",
        params: {
          sessionId: "session-pending",
          targetInfo: {
            targetId: "owned-target",
            type: "page",
            meshOwner: "owner-a",
          },
        },
      },
      { id: 2, sessionId: "sess-flat-1", result: { ok: true } },
      {
        method: "Target.targetDestroyed",
        params: { targetId: "owned-target" },
      },
    ]);
    assert.deepEqual(revoked, ["owned-target"]);
    const afterDestroy = await sendExpect(
      ws,
      { id: 3, sessionId: "sess-flat-1", method: "Page.enable" },
      (m) => m.id === 3,
    );
    assert.equal(afterDestroy.error?.code, -32000);
    ws.close();
  } finally {
    await proxy.close();
    for (const c of upstreamWss.clients) c.terminate();
    await new Promise((resolve) =>
      upstreamWss.close(() => upstreamServer.close(() => resolve())),
    );
  }
});
