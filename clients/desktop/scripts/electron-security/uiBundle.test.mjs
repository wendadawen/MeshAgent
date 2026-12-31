// 桌面端前端热更目录解析、自动回滚与热切路径安全校验单元测试。

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  resolveInitialUiDistDir,
  rollbackUnconfirmedUiBundle,
  validateReloadUiDistDir,
} from "../../dist-electron/uiBundle.js";

test("uiBundle 启动计数自动回滚、确认保持与热切越界拒绝", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-ui-bundle-test-"));
  try {
    const appData = path.join(root, "data");
    const bundled = path.join(root, "bundled");
    const bundleDir = path.join(appData, "ui-bundles", "v0.10.41");
    fs.mkdirSync(bundled, { recursive: true });
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(path.join(bundled, "index.html"), "<html>bundled</html>");
    fs.writeFileSync(path.join(bundleDir, "index.html"), "<html>hot</html>");
    const activePath = path.join(appData, "ui-bundles", "active.json");
    const writeRec = (patch = {}) => {
      fs.writeFileSync(
        activePath,
        JSON.stringify({
          version: "0.10.41",
          min_native_version: "0.10.40",
          protocol_version: 5,
          bundle_dir: "v0.10.41",
          confirmed: false,
          boot_attempts: 0,
          ...patch,
        }),
      );
    };

    // 1. 前两次未确认启动放行热更目录，第三次超限自动清除并回落内置前端。
    writeRec();
    assert.equal(resolveInitialUiDistDir(appData, bundled, "0.10.40").dir, bundleDir);
    assert.equal(resolveInitialUiDistDir(appData, bundled, "0.10.40").dir, bundleDir);
    const rolled = resolveInitialUiDistDir(appData, bundled, "0.10.40");
    assert.equal(rolled.dir, bundled);
    assert.equal(rolled.usingBundle, false);
    assert.equal(fs.existsSync(activePath), false);

    // 2. 宿主升级到 >= 0.10.41 或低于 min_native_version 时均回落内置前端。
    writeRec({ confirmed: true });
    assert.equal(resolveInitialUiDistDir(appData, bundled, "0.10.41").dir, bundled);
    assert.equal(resolveInitialUiDistDir(appData, bundled, "0.10.39").dir, bundled);
    assert.equal(resolveInitialUiDistDir(appData, bundled, "0.10.40").dir, bundleDir);

    // 3. validateReloadUiDistDir 仅允许 ui-bundles 内部真实目录或内置目录。
    assert.equal(validateReloadUiDistDir(appData, bundled, bundleDir), fs.realpathSync(bundleDir));
    assert.equal(validateReloadUiDistDir(appData, bundled, bundled), bundled);
    assert.equal(validateReloadUiDistDir(appData, bundled, root), null);
    assert.equal(validateReloadUiDistDir(appData, bundled, path.join(appData, "ui-bundles")), null);

    // 4. 未确认热更崩溃回滚，已确认不回滚。
    writeRec({ confirmed: false });
    assert.equal(rollbackUnconfirmedUiBundle(appData), true);
    assert.equal(fs.existsSync(activePath), false);
    writeRec({ confirmed: true });
    assert.equal(rollbackUnconfirmedUiBundle(appData), false);
    assert.equal(fs.existsSync(activePath), true);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
