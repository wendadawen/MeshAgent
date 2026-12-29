// BrowserTargetScope 单元测试：覆盖 openerId 上下文绑定、多级销毁级联与隔离上下文自动登记 page/sub 回收。

import assert from "node:assert/strict";
import test from "node:test";
import { BrowserTargetScope } from "../../dist-electron/browserContexts.js";

test("BrowserTargetScope: openerId 严格校验上下文归属，杜绝孤儿白名单", () => {
  const scope = new BrowserTargetScope();
  scope.setMainTargetInfo({
    targetId: "main-page",
    browserContextId: "main-ctx",
  });

  // 未登记 browserContextId 的 opener 绝不能经 openerId 放行子目标。
  scope.addOwnedTarget("opener-no-ctx");
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "sub-orphan-1",
      type: "other",
      openerId: "opener-no-ctx",
      browserContextId: "unknown-ctx",
    }),
    false,
  );
  assert.equal(scope.isTargetAllowed("sub-orphan-1"), false);

  // 登记带非主上下文的 opener：缺失/为空/跨上下文/主上下文均拒绝，仅匹配同上下文放行。
  scope.registerCreatedTarget(
    { targetId: "opener-ok", browserContextId: "browser-ctx" },
    null,
  );
  for (const bad of [
    {
      targetId: "sub-missing-ctx",
      type: "worker",
      openerId: "opener-ok",
    },
    {
      targetId: "sub-empty-ctx",
      type: "worker",
      openerId: "opener-ok",
      browserContextId: "",
    },
    {
      targetId: "sub-cross-ctx",
      type: "worker",
      openerId: "opener-ok",
      browserContextId: "other-ctx",
    },
    {
      targetId: "sub-main-ctx",
      type: "worker",
      openerId: "opener-ok",
      browserContextId: "main-ctx",
    },
  ]) {
    assert.equal(scope.isTargetInfoAllowed(bad), false, bad.targetId);
    assert.equal(scope.isTargetAllowed(bad.targetId), false, bad.targetId);
  }

  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "sub-same-ctx",
      type: "worker",
      openerId: "opener-ok",
      browserContextId: "browser-ctx",
    }),
    true,
  );
  assert.equal(scope.isTargetAllowed("sub-same-ctx"), true);
});

test("BrowserTargetScope: deleteOwnedTarget 与销毁子目标级联清理派生白名单且不影响兄弟标签", () => {
  const scope = new BrowserTargetScope();
  scope.setMainTargetInfo({
    targetId: "main-page",
    browserContextId: "main-ctx",
  });
  scope.registerCreatedTarget(
    { targetId: "tab-a", browserContextId: "shared-ctx" },
    null,
  );
  scope.registerCreatedTarget(
    { targetId: "tab-b", browserContextId: "shared-ctx" },
    null,
  );

  // 多级派生：tab-a -> sub-a1 -> sub-a2；tab-b -> sub-b1。
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "sub-a1",
      type: "iframe",
      openerId: "tab-a",
      browserContextId: "shared-ctx",
    }),
    true,
  );
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "sub-a2",
      type: "worker",
      openerId: "sub-a1",
      browserContextId: "shared-ctx",
    }),
    true,
  );
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "sub-b1",
      type: "worker",
      openerId: "tab-b",
      browserContextId: "shared-ctx",
    }),
    true,
  );

  // 销毁 tab-a 应级联收回 sub-a1 与 sub-a2，保留 tab-b 与 sub-b1。
  scope.deleteOwnedTarget("tab-a");
  assert.equal(scope.isTargetAllowed("tab-a"), false);
  assert.equal(scope.isTargetAllowed("sub-a1"), false);
  assert.equal(scope.isTargetAllowed("sub-a2"), false);
  assert.equal(scope.isTargetAllowed("tab-b"), true);
  assert.equal(scope.isTargetAllowed("sub-b1"), true);

  // 直接对子目标执行 deleteTargetCascade 也应清空自身与后代。
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "sub-b2",
      type: "worker",
      openerId: "sub-b1",
      browserContextId: "shared-ctx",
    }),
    true,
  );
  const revoked = scope.deleteTargetCascade("sub-b1");
  assert.deepEqual([...revoked].sort(), ["sub-b1", "sub-b2"]);
  assert.equal(scope.isTargetAllowed("sub-b1"), false);
  assert.equal(scope.isTargetAllowed("sub-b2"), false);
  assert.equal(scope.isTargetAllowed("tab-b"), true);
});

test("BrowserTargetScope: takeContextForDispose 回收自动登记的 page 与全部派生子目标", () => {
  const partitions = [];
  const scope = new BrowserTargetScope((p) => partitions.push(p));
  scope.setMainTargetInfo({
    targetId: "main-page",
    browserContextId: "main-ctx",
  });

  const isoId = scope.createIsolatedContext();
  assert.equal(partitions.length, 1);
  assert.equal(scope.hasIsolatedContext(isoId), true);

  scope.registerCreatedTarget(
    { targetId: "iso-tab-1", browserContextId: "chromium-iso-1" },
    isoId,
  );
  // 经 allowedContextIds 自动登记的非受管 page 与子目标。
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "iso-auto-page",
      type: "page",
      browserContextId: "chromium-iso-1",
    }),
    true,
  );
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "iso-worker",
      type: "worker",
      openerId: "iso-auto-page",
      browserContextId: "chromium-iso-1",
    }),
    true,
  );
  assert.equal(scope.hasTargetId("iso-auto-page"), true);
  assert.equal(scope.isTargetAllowed("iso-worker"), true);

  const disposed = scope.takeContextForDispose(isoId);
  assert.ok(disposed);
  assert.equal(disposed.partition, partitions[0]);
  assert.deepEqual([...disposed.revokedTargetIds].sort(), [
    "iso-auto-page",
    "iso-tab-1",
    "iso-worker",
  ]);
  assert.equal(scope.hasIsolatedContext(isoId), false);
  assert.equal(scope.hasTargetId("iso-tab-1"), false);
  assert.equal(scope.hasTargetId("iso-auto-page"), false);
  assert.equal(scope.isTargetAllowed("iso-worker"), false);
  // 上下文销毁后不再放行新 target。
  assert.equal(
    scope.isTargetInfoAllowed({
      targetId: "iso-late-page",
      type: "page",
      browserContextId: "chromium-iso-1",
    }),
    false,
  );
});
