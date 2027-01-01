// 桌面端前端热更单真源解析、首屏看门狗、静态资源协议 404/软链/LRU 缓存与 JPEG 帧头解析单测。

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { parseJpegDimensions } from "../../dist-electron/mainHelpers.js";
import {
  clearActiveUiFileFallback,
  createAppProtocolHandler,
  createUiConfirmWatchdog,
  resolveInitialUiFromCore,
  validateReloadUiDistDir,
} from "../../dist-electron/uiBundle.js";

test("uiBundle 单一真源校验、热切越界拒绝与首屏确认看门狗", async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-ui-bundle-test-"));
  try {
    const appData = path.join(root, "data");
    const bundled = path.join(root, "bundled");
    const bundleDir = path.join(appData, "ui-bundles", "v0.10.41");
    fs.mkdirSync(bundled, { recursive: true });
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(path.join(bundled, "index.html"), "<html>bundled</html>");
    fs.writeFileSync(path.join(bundleDir, "index.html"), "<html>hot</html>");

    // 1. validateReloadUiDistDir 仅允许 ui-bundles 内部真实目录或内置目录。
    assert.equal(
      validateReloadUiDistDir(appData, bundled, bundleDir),
      fs.realpathSync(bundleDir),
    );
    assert.equal(validateReloadUiDistDir(appData, bundled, bundled), bundled);
    assert.equal(validateReloadUiDistDir(appData, bundled, root), null);
    assert.equal(
      validateReloadUiDistDir(appData, bundled, path.join(appData, "ui-bundles")),
      null,
    );

    // 2. resolveInitialUiFromCore 对 Rust 返回结果做路径越界校验并透传 confirmed。
    assert.deepEqual(resolveInitialUiFromCore(appData, bundled, null), {
      dir: bundled,
      usingBundle: false,
      version:null,
      confirmed: true,
    });
    assert.deepEqual(
      resolveInitialUiFromCore(appData, bundled, {
        dir: bundleDir,
        version: "0.10.41",
        confirmed: false,
      }),
      {
        dir: fs.realpathSync(bundleDir),
        usingBundle: true,
        version:"0.10.41",
        confirmed: false,
      },
    );
    assert.deepEqual(
      resolveInitialUiFromCore(appData, bundled, {
        dir: root,
        version: "0.10.41",
        confirmed: true,
      }),
      {
        dir: bundled,
        usingBundle: false,
      version:null,
        confirmed: true,
      },
    );

    // 3. 崩溃兜底清盘 helper。
    const activePath = path.join(appData, "ui-bundles", "active.json");
    fs.writeFileSync(activePath, "{}");
    clearActiveUiFileFallback(appData);
    assert.equal(fs.existsSync(activePath), false);

    // 4. 看门狗超时回调触发；提前 disarm 则绝不触发。
    let fired = 0;
    const wd1 = createUiConfirmWatchdog(20, () => {
      fired += 1;
    });
    wd1.arm();
    assert.equal(wd1.isArmed(), true);
    wd1.disarm();
    assert.equal(wd1.isArmed(), false);

    await new Promise((resolve) => {
      const wd2 = createUiConfirmWatchdog(15, () => {
        fired += 1;
        resolve();
      });
      wd2.arm();
    });
    assert.equal(fired, 1);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("appProtocolHandler: 缺失带扩展名资源返回 404、防软链逃逸与 /assets/* 不可变 LRU 缓存", async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-app-proto-test-"));
  try {
    const dirA = path.join(root, "dist-a");
    const dirB = path.join(root, "dist-b");
    const secretFile = path.join(root, "secret.js");
    fs.mkdirSync(path.join(dirA, "assets"), { recursive: true });
    fs.mkdirSync(path.join(dirB, "assets"), { recursive: true });
    fs.writeFileSync(path.join(dirA, "index.html"), "<html>a</html>");
    fs.writeFileSync(path.join(dirA, "assets", "app.js"), "console.log('a');");
    fs.writeFileSync(path.join(dirB, "index.html"), "<html>b</html>");
    fs.writeFileSync(path.join(dirB, "assets", "app.js"), "console.log('b');");
    fs.writeFileSync(secretFile, "SECRET");
    fs.symlinkSync(secretFile, path.join(dirA, "assets", "escape.js"));

    let currentDir = dirA;
    const handler = createAppProtocolHandler(() => currentDir, "default-src 'self'");

    // 1. SPA 无扩展名路由回落 index.html 且 no-store。
    const spa = await handler({ url: "meshagent://app/settings/general" });
    assert.equal(spa.status, 200);
    assert.equal(await spa.text(), "<html>a</html>");
    assert.equal(spa.headers.get("cache-control"), "no-store");

    // 2. 缺失带扩展名资源严格返回 404（绝不伪装成 200 index.html）。
    for (const missing of [
      "meshagent://app/assets/missing.js",
      "meshagent://app/missing.css",
      "meshagent://app/mod.wasm",
    ]) {
      const res = await handler({ url: missing });
      assert.equal(res.status, 404, missing);
    }

    // 3. 软链逃逸返回 403。
    const escaped = await handler({ url: "meshagent://app/assets/escape.js" });
    assert.equal(escaped.status, 403);

    // 4. /assets/* 携带 immutable Cache-Control 并命中内存 LRU（删盘仍可命中，切目录立即失效）。
    const asset1 = await handler({ url: "meshagent://app/assets/app.js" });
    assert.equal(asset1.status, 200);
    assert.equal(
      asset1.headers.get("cache-control"),
      "public, max-age=31536000, immutable",
    );
    assert.equal(await asset1.text(), "console.log('a');");

    fs.rmSync(path.join(dirA, "assets", "app.js"));
    const assetCached = await handler({ url: "meshagent://app/assets/app.js" });
    assert.equal(assetCached.status, 200);
    assert.equal(await assetCached.text(), "console.log('a');");

    currentDir = dirB;
    const assetB = await handler({ url: "meshagent://app/assets/app.js" });
    assert.equal(assetB.status, 200);
    assert.equal(await assetB.text(), "console.log('b');");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("parseJpegDimensions: 解析 SOF0 与 SOF2 帧头宽高并拒绝非法缓冲", () => {
  // 最小合法 SOF0 JPEG 头：SOI + APP0(4B) + SOF0(width=960, height=540)
  const sof0 = Buffer.from([
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x0b,
    0x08, 0x02, 0x1c, 0x03, 0xc0, 0x01, 0x01, 0x11, 0x00,
  ]);
  assert.deepEqual(parseJpegDimensions(sof0), { width: 960, height: 540 });

  // Progressive SOF2 JPEG 头：SOI + SOF2(width=1280, height=720)
  const sof2 = Buffer.from([
    0xff, 0xd8, 0xff, 0xc2, 0x00, 0x0b, 0x08, 0x02, 0xd0, 0x05, 0x00, 0x01,
    0x01, 0x11, 0x00,
  ]);
  assert.deepEqual(parseJpegDimensions(sof2), { width: 1280, height: 720 });

  assert.equal(parseJpegDimensions(Buffer.from([0x89, 0x50, 0x4e, 0x47])), null);
  assert.equal(parseJpegDimensions(Buffer.from([0xff, 0xd8, 0xff, 0xd9])), null);
});

test("旧页面回执不能替刚切换的版本确认首屏",async()=>{
  const {UiNavigation}=await import("../../dist-electron/uiNavigation.js");
  const ready=Promise.withResolvers();
  const calls=[];
  const core={invoke:async(method,params)=>{
    if(method!=="mesh_ui_ready")return;
    calls.push(params.version);
    return calls.length===1 ? ready.promise : true;
  }};
  let url;
  const win={isDestroyed:()=>false,loadURL:async(value)=>{url=value}};
  const ui=new UiNavigation("","","meshagent://app/",()=>core,()=>win);
  await ui.load();
  await ui.ready(url);
  assert.deepEqual(calls,[]);
  ui.select({dir:"a", version:"1.0.0",usingBundle:true,confirmed:false});
  await ui.load();
  const previous=url;
  const stale=ui.ready(previous);
  ui.select({dir:"b",version:"1.0.1",usingBundle:true,confirmed:false});
  await ui.load();
  ready.resolve(true);
  await stale;
  await ui.ready(previous);
  assert.equal(ui.active.confirmed,false);
  await ui.ready(url);
  assert.equal(ui.active.confirmed,true);
  assert.deepEqual(calls,["1.0.0","1.0.1"]);
});
