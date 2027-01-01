import assert from "node:assert/strict";
import test from "node:test";
import { rustCommands } from "./check-fast.mjs";

test("快检只改续传也要同时编译两端特性并执行单测", () => {
  const commands = rustCommands(new Set(["mesh-updater"]));
  assert.deepEqual(
    commands.map((args) => args[0]),
    ["clippy", "test"],
  );
  for (const args of commands) {
    assert.equal(args[args.indexOf("--features") + 1], "mesh-updater/desktop,mesh-updater/android");
    assert.equal(args[args.indexOf("-p") + 1], "mesh-updater");
  }
  for (const args of rustCommands(new Set(["mesh-server"]))) assert.ok(!args.includes("--features"));
});
