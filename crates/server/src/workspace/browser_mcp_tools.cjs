// 只在独立 MCP 子进程内适配锁定版本，不修改磁盘上的依赖。
const fs = require("node:fs");
const path = require("node:path");

function install(root) {
  const browser = path.join(root, "lib/mcp/browser");
  const { Context } = require(path.join(browser, "context.js"));
  const { browserTools } = require(path.join(browser, "tools.js"));
  const tabs = browserTools.find((tool) => tool.schema.name === "browser_tabs");
  const handle = tabs.handle;
  tabs.handle = async (context, params, response) => {
    await context.ensureBrowserContext();
    return handle(context, params, response);
  };
  // 截图前给字体独立预算。超时后使用当前字形，保留完整的截图动作预算。
  process.env.PW_TEST_SCREENSHOT_NO_FONTS_READY = "1";
  const ensure = Context.prototype.ensureTab;
  Context.prototype.ensureTab = async function () {
    if (this._runningToolName === "browser_navigate") return ensure.call(this);
    await this.ensureBrowserContext();
    if (this._runningToolName === "browser_tabs") return this.currentTab();
    const tab = this.currentTabOrDie();
    if (this._runningToolName === "browser_take_screenshot") {
      // 限时放在页面内，超时后 CDP 调用本身也会结束并释放后台绘制。
      await tab.page.evaluate(async () => {
        let timer;
        try {
          await Promise.race([
            document.fonts.ready,
            new Promise((resolve) => {
              timer = setTimeout(resolve, 800);
            }),
          ]);
        } finally {
          clearTimeout(timer);
        }
      });
    }
    return tab;
  };
}
module.exports = { install };

// node -e 的首个参数为 CLI，npx 按需安装时从它提供的 .bin 目录解析。
if (module.id === "[eval]") {
  const [, requested, version, ...args] = process.argv;
  const cli =
    requested ||
    process.env.PATH.split(path.delimiter)
      .map((dir) => path.join(dir, "playwright-mcp"))
      .find((candidate) => fs.existsSync(candidate));
  const entry = fs.realpathSync(cli);
  const local = require("node:module").createRequire(entry);
  if (local("./package.json").version !== version)
    throw Error("浏览器工具版本不一致");
  install(path.dirname(local.resolve("playwright/package.json")));
  process.argv = [process.execPath, entry, ...args];
  local(entry);
}
