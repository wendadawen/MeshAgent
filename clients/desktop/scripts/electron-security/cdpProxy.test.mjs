// Electron 回环 CDP 隔离代理与桥接安全单测（真实 HTTP/WS 回环，零 mock 假绿、零 sleep）。

import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import { WebSocket, WebSocketServer } from "ws";
import {
  isAllowedLoopbackHost,
  isSafeCdpToken,
  readOwnerHeader,
  timingSafeBearerMatch,
} from "../../dist-electron/cdpHelpers.js";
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

function httpRequest(port, reqPath, { method = "GET", headers = {} } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      { host: "127.0.0.1", port, path: reqPath, method, headers },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () =>
          resolve({
            status: res.statusCode ?? 0,
            body: Buffer.concat(chunks).toString("utf8"),
          }),
        );
      },
    );
    req.once("error", reject);
    req.end();
  });
}

test("cdpHelpers & cdpProxy: 鉴权、Host/Origin 拒收、白名单、重复 id 重写、二进制拒收与即时关闭", { timeout: 10000 }, async (t) => {
  assert.equal(timingSafeBearerMatch("Bearer secret123", "secret123"), true);
  assert.equal(timingSafeBearerMatch("Bearer secret124", "secret123"), false);
  assert.equal(timingSafeBearerMatch("Basic secret123", "secret123"), false);
  assert.equal(timingSafeBearerMatch(undefined, "secret123"), false);
  assert.equal(isAllowedLoopbackHost("127.0.0.1:4000", 4000), true);
  assert.equal(isAllowedLoopbackHost("localhost:4000", 4000), true);
  assert.equal(isAllowedLoopbackHost("[::1]:4000", 4000), true);
  assert.equal(isAllowedLoopbackHost("evil.com:4000", 4000), false);
  assert.equal(isAllowedLoopbackHost("127.0.0.1:9999", 4000), false);
  assert.equal(isSafeCdpToken("mesh-ctx-1"), true);
  assert.equal(isSafeCdpToken("bad token"), false);
  assert.equal(
    readOwnerHeader({ headers: { "x-mesh-owner": "sess-1" } }),
    "sess-1",
  );
  assert.equal(
    readOwnerHeader({ headers: { "x-mesh-owner": "bad\nval" } }),
    null,
  );

  let upstreamPort = 0;
  const contexts = new Set();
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
          { id: "main-target", type: "page", url: "meshagent://app/" },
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
  upstreamWss.on("connection", (ws) => {
    let pendingDelayedAttach = null;
    ws.on("message", (data) => {
      const msg = JSON.parse(String(data));
      if (
        msg.method === "Target.attachToTarget" &&
        msg.params?.targetId === "owned-target"
      ) {
        if (msg.params?.delayForRace) {
          pendingDelayedAttach = msg.id;
          return;
        }
        ws.send(
          JSON.stringify({ id: msg.id, result: { sessionId: "sess-owned-1" } }),
        );
        return;
      }
      if (msg.method === "Target.getTargets") {
        if (pendingDelayedAttach !== null) {
          const attachId = pendingDelayedAttach;
          pendingDelayedAttach = null;
          ws.send(
            JSON.stringify({
              id: attachId,
              result: { sessionId: "sess-owned-1" },
            }),
          );
        }
        ws.send(
          JSON.stringify({
            id: msg.id,
            result: {
              targetInfos: [
                {
                  targetId: "main-target",
                  type: "page",
                  url: "meshagent://app/",
                },
                {
                  targetId: "owned-target",
                  type: "page",
                  url: "https://example.com/",
                },
              ],
            },
          }),
        );
        return;
      }
      if (msg.method === "Browser.getVersion") {
        ws.send(
          JSON.stringify({ id: msg.id, result: { product: "test-browser" } }),
        );
        return;
      }
      if (msg.method === "Page.enable" || msg.method === "Runtime.evaluate") {
        ws.send(
          JSON.stringify({
            id: msg.id,
            sessionId: msg.sessionId,
            result: { ok: true },
          }),
        );
        return;
      }
      ws.send(
        JSON.stringify({
          id: msg.id,
          result: { bypassed: true, sessionId: "sess-evil" },
        }),
      );
    });
  });
  await new Promise((resolve) =>
    upstreamServer.listen(0, "127.0.0.1", resolve),
  );
  upstreamPort = upstreamServer.address().port;

  const selected = [];
  const tabManager = {
    targetMetadata: () => ({meshOwner:"sess-a", meshReclaimable:false}),
    getOwnedTargetIds: () => new Set(["owned-target"]),
    hasTargetId: (id) => id === "owned-target",
    getMainBrowserContextId: () => "main-ctx",
    getBlockedPorts: () => new Set([39771]),
    createIsolatedContext: () => {
      const id = `mesh-ctx-${contexts.size + 1}`;
      contexts.add(id);
      return id;
    },
    hasIsolatedContext: (id) => contexts.has(id),
    listIsolatedContextIds: () => [...contexts],
    disposeIsolatedContext: async (id) => contexts.delete(id),
    isTargetInfoAllowed: (info) => info?.targetId === "owned-target",
    isTargetAllowed: (id) => id === "owned-target",
    revokeTarget: () => undefined,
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
    activateByTargetId: (id) => Boolean(selected.push(id)),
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
    assert.equal((await httpRequest(proxy.port, "/json/list")).status, 401);
    assert.equal(
      (
        await httpRequest(proxy.port, "/json/list", {
          headers: { Authorization: "Bearer wrong" },
        })
      ).status,
      401,
    );
    assert.equal(
      (
        await httpRequest(proxy.port, "/json/list", {
          headers: { ...auth, Host: `evil.com:${proxy.port}` },
        })
      ).status,
      401,
    );
    assert.equal(
      (
        await httpRequest(proxy.port, "/json/close/main-target", {
          headers: auth,
        })
      ).status,
      403,
    );
    assert.equal(
      (
        await httpRequest(proxy.port, "/json/activate/main-target", {
          headers: auth,
        })
      ).status,
      403,
    );
    assert.equal(
      (
        await httpRequest(proxy.port, "/mesh/snapshot?owner=bad%20token", {
          headers: auth,
        })
      ).status,
      400,
    );
    assert.equal(
      (
        await httpRequest(proxy.port, "/mesh/snapshot?owner=ok", {
          method: "POST",
          headers: auth,
        })
      ).status,
      405,
    );

    const listRes = await httpRequest(proxy.port, "/json/list", {
      headers: auth,
    });
    assert.equal(listRes.status, 200);
    assert.deepEqual(
      JSON.parse(listRes.body).map((t) => t.id),
      ["owned-target"],
    );

    const cswshWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/browser`,
      {
        headers: { ...auth, Origin: "https://evil.com" },
      },
    );
    assert.match(
      String((await Promise.all([onceEvent(cswshWs, "error")]))[0]),
      /401/,
    );

    const badPageWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/page/main-target`,
      { headers: auth },
    );
    assert.match(
      String((await Promise.all([onceEvent(badPageWs, "error")]))[0]),
      /403/,
    );

    const browserWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/browser`,
      { headers: auth },
    );
    await onceEvent(browserWs, "open");
    assert.deepEqual(
      await sendJsonRpc(browserWs, { id: 1, method: "Browser.close" }),
      { id: 1, result: {} },
    );
    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 2,
          method: "Target.createTarget",
          params: { browserContextId: "unregistered" },
        })
      ).error.code,
      -32000,
    );
    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 3,
          method: "Target.createTarget",
          params: { browserContextId: "main-ctx" },
        })
      ).error.code,
      -32000,
    );
    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 4,
          method: "Target.createBrowserContext",
        })
      ).result.browserContextId,
      "mesh-ctx-1",
    );
    // 未启用 Target.setAutoAttach 时 Target.createTarget 必须即时返回，不得空等 1500ms。
    const timers = t.mock.method(globalThis, "setTimeout");
    const created = await sendJsonRpc(browserWs, {
      id: 41,
      method: "Target.createTarget",
      params: { url: "https://example.com/" },
    });
    assert.equal(created.result?.targetId, "owned-target");
    timers.mock.restore();
    assert.equal(timers.mock.callCount(), 0, "未启用 autoAttach 不应启动等待计时器");
    assert.deepEqual(
      (
        await sendJsonRpc(browserWs, {
          id: 5,
          method: "Target.getBrowserContexts",
        })
      ).result.browserContextIds,
      ["mesh-ctx-1"],
    );
    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 6,
          method: "Target.disposeBrowserContext",
          params: { browserContextId: "unknown" },
        })
      ).error.code,
      -32000,
    );

    for (const [idx, method] of [
      "Target.attachToBrowserTarget",
      "Browser.grantPermissions",
      "Browser.resetPermissions",
      "Browser.setPermission",
      "Browser.crash",
      "Browser.crashGpuProcess",
      "Browser.executeBrowserCommand",
      "Unknown.command",
    ].entries()) {
      assert.equal(
        (await sendJsonRpc(browserWs, { id: 100 + idx, method })).error?.code,
        -32000,
        method,
      );
    }

    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 200,
          method: "Target.attachToTarget",
          params: { targetId: "main-target" },
        })
      ).error?.code,
      -32000,
    );
    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 201,
          method: "Target.attachToTarget",
          params: { targetId: "owned-target" },
        })
      ).result?.sessionId,
      "sess-owned-1",
    );
    assert.deepEqual(
      (
        await sendJsonRpc(browserWs, {
          id: 202,
          sessionId: "sess-owned-1",
          method: "Page.enable",
        })
      ).result,
      { ok: true },
    );
    assert.deepEqual(
      (
        await sendJsonRpc(browserWs, {
          id: 203,
          sessionId: "sess-owned-1",
          method: "Runtime.evaluate",
          params: { expression: "1+1" },
        })
      ).result,
      { ok: true },
    );

    for (const [idx, req] of [
      { method: "Target.getTargets" },
      { method: "Target.attachToTarget", params: { targetId: "main-target" } },
      { method: "Target.attachToBrowserTarget" },
      { method: "Target.createBrowserContext" },
      { method: "Browser.setDownloadBehavior" },
      { method: "Browser.grantPermissions" },
      { method: "Browser.crash" },
      { method: "Page.setDownloadBehavior" },
    ].entries()) {
      assert.equal(
        (
          await sendJsonRpc(browserWs, {
            id: 300 + idx,
            sessionId: "sess-owned-1",
            ...req,
          })
        ).error?.code,
        -32000,
        req.method,
      );
    }

    assert.equal(
      (
        await sendJsonRpc(browserWs, {
          id: 350,
          sessionId: "sess-evil",
          method: "Runtime.evaluate",
        })
      ).error?.code,
      -32000,
    );

    await sendJsonRpc(browserWs,{id:351,sessionId:"sess-owned-1",method:"Page.bringToFront"});
    assert.deepEqual(selected,["owned-target"]);
    assert.equal(JSON.parse(listRes.body)[0].meshOwner,"sess-a");
    const dupReplies = [];
    const waitDupReplies = new Promise((resolve) => {
      const onDup = (data) => {
        const msg = JSON.parse(String(data));
        if (msg.id === 7) {
          dupReplies.push(msg);
          if (dupReplies.length === 2) {
            browserWs.off("message", onDup);
            resolve();
          }
        }
      };
      browserWs.on("message", onDup);
    });
    browserWs.send(
      JSON.stringify({
        id: 7,
        method: "Target.attachToTarget",
        params: { targetId: "owned-target", delayForRace: true },
      }),
    );
    browserWs.send(JSON.stringify({ id: 7, method: "Target.getTargets" }));
    await waitDupReplies;
    assert.ok(dupReplies.find((r) => typeof r.result?.sessionId === "string"));
    assert.deepEqual(
      dupReplies
        .find((r) => Array.isArray(r.result?.targetInfos))
        ?.result?.targetInfos?.map((t) => t.targetId),
      ["owned-target"],
    );

    const collideReply = await sendJsonRpc(browserWs, {
      id: 900_000_000,
      method: "Browser.getVersion",
    });
    assert.equal(collideReply.id, 900_000_000);
    assert.equal(collideReply.result?.product, "test-browser");

    const browserClosed = onceEvent(browserWs, "close");
    browserWs.send(Buffer.from([1, 2, 3]), { binary: true });
    assert.equal(await browserClosed, 1003);

    const pageWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/page/owned-target`,
      { headers: auth },
    );
    await onceEvent(pageWs, "open");
    assert.equal(
      (
        await sendJsonRpc(pageWs, {
          id: 400,
          method: "Page.setDownloadBehavior",
        })
      ).error?.code,
      -32000,
    );
    assert.equal(
      (await sendJsonRpc(pageWs, { id: 401, method: "Target.getTargets" }))
        .error?.code,
      -32000,
    );
    const pageClosed = onceEvent(pageWs, "close");
    pageWs.send(Buffer.from([9, 8, 7]), { binary: true });
    assert.equal(await pageClosed, 1003);

    const holdWs = new WebSocket(
      `ws://127.0.0.1:${proxy.port}/devtools/browser`,
      { headers: auth },
    );
    await onceEvent(holdWs, "open");
    const holdClosed = onceEvent(holdWs, "close");
    await proxy.close();
    await holdClosed;
  } finally {
    await proxy.close();
    for (const c of upstreamWss.clients) c.terminate();
    await new Promise((resolve) =>
      upstreamWss.close(() => upstreamServer.close(() => resolve())),
    );
  }
});
