import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  buildMacTarArgs,
  buildStagePackageJson,
  copyRuntimeNodeModules,
  findCachedElectronZip,
  readWorkspaceVersionFromToml,
  resolveElectronDist,
} from "./pack-mac.mjs";

test("findCachedElectronZip 支持根目录与哈希子目录查找对应架构 Electron 压缩包", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-pack-mac-test-"));
  try {
    assert.equal(findCachedElectronZip(root, "45.8.2", "arm64"), null);

    const nestedDir = path.join(root, "c2aad34434ac");
    fs.mkdirSync(nestedDir, { recursive: true });
    const otherZip = path.join(nestedDir, "electron-v35.7.5-darwin-arm64.zip");
    const targetZip = path.join(nestedDir, "electron-v45.8.2-darwin-arm64.zip");
    fs.writeFileSync(otherZip, "other");
    fs.writeFileSync(targetZip, "target");

    assert.equal(findCachedElectronZip(root, "45.8.2", "arm64"), targetZip);
    assert.equal(findCachedElectronZip(root, "45.8.2", "x64"), null);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("resolveElectronDist 优先复用 node_modules/electron/dist 与 target/electron-dist-cache", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-pack-dist-test-"));
  try {
    const electronDir = path.join(root, "node_modules", "electron");
    const targetDir = path.join(root, "target");
    const emptyCache = path.join(root, "empty-cache");
    fs.mkdirSync(electronDir, { recursive: true });
    fs.mkdirSync(targetDir, { recursive: true });
    fs.mkdirSync(emptyCache, { recursive: true });

    // 均不存在时安全回退 null（交给 electron-builder 正常下载）
    assert.equal(
      resolveElectronDist(
        electronDir,
        "45.8.2",
        "arm64",
        targetDir,
        emptyCache,
      ),
      null,
    );

    // 命中 target/electron-dist-cache/<ver>-<arch>/Electron.app 时直接复用
    const cachedDist = path.join(
      targetDir,
      "electron-dist-cache",
      "45.8.2-arm64",
    );
    fs.mkdirSync(path.join(cachedDist, "Electron.app"), { recursive: true });
    assert.equal(
      resolveElectronDist(
        electronDir,
        "45.8.2",
        "arm64",
        targetDir,
        emptyCache,
      ),
      cachedDist,
    );

    // 若 node_modules/electron/dist/Electron.app 存在则最高优先级
    const pkgDist = path.join(electronDir, "dist");
    fs.mkdirSync(path.join(pkgDist, "Electron.app"), { recursive: true });
    assert.equal(
      resolveElectronDist(
        electronDir,
        "45.8.2",
        "arm64",
        targetDir,
        emptyCache,
      ),
      pkgDist,
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("readWorkspaceVersionFromToml 严格限定于 [workspace.metadata.meshagent] 节且不越节误抓", () => {
  const normal = [
    "[workspace.package]",
    'version = "0.1.0"',
    "[workspace.metadata.meshagent]",
    'version = "0.10.8" # release',
    "[workspace.dependencies]",
    'version = "9.9.9"',
  ].join("\n");
  assert.equal(readWorkspaceVersionFromToml(normal), "0.10.8");

  const missing = [
    "[workspace.metadata.meshagent]",
    "# 暂无 version 字段",
    "[workspace.package]",
    'version = "0.1.0"',
  ].join("\n");
  assert.equal(readWorkspaceVersionFromToml(missing), null);

  const singleQuoted =
    "[workspace.metadata.meshagent]\nversion = '1.2.3+build.1'\n";
  assert.equal(readWorkspaceVersionFromToml(singleQuoted), "1.2.3+build.1");

  const rootDotted =
    'workspace.metadata.meshagent.version = "2.0.0"\n[workspace.package]\nversion = "0.1.0"\n';
  assert.equal(readWorkspaceVersionFromToml(rootDotted), "2.0.0");

  const wronglyNestedDotted =
    '[workspace.package]\nworkspace.metadata.meshagent.version = "9.9.9"\n';
  assert.equal(readWorkspaceVersionFromToml(wronglyNestedDotted), null);
});

test("buildMacTarArgs 使用标准 gzip 3 级快速归档参数", () => {
  assert.deepEqual(
    buildMacTarArgs("/tmp/macos", "/tmp/macos/MeshAgent.app.tar.gz"),
    [
      "-C",
      "/tmp/macos",
      "--options",
      "gzip:compression-level=3",
      "-czf",
      "/tmp/macos/MeshAgent.app.tar.gz",
      "MeshAgent.app",
    ],
  );
});

test("copyRuntimeNodeModules 按 (realPkgDir, dest) 去重、保留 bundled/未声明嵌入依赖、处理双 root 冲突并免疫软链环", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-copy-nm-test-"));
  try {
    const clientsNm = path.join(root, "clients", "node_modules");
    const desktopDir = path.join(root, "clients", "desktop");
    const desktopNm = path.join(desktopDir, "node_modules");
    const externalNm = path.join(root, "external", "node_modules");
    const destNm = path.join(root, "stage", "node_modules");
    fs.mkdirSync(desktopNm, { recursive: true });
    fs.mkdirSync(externalNm, { recursive: true });

    const writePkg = (dir, pkg) => {
      fs.mkdirSync(dir, { recursive: true });
      fs.writeFileSync(path.join(dir, "package.json"), JSON.stringify(pkg));
      fs.writeFileSync(
        path.join(dir, "index.js"),
        `module.exports = "${pkg.version}";\n`,
      );
    };

    // 1. 顶层 fsevents@2.3.3 与 playwright 内嵌 fsevents@2.3.2 并存；同时保留 bundledDependencies 与未声明嵌入依赖。
    writePkg(path.join(clientsNm, "fsevents"), {
      name: "fsevents",
      version: "2.3.3",
    });
    writePkg(path.join(clientsNm, "playwright"), {
      name: "playwright",
      version: "1.50.0",
      dependencies: { fsevents: "2.3.2", "bundled-pkg": "1.0.0" },
      bundledDependencies: ["bundled-pkg"],
    });
    writePkg(path.join(clientsNm, "playwright", "node_modules", "fsevents"), {
      name: "fsevents",
      version: "2.3.2",
    });
    writePkg(
      path.join(clientsNm, "playwright", "node_modules", "bundled-pkg"),
      {
        name: "bundled-pkg",
        version: "1.0.0",
      },
    );
    writePkg(
      path.join(clientsNm, "playwright", "node_modules", "embedded-helper"),
      {
        name: "embedded-helper",
        version: "0.9.0",
      },
    );
    fs.symlinkSync(
      path.join(clientsNm, "playwright"),
      path.join(clientsNm, "playwright", "self-loop"),
    );

    // 2. 外部共享依赖（不在 searchRoots 内）同时被 pkg-a 与 pkg-b 引用：两侧均需各拷贝一份。
    const linkDep = (target, dest) => {
      fs.mkdirSync(path.dirname(dest), { recursive: true });
      fs.symlinkSync(target, dest);
    };
    writePkg(path.join(externalNm, "shared-ext"), {
      name: "shared-ext",
      version: "3.0.0",
    });
    writePkg(path.join(clientsNm, "pkg-a"), {
      name: "pkg-a",
      version: "1.0.0",
      dependencies: { "shared-ext": "3.0.0", dup: "2.0.0" },
    });
    linkDep(
      path.join(externalNm, "shared-ext"),
      path.join(clientsNm, "pkg-a", "node_modules", "shared-ext"),
    );
    writePkg(path.join(clientsNm, "pkg-b"), {
      name: "pkg-b",
      version: "1.0.0",
      dependencies: { "shared-ext": "3.0.0", dup: "1.0.0" },
    });
    linkDep(
      path.join(externalNm, "shared-ext"),
      path.join(clientsNm, "pkg-b", "node_modules", "shared-ext"),
    );

    // 3. 双 root 冲突：pkg-a 经 clients/node_modules/dup@2.0.0 占用顶层 dest/dup，pkg-b 引用 desktop/node_modules/dup@1.0.0 自动隔离至 pkg-b/node_modules/dup。
    writePkg(path.join(clientsNm, "dup"), { name: "dup", version: "2.0.0" });
    writePkg(path.join(desktopNm, "dup"), { name: "dup", version: "1.0.0" });
    linkDep(
      path.join(clientsNm, "dup"),
      path.join(clientsNm, "pkg-a", "node_modules", "dup"),
    );
    linkDep(
      path.join(desktopNm, "dup"),
      path.join(clientsNm, "pkg-b", "node_modules", "dup"),
    );

    copyRuntimeNodeModules(
      ["fsevents", "playwright", "pkg-a", "pkg-b"],
      destNm,
      {
        searchFrom: desktopDir,
        workspaceNodeModules: clientsNm,
      },
    );

    const readVer = (...segs) =>
      JSON.parse(
        fs.readFileSync(path.join(destNm, ...segs, "package.json"), "utf8"),
      ).version;
    assert.equal(readVer("fsevents"), "2.3.3");
    assert.equal(readVer("playwright", "node_modules", "fsevents"), "2.3.2");
    assert.equal(readVer("playwright", "node_modules", "bundled-pkg"), "1.0.0");
    assert.equal(
      readVer("playwright", "node_modules", "embedded-helper"),
      "0.9.0",
    );
    assert.equal(readVer("pkg-a", "node_modules", "shared-ext"), "3.0.0");
    assert.equal(readVer("pkg-b", "node_modules", "shared-ext"), "3.0.0");
    assert.equal(readVer("dup"), "2.0.0");
    assert.equal(readVer("pkg-b", "node_modules", "dup"), "1.0.0");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("copyRuntimeNodeModules 保留先拷入子依赖、拷贝被提升 bundledDependencies 并兼容软链 @scope 与 node_modules 环", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-copy-edge-test-"));
  try {
    const clientsNm = path.join(root, "clients", "node_modules");
    const desktopDir = path.join(root, "clients", "desktop");
    const desktopNm = path.join(desktopDir, "node_modules");
    const extScope = path.join(root, "ext-scope");
    const destNm = path.join(root, "stage", "node_modules");
    fs.mkdirSync(desktopNm, { recursive: true });
    fs.mkdirSync(extScope, { recursive: true });

    const writePkg = (dir, pkg) => {
      fs.mkdirSync(dir, { recursive: true });
      fs.writeFileSync(path.join(dir, "package.json"), JSON.stringify(pkg));
      fs.writeFileSync(
        path.join(dir, "index.js"),
        `module.exports = "${pkg.version}";\n`,
      );
    };

    // 1. 顺序 ["sub", "parent"]：sub 指向 parent/node_modules/sub，parent 后到不得删掉已拷入的 sub。
    writePkg(path.join(clientsNm, "parent"), {
      name: "parent",
      version: "2.0.0",
      dependencies: { sub: "1.0.0", "hoisted-bundle": "4.0.0" },
      bundledDependencies: ["hoisted-bundle"],
    });
    writePkg(path.join(clientsNm, "parent", "node_modules", "sub"), {
      name: "sub",
      version: "1.0.0",
    });
    fs.symlinkSync(
      path.join(clientsNm, "parent", "node_modules", "sub"),
      path.join(desktopNm, "sub"),
    );

    // 2. hoisted-bundle 被提升到 clients/node_modules（不在 parent/node_modules 内），仍需由 BFS 拷贝。
    writePkg(path.join(clientsNm, "hoisted-bundle"), {
      name: "hoisted-bundle",
      version: "4.0.0",
    });

    // 2b. 本地存在的 bundledDependencies 包若依赖了被提升到外层的传递依赖，也必须随 BFS 拷贝。
    writePkg(path.join(clientsNm, "bundled-with-hoisted"), {
      name: "bundled-with-hoisted",
      version: "1.0.0",
      dependencies: { "local-b": "1.0.0" },
      bundledDependencies: ["local-b"],
    });
    writePkg(
      path.join(clientsNm, "bundled-with-hoisted", "node_modules", "local-b"),
      {
        name: "local-b",
        version: "1.0.0",
        dependencies: { "hoisted-from-local-b": "6.0.0" },
      },
    );
    writePkg(path.join(clientsNm, "hoisted-from-local-b"), {
      name: "hoisted-from-local-b",
      version: "6.0.0",
    });

    // 3. 软链 @scope 目录与软链 node_modules 自指环。
    writePkg(path.join(extScope, "tool"), {
      name: "@myscope/tool",
      version: "1.2.3",
    });
    fs.symlinkSync(
      extScope,
      path.join(clientsNm, "parent", "node_modules", "@myscope"),
    );
    writePkg(path.join(clientsNm, "loop-nm"), {
      name: "loop-nm",
      version: "1.0.0",
    });
    fs.symlinkSync(
      path.join(clientsNm, "loop-nm"),
      path.join(clientsNm, "loop-nm", "node_modules"),
    );

    copyRuntimeNodeModules(
      ["sub", "parent", "loop-nm", "bundled-with-hoisted"],
      destNm,
      {
        searchFrom: desktopDir,
        workspaceNodeModules: clientsNm,
      },
    );

    const readVer = (...segs) =>
      JSON.parse(
        fs.readFileSync(path.join(destNm, ...segs, "package.json"), "utf8"),
      ).version;
    assert.equal(readVer("parent"), "2.0.0");
    assert.equal(readVer("parent", "node_modules", "sub"), "1.0.0");
    assert.equal(readVer("hoisted-bundle"), "4.0.0");
    assert.equal(
      readVer("bundled-with-hoisted", "node_modules", "local-b"),
      "1.0.0",
    );
    assert.equal(readVer("hoisted-from-local-b"), "6.0.0");
    assert.equal(
      readVer("parent", "node_modules", "@myscope", "tool"),
      "1.2.3",
    );
    assert.equal(readVer("loop-nm"), "1.0.0");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("buildStagePackageJson 继承仓库 SPDX 许可证 LicenseRef-MITNC-1.0 且绝不回退 MIT", () => {
  const desktopDir = path.resolve(
    path.dirname(fileURLToPath(import.meta.url)),
    "..",
  );
  const realPkg = JSON.parse(
    fs.readFileSync(path.join(desktopDir, "package.json"), "utf8"),
  );
  const staged = buildStagePackageJson(realPkg, "0.10.8", desktopDir);
  assert.equal(staged.license, "LicenseRef-MITNC-1.0");
  assert.notEqual(staged.license, "MIT");
  assert.equal(staged.version, "0.10.8");

  assert.equal(
    buildStagePackageJson(
      { license: "LicenseRef-MITNC-1.0" },
      "1.0.0",
      desktopDir,
    ).license,
    "LicenseRef-MITNC-1.0",
  );
  assert.throws(() => buildStagePackageJson({}, "1.0.0", desktopDir));
  assert.throws(() =>
    buildStagePackageJson({ license: "   " }, "1.0.0", desktopDir),
  );
  assert.throws(() =>
    buildStagePackageJson(
      { license: "SEE LICENSE IN   " },
      "1.0.0",
      desktopDir,
    ),
  );
  assert.throws(() =>
    buildStagePackageJson({ license: "SEE LICENSE IN" }, "1.0.0", desktopDir),
  );
  assert.throws(() =>
    buildStagePackageJson(
      { license: "SEE LICENSE IN ./NO_SUCH_FILE" },
      "1.0.0",
      desktopDir,
    ),
  );
  assert.throws(() =>
    buildStagePackageJson(
      { license: "SEE LICENSE IN ../../../../etc/passwd" },
      "1.0.0",
      desktopDir,
    ),
  );
  assert.throws(() =>
    buildStagePackageJson(
      { license: "SEE LICENSE IN /etc/passwd" },
      "1.0.0",
      desktopDir,
    ),
  );

  // 校验复合 SPDX 表达式解析及越界软链/目录拦截
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-license-test-"));
  try {
    const fakeDesktop = path.join(tmp, "clients", "desktop");
    fs.mkdirSync(fakeDesktop, { recursive: true });
    fs.writeFileSync(
      path.join(tmp, "LICENSE"),
      "// SPDX-License-Identifier: MIT OR Apache-2.0\n",
    );
    assert.equal(
      buildStagePackageJson(
        { license: "SEE LICENSE IN ../../LICENSE" },
        "1.0.0",
        fakeDesktop,
      ).license,
      "MIT OR Apache-2.0",
    );
    // 校验块注释尾随 */ 剥离且不跨行捕获
    fs.writeFileSync(
      path.join(tmp, "BLOCK_LICENSE"),
      "/* SPDX-License-Identifier: MIT OR Apache-2.0 */\nEXTRA_LINE\n",
    );
    assert.equal(
      buildStagePackageJson(
        { license: "SEE LICENSE IN ../../BLOCK_LICENSE" },
        "1.0.0",
        fakeDesktop,
      ).license,
      "MIT OR Apache-2.0",
    );
    fs.writeFileSync(
      path.join(tmp, "EMPTY_SPDX_LICENSE"),
      "/* SPDX-License-Identifier:    \nApache-2.0 */\n",
    );
    assert.throws(() =>
      buildStagePackageJson(
        { license: "SEE LICENSE IN ../../EMPTY_SPDX_LICENSE" },
        "1.0.0",
        fakeDesktop,
      ),
    );
    fs.writeFileSync(
      path.join(tmp, "EMPTY_BLOCK_SPDX_LICENSE"),
      "/* SPDX-License-Identifier: */\n",
    );
    assert.throws(() =>
      buildStagePackageJson(
        { license: "SEE LICENSE IN ../../EMPTY_BLOCK_SPDX_LICENSE" },
        "1.0.0",
        fakeDesktop,
      ),
    );
    for (const [name, content] of [
      ["UNCLOSED_BLOCK_LICENSE", "/* SPDX-License-Identifier: MIT\n"],
      ["STRAY_CLOSE_LINE_LICENSE", "// SPDX-License-Identifier: MIT */\n"],
      [
        "DOUBLE_BLOCK_LICENSE",
        "/* SPDX-License-Identifier: MIT */ /* extra */\n",
      ],
    ]) {
      fs.writeFileSync(path.join(tmp, name), content);
      assert.throws(() =>
        buildStagePackageJson(
          { license: `SEE LICENSE IN ../../${name}` },
          "1.0.0",
          fakeDesktop,
        ),
      );
    }
    // 校验以 ".." 开头的合法仓内文件名（如 ..LICENSE）不被误判为路径穿越
    fs.writeFileSync(
      path.join(tmp, "..LICENSE"),
      "SPDX-License-Identifier: LicenseRef-MITNC-1.0\n",
    );
    assert.equal(
      buildStagePackageJson(
        { license: "SEE LICENSE IN ../../..LICENSE" },
        "1.0.0",
        fakeDesktop,
      ).license,
      "LicenseRef-MITNC-1.0",
    );
    const outsideFile = path.join(
      os.tmpdir(),
      `mesh-outside-lic-${process.pid}.txt`,
    );
    fs.writeFileSync(outsideFile, "SPDX-License-Identifier: Apache-2.0\n");
    const escapeLink = path.join(tmp, "ESCAPE_LICENSE");
    fs.symlinkSync(outsideFile, escapeLink);
    try {
      assert.throws(() =>
        buildStagePackageJson(
          { license: "SEE LICENSE IN ../../ESCAPE_LICENSE" },
          "1.0.0",
          fakeDesktop,
        ),
      );
      assert.throws(() =>
        buildStagePackageJson(
          { license: "SEE LICENSE IN ../../clients" },
          "1.0.0",
          fakeDesktop,
        ),
      );
    } finally {
      fs.rmSync(outsideFile, { force: true });
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
