#!/usr/bin/env node
// 仅真机测试使用。按行原样转发 ACP，不记录正文、目录、原生 ID 或 MCP 配置。
import { spawn } from "node:child_process";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { createInterface } from "node:readline";

const model = "grok-4.7[context=256k,reasoning_effort=low,fast=false]";
const command = process.env.MESH_LIVE_PROBE;
const wanted = { model: "grok-4.7", reasoning_effort: "low", fast: "false" };
const seen = new Set();
const record = (message) => appendFileSync("../live-acp.log", `${message}\n`);
if (process.argv[2] !== "acp" || !process.env.CURSOR_CONFIG_DIR) process.exit(1);

const maxPrompts = Number.parseInt(process.env.MESH_LIVE_MAX_PROMPTS || "1", 10);
if (!Number.isInteger(maxPrompts) || maxPrompts < 1 || maxPrompts > 3) {
  record("拒绝：非法的单进程推理上限");
  process.exit(1);
}

const childEnv = { ...process.env };
if (existsSync("../proxy.json")) {
  const { url } = JSON.parse(readFileSync("../proxy.json", "utf8"));
  if (typeof url !== "string" || !url.startsWith("http://127.0.0.1:")) {
    record("拒绝：非本机回环代理地址");
    process.exit(1);
  }
  for (const key of [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
  ]) {
    childEnv[key] = url;
  }
  childEnv.NO_PROXY = "127.0.0.1,localhost";
  childEnv.no_proxy = "127.0.0.1,localhost";
}

const bin = process.env.MESH_REAL_CURSOR_BIN || "agent";
const cli = spawn(bin, ["acp"], { stdio: ["pipe", "pipe", "ignore"], env: childEnv });
let shuttingDown = false;
const stop = () => {
  shuttingDown = true;
  cli.kill("SIGTERM");
};
process.on("SIGTERM", stop);
process.on("SIGINT", stop);
cli.on("close", (code, signal) => {
  if (!shuttingDown) record(`cli_exit ${code ?? signal ?? "unknown"}`);
  process.stdin.destroy();
});
const hub = createInterface({ input: process.stdin });
hub.on("close", () => {
  shuttingDown = true;
  cli.stdin.end();
});

let selection, confirmed, permission;
let prompts = 0;
let activePromptId = null;

function block(reason) {
  shuttingDown = true;
  record(`拒绝：${reason}`);
  hub.close();
  cli.stdin.end();
  process.stdin.destroy();
}

hub.on("line", (line) => {
  const { method, id, params } = JSON.parse(line);
  if (method === "session/set_config_option") {
    const { sessionId, configId, value } = params;
    if (
      prompts > 0 ||
      seen.has(configId) ||
      !Object.hasOwn(wanted, configId) ||
      wanted[configId] !== value ||
      (selection ? selection.session !== sessionId || !selection.acked : configId !== "model")
    ) {
      return block("模型、档位或参数所属线程不匹配");
    }
    seen.add(configId);
    confirmed = false;
    selection = { id, session: sessionId, model, option: configId, acked: false };
  } else if (method === "session/set_model") {
    // 驱动在参数化 ID 被拒后可能尝试白名单原值（高档），不能让该回退到达 CLI。
    if (prompts > 0 || selection || ![model, "grok-4.7-low"].includes(params.modelId)) {
      return block(
        params.modelId === "grok-4.7[context=256k,reasoning_effort=high,fast=true]"
          ? "驱动回退到 Grok 4.7 high/fast"
          : "非指定低档或重复切换模型",
      );
    }
    selection = { id, session: params.sessionId, model: params.modelId };
  } else if (method === "session/prompt") {
    if (
      !confirmed ||
      activePromptId !== null ||
      prompts >= maxPrompts ||
      !selection ||
      selection.session !== params.sessionId
    ) {
      return block("未确认本会话低档或超出推理次数上限");
    }
    prompts += 1;
    activePromptId = id;
    record(`prompt ${selection.model}`);
  } else if (
    method &&
    !["initialize", "session/new", "session/load", "session/cancel"].includes(method)
  ) {
    return block("意外 ACP 方法");
  }
  cli.stdin.write(`${line}\n`);
});

createInterface({ input: cli.stdout }).on("line", (line) => {
  const frame = JSON.parse(line);
  if (selection && !frame.method && frame.id === selection.id) {
    if (frame.error || !frame.result) {
      return block(`CLI 拒绝模型或参数，错误码 ${frame.error?.code}`);
    }
    if (selection.option) {
      const settings = frame.result.configOptions;
      const matches = (key) => settings?.find((c) => c.id === key)?.currentValue === wanted[key];
      if (!matches(selection.option) || !matches("model")) {
        return block("CLI 配置回执与请求不一致");
      }
      selection.acked = true;
      confirmed = Object.keys(wanted).every(matches);
    } else {
      confirmed = true;
    }
  }
  if (frame.method === "session/update") {
    const update = frame.params?.update;
    if (update?.sessionUpdate === "agent_message_chunk") {
      const text = typeof update.content === "string" ? update.content : update.content?.text;
      const prefix = "\n\nError: RetriableError: ";
      if (typeof text === "string" && text.startsWith(prefix)) {
        const reason = text.slice(prefix.length);
        if (reason.length > 0 && !/[\r\n]/.test(reason)) {
          record(
            reason.startsWith("Connection ")
              ? "vendor_error_tail connection"
              : "vendor_error_tail other",
          );
        }
      }
    }
  }
  if (!frame.method && activePromptId !== null && frame.id === activePromptId) {
    if (frame.error) {
      record(`rpc_error ${frame.error.code ?? "unknown"}`);
    }
    activePromptId = null;
  }
  // Auto 在驱动内部自动审批，必须在转交 Hub 之前与 Ask 一样核验原始请求。
  if (frame.method === "session/request_permission") {
    const { sessionId, toolCall: tool, options } = frame.params;
    if (
      prompts === 0 ||
      !command ||
      permission ||
      !selection ||
      sessionId !== selection.session ||
      !options?.some((o) => o.kind === "allow_once") ||
      tool?.kind !== "execute" ||
      ![command, `\`${command}\``].includes(tool.title) ||
      (tool.rawInput != null && tool.rawInput.command !== command)
    ) {
      return block("非指定探针的审批");
    }
    permission = true;
  }
  process.stdout.write(`${line}\n`);
});
