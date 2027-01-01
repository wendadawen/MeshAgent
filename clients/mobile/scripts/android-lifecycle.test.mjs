import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const source = (name) => readFileSync(new URL("../android-src/" + name + ".kt", import.meta.url), "utf8");
const activity = source("MainActivity");

test("主窗口和重建窗口都能订阅事件", () => {
  const caps = JSON.parse(readFileSync(new URL("../src-tauri/capabilities/default.json", import.meta.url)));
  assert.deepEqual(caps.windows, ["main", "main-*"]);
  assert.deepEqual(caps.permissions, ["core:event:allow-listen", "core:event:allow-unlisten"]);
});

test("渲染连续失败时限制自动重试，保留手动恢复并取消旧窗口任务", () => {
  assert.match(activity, /rendererFailures <= MAX_RENDERER_RETRIES/);
  assert.match(activity, /setOnClickListener[\s\S]*recreate\(\)/);
  assert.match(activity, /override fun onDestroy[\s\S]*removeCallbacks\(recoverRenderer\)/);
});

