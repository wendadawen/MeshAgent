// Rust 架构守卫边界测试：覆盖 #[path] 转义/原始字符串与 test-no-sleep 跨行/别名/空理由。

import assert from "node:assert/strict";
import test from "node:test";
import { findCrossLayerPathAttrs, findTestSleepLines } from "./rust.mjs";

test("V50-177: findCrossLayerPathAttrs 正确解码转义并避免普通原始字符串误报", () => {
  const forbid = new Set(["storage", "sessions", "gateway", "team"]);
  const file = "crates/server/src/workspace/evil.rs";

  // 双反斜杠 / Windows 样式、十六进制 \xHH、Unicode \u{...} 与续行符
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[path = "..\\\\team/mod.rs"] mod t;', file, forbid)],
    ["team"],
  );
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[path = "..\\x2fteam\\x2fmod.rs"] mod t;', file, forbid)],
    ["team"],
  );
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[path = "../\\\n  team/mod.rs"] mod t;', file, forbid)],
    ["team"],
  );
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[path = "../\\u{74}eam/mod.rs"] mod t;', file, forbid)],
    ["team"],
  );
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[cfg_attr(unix, path = "..\\x2fstorage.rs")] mod s;', file, forbid)],
    ["storage"],
  );
  // doc 原始字符串内的 path = "..." 不得误报
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[doc = r#"path = "../team/mod.rs""#] fn ok() {}', file, forbid)],
    [],
  );
  assert.deepEqual(
    [...findCrossLayerPathAttrs('#[doc = r##"#[cfg_attr(unix, path = "../team/mod.rs")]"##] fn ok() {}', file, forbid)],
    [],
  );
});

test("V50-177: findTestSleepLines 拦截跨行 sleep、sleep_ms、导入别名与空理由豁免", () => {
  const src = [
    "use std::thread::sleep as pause;",
    "use tokio::time::{sleep_until as wait_until};",
    "std::thread::sleep",
    "  (Duration::from_millis(1));",
    "std::thread::sleep_ms(10);",
    "pause(Duration::from_millis(2));",
    "wait_until(deadline).await;",
    "std::thread::sleep(Duration::from_millis(1)); // allow-sleep:   ",
    'let _ = "// allow-sleep: fake"; std::thread::sleep(Duration::from_millis(1));',
    "std::thread::sleep(Duration::from_millis(1)); // allow-sleep: 验证退避定时器",
  ].join("\n");
  assert.deepEqual(findTestSleepLines(src, 0), [3, 5, 6, 7, 8, 9]);
});

test("单测中的 interval 只能由虚拟时钟驱动", () => {
  const src = `#[tokio::test(start_paused = true)]
async fn virtual_clock() { let t = interval(d); }
#[tokio::test]
async fn real_clock() {
    let a = tokio::time::interval(d);
    let b = interval_at(now, d);
}`;
  assert.deepEqual(findTestSleepLines(src), [5, 6]);
});
