#!/usr/bin/env node
// 仅真机测试使用。按行原样转发 ACP，不记录正文、目录、原生 ID 或 MCP 配置。
import { createHash } from "node:crypto";
import { spawn } from "node:child_process";
import { appendFileSync, existsSync, readFileSync, renameSync } from "node:fs";
import { createInterface } from "node:readline";

const model = "grok-4.7[context=256k,reasoning_effort=low,fast=false]";
const command = process.env.MESH_LIVE_PROBE;
const wanted = {model: 'grok-4.7', reasoning_effort: 'low', fast: 'false'};
const seen = new Set();
const record = (message) => appendFileSync("../live-acp.log", `${message}\n`);
if (process.argv[2] !== "acp" || !process.env.CURSOR_CONFIG_DIR) process.exit(1);
const cli = spawn(process.env.MESH_REAL_CURSOR_BIN || "agent", ["acp"], { stdio: ["pipe", "pipe", "ignore"] });
cli.on("close", () => process.stdin.destroy());
const hub = createInterface({ input: process.stdin });
hub.on("close", () => cli.stdin.end());

let selection, confirmed, prompted, permission, cut;
function block(reason) {
  record(`拒绝：${reason}`);
  hub.close();
  process.stdin.destroy();
}

hub.on("line", (line) => {
  const { method, id, params } = JSON.parse(line);
  if (method === "session/set_config_option") {
    const {sessionId, configId, value} = params;
    if (prompted || seen.has(configId) || !Object.hasOwn(wanted, configId) || wanted[configId] !== value ||
        (selection ? selection.session !== sessionId || !selection.acked : configId !== 'model')) {
      return block('模型、档位或参数所属线程不匹配');
    }
    seen.add(configId);
    confirmed = false;
    selection = {id, session:sessionId, model, option:configId, acked:false};
  } else if (method === "session/set_model") {
    // 驱动在参数化 ID 被拒后可能尝试白名单原值（高档），不能让该回退到达 CLI。
    if (selection || ![model, "grok-4.7-low"].includes(params.modelId)) {
      return block(params.modelId === "grok-4.7[context=256k,reasoning_effort=high,fast=true]"
        ? "驱动回退到 Grok 4.7 high/fast" : "非指定低档或重复切换模型");
    }
    selection = { id, session: params.sessionId, model: params.modelId };
  } else if (method === "session/prompt") {
    if (!confirmed || prompted || selection.session !== params.sessionId) {
      return block("未确认本会话低档或重复推理");
    }
    // 仅比较受控断流前后的合成标记指纹。不能只凭模型回答推断 Hub 确实补入了原始输入。
    const before = "../cut-once", after = "../cut-seen";
    if (existsSync(before) || existsSync(after)) {
      const text = params.prompt.map(block => block.text ?? "").join("");
      const labels = text.match(/M[0-9a-f]{10}/g) ?? [];
      if (labels.length !== 1) return block("断流请求缺少唯一合成标记");
      const digest = createHash("sha256").update(labels[0]).digest("hex");
      if (existsSync(before)) appendFileSync(before, digest);
      else if (readFileSync(after, "utf8") !== digest) return block("续聊未补入本会话的原标记");
    }
    prompted = true;
    record(`prompt ${selection.model}`);
  } else if (method && !["initialize", "session/new", "session/load", "session/cancel"].includes(method)) {
    return block("意外 ACP 方法");
  }
  cli.stdin.write(`${line}\n`);
});

createInterface({ input: cli.stdout }).on("line", (line) => {
  if (cut) return;
  const frame = JSON.parse(line);
  // 已收到真实模型输出，故意让本次测试的 ACP 管道在结束帧前断开。不操作系统网络。
  if (prompted && frame.method === "session/update" && frame.params.sessionId === selection.session &&
      frame.params.update?.sessionUpdate === "agent_message_chunk" && existsSync("../cut-once")) {
    cut = true;
    renameSync("../cut-once", "../cut-seen");
    cli.kill("SIGKILL");
    return;
  }
  if (selection && !frame.method && frame.id === selection.id) {
    if (frame.error || !frame.result) return block(`CLI 拒绝模型或参数，错误码 ${frame.error?.code}`);
    if (selection.option) {
      const settings = frame.result.configOptions;
      const matches = (key) => settings?.find(c => c.id === key)?.currentValue === wanted[key];
      if (!matches(selection.option) || !matches('model')) return block('CLI 配置回执与请求不一致');
      selection.acked = true;
      confirmed = Object.keys(wanted).every(matches);
    } else confirmed = true;
  }
  // Auto 在驱动内部自动审批，必须在转交 Hub 之前与 Ask 一样核验原始请求。
  if (frame.method === "session/request_permission") {
    const { sessionId, toolCall: tool, options } = frame.params;
    if (!prompted || !command || permission || sessionId !== selection.session ||
        !options?.some((o) => o.kind === "allow_once") || tool?.kind !== "execute" || ![command, `\`${command}\``].includes(tool.title) ||
        (tool.rawInput != null && tool.rawInput.command !== command)) {
      return block("非指定探针的审批");
    }
    permission = true;
  }
  process.stdout.write(`${line}\n`);
});
