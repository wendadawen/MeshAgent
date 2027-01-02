// 每次验收使用独立 HOME、Hub 和两份真实 Link 凭据，只在回环代理切断桌面连接。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once, EventEmitter } from "node:events";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { createServer, connect } from "node:net";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";

const { chromium } = createRequire(new URL("../../clients/package.json", import.meta.url))(
  "playwright-core",
);
const target = resolve(process.env.TARGET_DIR ?? "target");
const host = "127.0.0.1";
const deadline = 15000;

async function bounded(promise, detail) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(detail)), deadline);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

async function proxy(cleanups) {
  const sockets = new Set();
  const gate = { online: true };
  const server = createServer((client) => {
    if (!gate.online || !gate.port) return client.destroy();
    const upstream = connect(gate.port, host);
    for (const socket of [client, upstream]) {
      sockets.add(socket);
      socket.on("error", () => socket.destroy());
      socket.on("close", () => {
        sockets.delete(socket);
        client.destroy();
        upstream.destroy();
      });
    }
    client.pipe(upstream).pipe(client);
  });
  gate.cut = () => {
    gate.online = false;
    for (const socket of sockets) socket.destroy();
  };
  server.listen(0, host);
  await once(server, "listening");
  cleanups.push(async () => {
    gate.cut();
    await new Promise((resolve) => server.close(resolve));
  });
  gate.listen = server.address().port;
  assert.notEqual(gate.listen, 39771);
  return gate;
}

function launch(binary, args, env, cleanups, log) {
  const proc = spawn(join(target, "debug", binary), args, {
    cwd: env.HOME,
    env,
  });
  const done = new Promise((resolve) => proc.on("close", resolve));
  cleanups.push(async () => {
    proc.stdin.end();
    const timer = setTimeout(() => proc.kill("SIGKILL"), 5000);
    try {
      assert.equal(await done, 0, binary + " 退出异常");
    } finally {
      clearTimeout(timer);
    }
  });
  log(binary, proc.pid);
  proc.on("error", (err) => log(String(err)));
  proc.stdin.on("error", (err) => log(String(err)));
  proc.stderr.on("data", (data) => log(binary, data.toString().trim()));
  return { stdin: proc.stdin, lines: createInterface({ input: proc.stdout }) };
}

const methods = new Set([
  "mesh_list_hubs",
  "mesh_update_state",
  "mesh_update_config",
  "mesh_connect",
  "mesh_disconnect",
  "mesh_hub_state",
  "mesh_send_command",
  "mesh_local_hub_status",
  "mesh_notify",
  "mesh_take_pending_notification",
  "mesh_dismiss_session_notifications",
]);

async function link(browser, name, env, cleanups, log, hubId, fail) {
  const home = join(env.HOME, name);
  // core 有独立的后台更新调度器，必须在进程启动前关掉，再走 RPC 确认。
  writeFileSync(join(home, "updater.json"), JSON.stringify({ autoCheck: false }), { mode: 0o600 });
  const { stdin, lines } = launch(
    "mesh-desktop-core",
    [],
    { ...env, HOME: home, MESHAGENT_APP_DATA_DIR: home },
    cleanups,
    log,
  );
  const phone = name === "phone";
  const page = await browser.newPage({
    viewport: { width: phone ? 390 : 1440, height: 820 },
    deviceScaleFactor: phone ? 3 : 1,
    hasTouch: phone,
    isMobile: phone,
    serviceWorkers: "block",
  });
  page.setDefaultTimeout(deadline);
  page.on("pageerror", fail);
  page.on("console", (msg) => log(name, msg.type(), msg.text()));
  const pending = new Map();
  const holds = new Map();
  let id = 0;
  const events = new EventEmitter();
  let dispatch = Promise.resolve();
  lines.on("line", (line) => {
    let frame;
    try {
      frame = JSON.parse(line);
    } catch (err) {
      fail(err);
      return;
    }
    if (frame.type === "response") {
      const request = pending.get(frame.id);
      if (!request) return;
      if (frame.ok) {
        events.emit(request.type, request.params.command);
        request.resolve(frame.result);
      } else {
        log(name, request.type, frame.error);
        request.reject(new Error(JSON.stringify(frame.error)));
      }
    } else if (frame.event === "bridge") {
      const data = frame.payload;
      for (const { event, seq } of data.envelopes ?? (data.envelope ? [data.envelope] : [])) {
        events.emit(event.type, event);
        const s = event.session;
        if (s) log(name, seq, s.title, s.status, s.updated_at, s.unread);
      }
      if (data.connection) {
        log(name, data.connection.state, data.connection.connGen);
        events.emit(data.connection.state, data.connection);
      }
      dispatch = dispatch
        .then(() => page.evaluate((event) => window.dispatchBridge(event), data))
        .catch(fail);
    }
    // notify_show 等宿主事件到此为止，不启动系统通知或应用。
  });
  async function invoke(method, params = {}) {
    if (!methods.has(method) || (params.hubId && params.hubId !== hubId)) {
      const err = new Error("意外宿主请求 " + method);
      fail(err);
      throw err;
    }
    const seq = ++id;
    const type = params.command?.type ?? method;
    log(name, seq, type, params.command?.session_id);
    try {
      const result = await bounded(
        new Promise((resolve, reject) => {
          pending.set(seq, { resolve, reject, type, params });
          stdin.write(JSON.stringify({ id: seq, method, params }) + "\n");
        }),
        type + " 没有响应",
      );
      await holds.get(type);
      return result;
    } finally {
      pending.delete(seq);
    }
  }
  assert.equal((await invoke("mesh_update_config")).autoCheck, false);
  await page.exposeFunction("invokeCore", invoke);
  await page.addInitScript(() => {
    const listeners = new Set();
    window.dispatchBridge = (event) => listeners.forEach((fn) => fn(event));
    window.__MESH_ELECTRON__ = {
      platform: "linux",
      invoke: window.invokeCore,
      onBridgeEvent(fn) {
        listeners.add(fn);
        return () => listeners.delete(fn);
      },
      onHostResume: () => () => {},
      window: {
        setBadge() {},
        isFullScreen: async () => false,
        onFullScreenChange: () => () => {},
      },
    };
  });
  const origin = "http://mesh.localhost";
  await page.route("**/*", (route) => {
    const url = new URL(route.request().url());
    if (url.origin !== origin || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
    return route.fulfill({
      path: join(target, "ui-dist-check", url.pathname === "/" ? "index.html" : url.pathname),
    });
  });
  await page.goto(origin);
  await page.locator("[data-session-id]").first().waitFor();
  return {
    page,
    wait: (type) => bounded(once(events, type), name + " 未收到 " + type),
    /** 扣住某类响应，调用返回值后才交给页面，用来在数据到达前固定取样。 */
    hold(type) {
      const gate = Promise.withResolvers();
      holds.set(type, gate.promise);
      return () => {
        holds.delete(type);
        gate.resolve();
      };
    },
    command: (command) => invoke("mesh_send_command", { hubId, command }),
  };
}

export async function run(suite) {
  const artifacts = join(target, "browser");
  mkdirSync(artifacts, { recursive: true });
  const root = mkdtempSync(join(artifacts, "run-"));
  const env = {
    HOME: root,
    TMPDIR: root,
    PATH: "/usr/bin:/bin",
    LANG: "en_US.UTF-8",
    TOKIO_WORKER_THREADS: "2",
  };
  const cleanups = [];
  const logs = [];
  const log = (...args) => logs.push(new Date().toISOString() + " " + JSON.stringify(args));
  let browser;
  let failed = false;
  let closing = false;
  const interrupt = Promise.withResolvers();
  const fail = (err) => {
    if (!closing) interrupt.reject(err);
  };
  const stop = () => fail(new Error("测试中断"));
  process.on("SIGINT", stop);
  process.on("SIGTERM", stop);
  interrupt.promise.catch(() => {});
  try {
    const gate = await proxy(cleanups);
    const hub = launch("examples/browser_hub", [String(gate.listen)], env, cleanups, log);
    const lines = hub.lines[Symbol.asyncIterator]();
    for (;;) {
      const { value } = await bounded(lines.next(), "历史准备超时");
      if (value === "seeded") break;
      assert.match(value, /^历史 \d+ \d+$/);
      log(value);
    }
    const { address, hubId } = JSON.parse((await bounded(lines.next(), "Hub 未启动")).value);
    const [ip, port] = address.split(":");
    assert.equal(ip, host);
    gate.port = Number(port);
    assert.notEqual(gate.port, 39771);
    assert.equal((await bounded(lines.next(), "Link 配对超时")).value, "ready");
    const server = await chromium.launchServer({
      host,
      port: 0,
      channel: "chrome",
      headless: true,
      env,
      handleSIGINT: false,
      handleSIGTERM: false,
      args: [
        "--disable-crashpad-for-testing",
        "--use-mock-keychain",
        "--password-store=basic",
        "--disable-background-networking",
        "--disable-sync",
        "--disable-breakpad",
        "--host-resolver-rules=MAP * ~NOTFOUND",
      ],
    });
    // macOS 上 Chrome 的辅助进程可能继承管道，主进程退出后及时关闭本次启动的管道。
    const chrome = server.process();
    log("chrome", chrome.pid);
    chrome.once("exit", () => chrome.stdio.forEach((pipe) => pipe?.destroy()));
    cleanups.push(() => server.close());
    assert.notEqual(new URL(server.wsEndpoint()).port, "39771");
    browser = await chromium.connect(server.wsEndpoint());
    const links = await Promise.all(
      ["desktop", "phone"].map((name) => link(browser, name, env, cleanups, log, hubId, fail)),
    );
    await Promise.race([suite(...links, gate), interrupt.promise]);
  } catch (err) {
    failed = true;
    log(err.stack);
    const dir = mkdtempSync(join(artifacts, "failure-"));
    console.error("失败现场", dir);
    await Promise.allSettled(
      (browser?.contexts() ?? [])
        .flatMap((c) => c.pages())
        .map(async (page, i) => {
          await page.screenshot({ path: join(dir, i + ".png"), timeout: 5000 });
          log(i, await page.locator("body").innerText());
        }),
    );
    writeFileSync(join(dir, "trace.log"), logs.join("\n"));
    throw err;
  } finally {
    closing = true;

    await Promise.allSettled((browser?.contexts() ?? []).map((c) => c.close()));
    await browser?.close().catch((err) => log(String(err)));

    const results = await Promise.allSettled(cleanups.reverse().map((fn) => fn()));
    rmSync(root, { recursive: true, force: true });
    process.off("SIGINT", stop);
    process.off("SIGTERM", stop);
    if (!failed) for (const r of results) if (r.status === "rejected") throw r.reason;
  }
}
