import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import path from "node:path";

const require = createRequire(import.meta.url);
const pkg = require("../../package.json");
const root = path.dirname(require.resolve("playwright/package.json"));
const { browserTools } = require(path.join(root, "lib/mcp/browser/tools.js"));
const { Context } = require(path.join(root, "lib/mcp/browser/context.js"));

require("../../../../crates/server/src/workspace/browser_mcp_tools.cjs").install(
  root,
);

test("浏览器工具与桌面包使用同一精确版本", () => {
  assert.equal(
    pkg.dependencies["@playwright/mcp"],
    require("@playwright/mcp/package.json").version,
  );
});

function context() {
  const ctx = Object.create(Context.prototype);
  ctx._tabs = [];
  ctx._ensureBrowserContext = async () => ({
    browserContext: {
      newPage: async () => {
        ctx._currentTab = {
          headerSnapshot: async () => ({ title: "空白页", url: "about:blank" }),
        };
        ctx._tabs.push(ctx._currentTab);
      },
    },
  });
  return ctx;
}
async function run(ctx, name, args = {}) {
  let result;
  ctx.setRunningTool(name);
  await browserTools
    .find((t) => t.schema.name === name)
    .handle(ctx, args, {
      addTextResult: (text) => {
        result = text;
      },
      setIncludeSnapshot() {},
    });
  return result;
}

test("真实标签工具在空会话只读不建页，显式新建仍可用", async () => {
  const ctx = context();
  assert.match(
    await run(ctx, "browser_tabs", { action: "list" }),
    /No open tabs/,
  );
  await assert.rejects(run(ctx, "browser_snapshot"), /No open pages/);
  assert.equal(ctx.tabs().length, 0);
  await run(ctx, "browser_tabs", { action: "new" });
  assert.equal(ctx.tabs().length, 1);
});

test("慢字体等待单独到期，不占用抓图预算", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const ctx = context();
  let evaluated = false;
  globalThis.document = { fonts: { ready: new Promise(() => {}) } };
  t.after(() => {
    delete globalThis.document;
  });
  const tab = {
    page: {
      evaluate: async (fn) => {
        await fn();
        evaluated = true;
      },
    },
  };
  ctx._currentTab = tab;
  ctx.setRunningTool("browser_take_screenshot");
  const wait = ctx.ensureTab();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(evaluated, false);
  t.mock.timers.tick(1000);
  assert.equal(await wait, tab);
  assert.ok(evaluated);
  assert.equal(process.env.PW_TEST_SCREENSHOT_NO_FONTS_READY, "1");
});
