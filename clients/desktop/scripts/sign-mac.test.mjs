import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { buildOpensslConfig } from "./setup-mac-cert.mjs";
import {
  buildCodesignArgs,
  collectSignTargets,
  DEFAULT_LOCAL_CERT_NAME,
  isMachOFile,
  parseCodesignIdentities,
  selectSigningIdentity,
} from "./sign-mac.mjs";

const MACHO_64_LE = Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x00, 0x00, 0x00, 0x00]);
const SHA1_DEV = "1111111111111111111111111111111111111111";
const SHA1_LOCAL = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const SHA1_OTHER = "2222222222222222222222222222222222222222";

test("parseCodesignIdentities 仅解析有效代码签名身份并忽略失效项", () => {
  const output = [
    `  1) ${SHA1_DEV.toLowerCase()} "Developer ID Application: Example Corp (TEAM123456)"`,
    `  2) ${SHA1_LOCAL} "${DEFAULT_LOCAL_CERT_NAME}"`,
    `  3) ${SHA1_OTHER} "Untrusted Cert" (CSSMERR_TP_NOT_TRUSTED)`,
    "     2 valid identities found",
  ].join("\n");

  assert.deepEqual(parseCodesignIdentities(output), [
    { sha1: SHA1_DEV, name: "Developer ID Application: Example Corp (TEAM123456)" },
    { sha1: SHA1_LOCAL, name: DEFAULT_LOCAL_CERT_NAME },
  ]);
  assert.deepEqual(parseCodesignIdentities("     0 valid identities found\n"), []);
});

test("selectSigningIdentity 按显式覆盖 > Developer ID > 本机固定证书 > ad-hoc 优先级选择", () => {
  const both = [
    { sha1: SHA1_LOCAL, name: DEFAULT_LOCAL_CERT_NAME },
    { sha1: SHA1_DEV, name: "Developer ID Application: Example Corp (TEAM123456)" },
  ];

  // 1. 显式 "-" 强制 ad-hoc
  assert.deepEqual(selectSigningIdentity("-", both), {
    identity: "-",
    mode: "adhoc",
    label: "ad-hoc (-)",
    explicit: true,
  });

  // 2. 显式 Developer ID
  assert.equal(
    selectSigningIdentity("Developer ID Application: Custom", []).mode,
    "developer_id",
  );

  // 3. 显式本地证书名
  assert.equal(selectSigningIdentity("Custom Local Cert", []).mode, "local_cert");

  // 4. 自动选择优先 Developer ID（返回 SHA-1 避免重名歧义）
  const autoDev = selectSigningIdentity(undefined, both);
  assert.equal(autoDev.identity, SHA1_DEV);
  assert.equal(autoDev.mode, "developer_id");
  assert.equal(autoDev.explicit, false);

  // 5. 仅有本机固定证书时自动命中
  const autoLocal = selectSigningIdentity("", [{ sha1: SHA1_LOCAL, name: DEFAULT_LOCAL_CERT_NAME }]);
  assert.equal(autoLocal.identity, SHA1_LOCAL);
  assert.equal(autoLocal.mode, "local_cert");

  // 6. 无匹配证书时回退 ad-hoc
  const fallback = selectSigningIdentity(undefined, [{ sha1: SHA1_OTHER, name: "Unrelated Cert" }]);
  assert.equal(fallback.identity, "-");
  assert.equal(fallback.mode, "adhoc");
  assert.equal(fallback.explicit, false);
});

test("buildCodesignArgs 对不同签名模式生成正确的参数（自建证书禁用在线时间戳）", () => {
  assert.deepEqual(
    buildCodesignArgs("/tmp/App.app", { identity: SHA1_DEV, mode: "developer_id" }),
    ["--force", "--options", "runtime", "--timestamp", "--sign", SHA1_DEV, "/tmp/App.app"],
  );
  assert.deepEqual(
    buildCodesignArgs("/tmp/App.app", { identity: SHA1_LOCAL, mode: "local_cert" }),
    ["--force", "--timestamp=none", "--sign", SHA1_LOCAL, "/tmp/App.app"],
  );
  assert.deepEqual(buildCodesignArgs("/tmp/App.app", { identity: "-", mode: "adhoc" }), [
    "--force",
    "--sign",
    "-",
    "/tmp/App.app",
  ]);
});

test("collectSignTargets 严格按由内向外顺序收集 Mach-O 与嵌套包并跳过脚本与软链", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-sign-test-"));
  try {
    const app = path.join(root, "MeshAgent.app");
    const writeBin = (rel, data = MACHO_64_LE) => {
      const full = path.join(app, rel);
      fs.mkdirSync(path.dirname(full), { recursive: true });
      fs.writeFileSync(full, data);
      return full;
    };

    const mainBin = writeBin("Contents/MacOS/MeshAgent");
    const helperBin = writeBin(
      "Contents/Frameworks/MeshAgent Helper.app/Contents/MacOS/MeshAgent Helper",
    );
    const helperApp = path.join(app, "Contents/Frameworks/MeshAgent Helper.app");
    const fwMain = writeBin(
      "Contents/Frameworks/Electron Framework.framework/Versions/A/Electron Framework",
    );
    const fwDylib = writeBin(
      "Contents/Frameworks/Electron Framework.framework/Versions/A/Libraries/libffmpeg.dylib",
    );
    const fwHelper = writeBin(
      "Contents/Frameworks/Electron Framework.framework/Versions/A/Helpers/chrome_crashpad_handler",
    );
    const fwBundle = path.join(app, "Contents/Frameworks/Electron Framework.framework");
    const sidecar = writeBin("Contents/Resources/bin/mesh-server");
    const nativeNode = writeBin("Contents/Resources/app/node_modules/fsevents/fsevents.node");
    const shellScript = writeBin(
      "Contents/Resources/app/node_modules/playwright-core/bin/reinstall.sh",
      Buffer.from("#!/bin/sh\necho hi\n"),
    );
    const symlinkBin = path.join(app, "Contents/Resources/bin/mesh-server-link");
    fs.symlinkSync(sidecar, symlinkBin);

    assert.equal(isMachOFile(sidecar), true);
    assert.equal(isMachOFile(shellScript), false);
    assert.equal(isMachOFile(symlinkBin), false);

    const targets = collectSignTargets(app);
    assert.ok(targets.includes(fwDylib));
    assert.ok(targets.includes(fwHelper));
    assert.ok(targets.includes(sidecar));
    assert.ok(targets.includes(nativeNode));
    assert.ok(targets.includes(fwBundle));
    assert.ok(targets.includes(helperApp));
    assert.equal(targets.at(-1), app);

    // 主二进制由外层包统一封签，不重复作为独立叶目标；脚本与软链必须跳过。
    assert.equal(targets.includes(mainBin), false);
    assert.equal(targets.includes(helperBin), false);
    assert.equal(targets.includes(fwMain), false);
    assert.equal(targets.includes(shellScript), false);
    assert.equal(targets.includes(symlinkBin), false);

    // 由内向外顺序断言：叶 Mach-O 先于 framework，framework 先于 Helper.app，外层 .app 最后。
    assert.ok(targets.indexOf(fwDylib) < targets.indexOf(fwBundle));
    assert.ok(targets.indexOf(fwHelper) < targets.indexOf(fwBundle));
    assert.ok(targets.indexOf(sidecar) < targets.indexOf(app));
    assert.ok(targets.indexOf(fwBundle) < targets.indexOf(helperApp));
    assert.ok(targets.indexOf(helperApp) < targets.indexOf(app));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("buildOpensslConfig 生成标准 codeSigning 扩展配置且拦截空名称", () => {
  const cfg = buildOpensslConfig("MeshAgent Local Signing");
  assert.match(cfg, /^CN = MeshAgent Local Signing$/m);
  assert.match(cfg, /extendedKeyUsage = critical, codeSigning/);
  assert.match(cfg, /keyUsage = critical, digitalSignature/);
  assert.throws(() => buildOpensslConfig("   "));
});
