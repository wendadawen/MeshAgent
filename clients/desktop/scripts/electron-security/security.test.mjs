// Electron 桌面壳策略单测：ipcPolicy、mainHelpers 与 browserSecurity。

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  BlockedPortRegistry,
  installBrowserPartitionSecurity,
  isAllowedDevToolsRequest,
  isBlockedBrowserUrl,
  sanitizeNavigationUrl,
} from "../../dist-electron/browserSecurity.js";
import {
  ALLOWED_CORE_RPC_METHODS,
  isAllowedCoreRpcMethod,
  isAllowedMainUrl,
  isTrustedMainIpcSender,
} from "../../dist-electron/ipcPolicy.js";
import {
  FRAME_CHAIN_TRUNCATED_SENTINEL,
  isAllowedMainSubframeUrl,
  isValidBrowserBounds,
  isValidSessionId,
} from "../../dist-electron/mainHelpers.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..", "..", "..", "..");

test("ipcPolicy & mainHelpers: 顶层/子框架来源、blob 同源、IPC 参数边界与预览防逃逸", () => {
  const devUrl = "http://127.0.0.1:1420";
  assert.equal(isAllowedMainUrl("meshagent://app/", null), true);
  assert.equal(isAllowedMainUrl("meshagent://app/index.html", null), true);
  assert.equal(isAllowedMainUrl("about:blank", null), true);
  assert.equal(isAllowedMainUrl("http://127.0.0.1:1420/chat", devUrl), true);

  for (const denied of [
    "meshpreview://localhost/abc",
    "file:///etc/passwd",
    "http://evil.com/",
    "javascript:alert(1)",
    "meshagent://evil/",
    "meshagent://app:8080/",
    "meshagent://user:pass@app/",
    "http://127.0.0.1:1420/",
    " meshagent://app/",
    "meshagent://app/\n",
    "not a url",
  ]) {
    assert.equal(isAllowedMainUrl(denied, null), false, `denied: ${denied}`);
  }

  const mainFrame = { url: "meshagent://app/" };
  const subFrame = { url: "meshpreview://localhost/abc" };
  const wc = { mainFrame, isDestroyed: () => false };
  const win = { webContents: wc, isDestroyed: () => false };
  assert.equal(
    isTrustedMainIpcSender({ sender: wc, senderFrame: mainFrame }, win, null),
    true,
  );
  assert.equal(
    isTrustedMainIpcSender({ sender: wc, senderFrame: subFrame }, win, null),
    false,
  );
  assert.equal(
    isTrustedMainIpcSender({ sender: wc, senderFrame: null }, win, null),
    false,
  );
  assert.equal(
    isTrustedMainIpcSender({ sender: {}, senderFrame: mainFrame }, win, null),
    false,
  );
  assert.equal(
    isTrustedMainIpcSender(
      { sender: wc, senderFrame: { url: "about:blank" } },
      win,
      null,
    ),
    false,
  );
  assert.equal(
    isTrustedMainIpcSender(
      { sender: wc, senderFrame: mainFrame },
      { ...win, isDestroyed: () => true },
      null,
    ),
    false,
  );

  // 子框架 blob: 与 meshpreview:// 祖先链防两步逃逸
  assert.equal(
    isAllowedMainSubframeUrl("blob:meshagent://app/abc", null, [
      "meshagent://app/",
    ]),
    true,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:http://127.0.0.1:1420/abc", devUrl, [
      `${devUrl}/`,
    ]),
    true,
  );
  assert.equal(
    isAllowedMainSubframeUrl("about:blank", null, ["meshagent://app/"]),
    true,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshpreview://localhost/p1", null, [
      "meshagent://app/",
    ]),
    true,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:https://evil.com/abc", null, [
      "meshagent://app/",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:null/abc", null, ["meshagent://app/"]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshagent://app/", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:meshagent://app/abc", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:meshagent://app/abc", null, [
      "about:blank",
      "meshpreview://localhost/p1",
      "meshagent://app/",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshagent://app/", null, [
      "about:blank",
      "meshpreview://localhost/p1",
      "meshagent://app/",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("about:blank", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("about:srcdoc", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:meshagent://app/abc", null, ["about:blank"]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("blob:null/abc", "file:///tmp/index.html", [
      "meshagent://app/",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshagent://app/", null, [
      "blob:meshagent://app/preview-1",
      "meshagent://app/",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("about:blank", null, [
      "blob:meshagent://app/preview-1",
      "meshagent://app/",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshpreview://localhost/p2", null, [
      "meshagent://app/",
      FRAME_CHAIN_TRUNCATED_SENTINEL,
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshagent://app/", null, [
      "meshagent://app/",
      FRAME_CHAIN_TRUNCATED_SENTINEL,
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl(" meshpreview://localhost/p2", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("https://evil.com/", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshpreview://localhost/p1", null, []),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshpreview://localhost/p2", null, [
      "meshpreview://localhost/p1",
    ]),
    false,
  );
  assert.equal(
    isAllowedMainSubframeUrl("meshpreview://localhost/p2", null, [
      "meshpreview://localhost/p1",
      "meshagent://app/",
    ]),
    true,
  );

  // IPC 运行时参数边界校验
  assert.equal(isValidSessionId(undefined), true);
  assert.equal(isValidSessionId(null), true);
  assert.equal(isValidSessionId("sess-1"), true);
  assert.equal(isValidSessionId(123), false);
  assert.equal(
    isValidBrowserBounds({ x: 0, y: 0, width: 800, height: 600 }),
    true,
  );
  assert.equal(
    isValidBrowserBounds({ x: -10, y: -10, width: 1, height: 1 }),
    true,
  );
  assert.equal(
    isValidBrowserBounds({ x: 0, y: 0, width: 0, height: 600 }),
    false,
  );
  assert.equal(
    isValidBrowserBounds({ x: 0, y: 0, width: 800, height: -5 }),
    false,
  );
  assert.equal(
    isValidBrowserBounds({ x: 99_999, y: 0, width: 800, height: 600 }),
    false,
  );
  assert.equal(
    isValidBrowserBounds({ x: 0, y: 0, width: 99_999, height: 600 }),
    false,
  );
  assert.equal(
    isValidBrowserBounds({ x: Number.NaN, y: 0, width: 800, height: 600 }),
    false,
  );
  assert.equal(isValidBrowserBounds([0, 0, 800, 600]), false);
});

test("ipcPolicy: ALLOWED_CORE_RPC_METHODS 严格双向对齐 electron.ts 且排除全部内部回调", () => {
  const privateMethods = [
    "mesh_notify_clicked",
    "mesh_notify_closed",
    "mesh_window_focused",
    "mesh_window_reset",
    "mesh_local_hub_node_id",
    "mesh_fetch_html_preview",
    "mesh_resolve_initial_ui",
    "mesh_rollback_ui_bundle",
    "mesh_ui_ready",
    "mesh_select_ui",
    "mesh_wake_active",
  ];
  for (const internal of privateMethods) {
    assert.equal(isAllowedCoreRpcMethod(internal), false);
  }
  assert.equal(isAllowedCoreRpcMethod("mesh_unknown_cmd"), false);
  assert.equal(isAllowedCoreRpcMethod(123), false);
  assert.equal(isAllowedCoreRpcMethod("mesh_list_hubs"), true);

  const uiSrc = fs.readFileSync(
    path.join(REPO_ROOT, "clients/ui/src/bridge/electron.ts"),
    "utf8",
  );
  const uiMethods = new Set(
    [
      ...uiSrc.matchAll(
        /\b(?:call|callLocal)(?:<[^>]*>)?\(\s*"(mesh_[a-z0-9_]+)"/g,
      ),
    ].map((m) => m[1]),
  );
  const rpcSrc = fs.readFileSync(
    path.join(REPO_ROOT, "clients/desktop/core/src/rpc.rs"),
    "utf8",
  );
  const rpcAll = new Set(
    [...rpcSrc.matchAll(/"(mesh_[a-z0-9_]+)"\s*=>/g)].map((m) => m[1]),
  );

  assert.deepEqual(
    [...uiMethods].filter((m) => !ALLOWED_CORE_RPC_METHODS.has(m)),
    [],
  );
  assert.deepEqual(
    [...ALLOWED_CORE_RPC_METHODS].filter((m) => !uiMethods.has(m)),
    [],
  );
  assert.deepEqual(new Set([...ALLOWED_CORE_RPC_METHODS,...privateMethods]),rpcAll);
});

test("browserSecurity: 云元数据、IPv4 0/8、IPv6 loopback/ULA/site-local/mapped、通配 DNS 与动态端口防线", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-bsec-test-"));
  try {
    fs.writeFileSync(
      path.join(tmp, "server.json"),
      JSON.stringify({ listen_addr: "0.0.0.0:45123" }),
    );
    const reg = new BlockedPortRegistry(tmp);
    reg.setUpstreamPort(51234);
    reg.setCdpProxyPort(52345);
    reg.setDynamicHubPorts([53333, 0, 70000]);
    reg.addDynamicHubPort(54444);
    const ports = reg.ports();

    for (const p of [39771, 45123, 51234, 52345, 53333, 54444, 9222]) {
      assert.ok(ports.has(p));
    }
    assert.equal(ports.has(0), false);
    assert.equal(ports.has(70000), false);

    const blockedFrames = [
      "http://169.254.169.254/latest/meta-data/",
      "http://169.254.170.2/v2/credentials",
      "http://metadata.google.internal/computeMetadata/v1/",
      "http://sub.metadata.google.internal/",
      "http://100.100.100.200/latest/meta-data/",
      "http://2852039166/",
      "http://169.254.169.254.nip.io/",
      "http://foo-169-254-169-254.nip.io/latest/meta-data/",
      "http://foo-169-254-169-254.sslip.io/latest/meta-data/",
      "http://foo-169-254-169-254.xip.io/latest/meta-data/",
      "http://a169.254.169.254.nip.io/",
      "http://foo.bar.baz.10-0-0-1.sslip.io/",
      "http://foo.bar.baz.172-16-0-1.sslip.io/",
      "http://foo.bar.baz.192-168-1-1.sslip.io/",
      "http://foo.bar.baz.169-254-169-254.sslip.io/",
      "http://foo.bar.baz.127-0-0-1.sslip.io/",
      "http://foo.bar.baz.192-0-0-1.sslip.io/",
      "http://foo.bar.baz.192-0-2-1.sslip.io/",
      "http://foo.bar.baz.192-88-99-1.sslip.io/",
      "http://foo.bar.baz.198-18-0-1.sslip.io/",
      "http://foo.bar.baz.198-51-100-1.sslip.io/",
      "http://foo.bar.baz.203-0-113-10.sslip.io/",
      "http://foo.bar.baz.cb00710a.sslip.io/",
      "http://foo.bar.baz.255-255-255-255.sslip.io/",
      "http://192.0.2.1.nip.io/",
      "http://255.255.255.255.sslip.io/",
      "http://127.0.0.1.nip.io/",
      "http://0127-0-0-1.sslip.io/",
      "http://010-0-0-1.nip.io/",
      "http://0127.0.0.1.nip.io/",
      "http://foo.0127.0.0.1.nip.io/",
      "http://010000000001.nip.io/",
      "http://0x08-0-0-1.nip.io/",
      "http://0x5d.0xb8.0xd8.0x22.nip.io/",
      "http://127.1.nip.io/",
      "http://foo.bar.baz.a9fea9fe.sslip.io/",
      "http://foo.bar.baz.010-0-0-1.sslip.io/",
      "http://foo.bar.baz.x-93-184-216-34.sslip.io/",
      "http://0.0.0.0:45123/",
      "http://0.0.0.1:51234/json/list",
      "http://0.1.2.3:52345/",
      "http://127.0.0.1:53333/",
      "http://0177.0.0.1:54444/",
      "http://[::1]:39771/",
      "http://[::]:51234/",
      "http://[fc00::1]/",
      "http://[fd00:ec2::254]/",
      "http://[fd12:3456::1]:80/",
      "http://[fe80::1]/",
      "http://[fec0::1]/",
      "http://[::ffff:169.254.169.254]/",
      "http://[::ffff:a9fe:a9fe]/",
      "http://[::ffff:127.0.0.1]:51234/",
      "http://[::ffff:0.0.0.1]:52345/",
      "file:///etc/passwd",
      "javascript:alert(1)",
      "data:text/html,<script>alert(1)</script>",
      "meshagent://app/",
      "meshpreview://localhost/id",
    ];
    for (const url of blockedFrames) {
      assert.equal(
        isBlockedBrowserUrl(url, ports, { isFrame: true }),
        true,
        url,
      );
    }

    assert.equal(
      isBlockedBrowserUrl("https://example.com/path", ports, { isFrame: true }),
      false,
    );
    assert.equal(
      isBlockedBrowserUrl("http://foo.bar.baz.93-184-216-34.sslip.io/", ports, {
        isFrame: true,
      }),
      false,
    );
    assert.equal(
      isBlockedBrowserUrl("http://foo.bar.baz.5db8d822.sslip.io/", ports, {
        isFrame: true,
      }),
      false,
    );
    assert.equal(
      isBlockedBrowserUrl("http://localhost:5173/", ports, { isFrame: true }),
      false,
    );
    assert.equal(
      isBlockedBrowserUrl("data:image/png;base64,AA==", ports, {
        isFrame: false,
        resourceType: "image",
      }),
      false,
    );
    assert.equal(
      isBlockedBrowserUrl("ws://127.0.0.1:3000/hmr", ports, {
        isFrame: false,
        resourceType: "webSocket",
      }),
      false,
    );
    assert.equal(
      isBlockedBrowserUrl("ws://127.0.0.1:51234/devtools/browser", ports, {
        isFrame: false,
        resourceType: "webSocket",
      }),
      true,
    );
    assert.equal(
      sanitizeNavigationUrl("localhost:5173", ports),
      "http://localhost:5173/",
    );
    assert.equal(
      sanitizeNavigationUrl("localhost:51234", ports),
      "about:blank",
    );
    assert.equal(
      sanitizeNavigationUrl("example.com", ports),
      "https://example.com/",
    );

    let permResult = null;
    let checkHandler = null;
    let downloadHandler = null;
    let beforeRequestHandler = null;
    const fakeSession = {
      setPermissionRequestHandler: (fn) =>
        fn({}, "media", (allowed) => {
          permResult = allowed;
        }),
      setPermissionCheckHandler: (fn) => {
        checkHandler = fn;
      },
      on: (event, fn) => {
        if (event === "will-download") downloadHandler = fn;
      },
      webRequest: {
        onBeforeRequest: (fn) => {
          beforeRequestHandler = fn;
        },
      },
    };
    installBrowserPartitionSecurity(fakeSession, () => reg.ports());
    assert.equal(permResult, false);
    assert.equal(
      checkHandler(null, "clipboard-read", "https://example.com", {}),
      false,
    );
    let prevented = false;
    let canceled = false;
    downloadHandler(
      {
        preventDefault: () => {
          prevented = true;
        },
      },
      {
        cancel: () => {
          canceled = true;
        },
      },
    );
    assert.equal(prevented, true);
    assert.equal(canceled, true);
    let blockedDecision = null;
    let allowedDecision = null;
    beforeRequestHandler(
      { url: "http://169.254.169.254/", resourceType: "xhr" },
      (r) => {
        blockedDecision = r;
      },
    );
    beforeRequestHandler(
      { url: "https://example.com/", resourceType: "mainFrame" },
      (r) => {
        allowedDecision = r;
      },
    );
    assert.deepEqual(blockedDecision, { cancel: true });
    assert.deepEqual(allowedDecision, {});

    // 独立开发者工具窗口（getType() === "remote"）放行内置 devtools:// 资源，普通网页仍拦截
    assert.equal(
      isAllowedDevToolsRequest(
        "devtools://devtools/bundled/devtools_app.html",
        "remote",
      ),
      true,
    );
    assert.equal(
      isAllowedDevToolsRequest("devtools://theme/colors.css", "remote"),
      true,
    );
    assert.equal(
      isAllowedDevToolsRequest(
        "devtools://devtools/bundled/devtools_app.html",
        "window",
      ),
      false,
    );
    assert.equal(
      isAllowedDevToolsRequest("https://example.com/", "remote"),
      false,
    );
    let devToolsAllowed = null;
    let devToolsPageBlocked = null;
    beforeRequestHandler(
      {
        url: "devtools://devtools/bundled/devtools_app.html",
        resourceType: "mainFrame",
        webContents: { getType: () => "remote" },
      },
      (r) => {
        devToolsAllowed = r;
      },
    );
    beforeRequestHandler(
      {
        url: "devtools://devtools/bundled/devtools_app.html",
        resourceType: "mainFrame",
        webContents: { getType: () => "window" },
      },
      (r) => {
        devToolsPageBlocked = r;
      },
    );
    assert.deepEqual(devToolsAllowed, {});
    assert.deepEqual(devToolsPageBlocked, { cancel: true });
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
