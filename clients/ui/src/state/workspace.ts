// 第 5 期工作区辅助套件（文件树、Git 变更图、远端终端 PTY、后台任务、本机网页代理与 CDP 实况）的统一状态操作层。

import type {
  BgTaskInfo,
  CdpTargetInfo,
  FileContent,
  FileEntry,
  FileSearchMatch,
  GitBranchInfo,
  GitCommitDetail,
  GitCommitInfo,
  TerminalInfo,
  WebCdpInputEvent,
  WebCdpNavAction,
  WebProxyResponse,
} from "../protocol";
import { invoke } from "./connection";
import { unexpected } from "./errors";
export { onWorkspaceEvent } from "./workspaceEvents";

export interface GitGraphResult {
  branch: string | null;
  dirty_count: number;
  branches: GitBranchInfo[];
  commits: GitCommitInfo[];
}

export async function listWorkspaceFiles(
  sessionId: string,
  path: string | null = null,
): Promise<{ path: string; entries: FileEntry[] }> {
  const reply = await invoke({ type: "workspace_list_files", session_id: sessionId, path });
  if (reply.type !== "workspace_files") throw unexpected(reply);
  return { path: path ?? "", entries: reply.entries };
}

export async function readWorkspaceFile(sessionId: string, path: string): Promise<FileContent> {
  const reply = await invoke({ type: "workspace_read_file", session_id: sessionId, path });
  if (reply.type !== "workspace_file") throw unexpected(reply);
  const { type: _, ...file } = reply;
  return file;
}

export async function searchWorkspaceFiles(
  sessionId: string,
  query: string,
  content: boolean,
): Promise<FileSearchMatch[]> {
  const reply = await invoke({
    type: "workspace_search_files",
    session_id: sessionId,
    query,
    search_content: content,
  });
  if (reply.type !== "workspace_search") throw unexpected(reply);
  return reply.matches;
}

export async function loadGitGraph(sessionId: string, limit = 80): Promise<GitGraphResult> {
  const reply = await invoke({ type: "workspace_git_graph", session_id: sessionId, limit });
  if (reply.type !== "workspace_git_graph") throw unexpected(reply);
  return {
    branch: reply.current_branch,
    dirty_count: reply.dirty_count,
    branches: reply.branches,
    commits: reply.commits,
  };
}

export async function loadGitCommit(sessionId: string, sha: string): Promise<GitCommitDetail> {
  const reply = await invoke({ type: "workspace_git_commit", session_id: sessionId, sha });
  if (reply.type !== "workspace_git_commit") throw unexpected(reply);
  const { type: _, ...detail } = reply;
  return detail;
}

export async function listTerminals(sessionId: string): Promise<TerminalInfo[]> {
  const reply = await invoke({ type: "terminal_list", session_id: sessionId });
  if (reply.type !== "terminals") throw unexpected(reply);
  return reply.terminals;
}

export async function createTerminal(
  sessionId: string,
  cols: number,
  rows: number,
): Promise<TerminalInfo> {
  const reply = await invoke({ type: "terminal_create", session_id: sessionId, cols, rows });
  if (reply.type !== "terminal") throw unexpected(reply);
  const { type: _, ...terminal } = reply;
  return terminal;
}

export async function writeTerminal(terminalId: string, dataBase64: string): Promise<void> {
  const reply = await invoke({
    type: "terminal_write",
    terminal_id: terminalId,
    data_base64: dataBase64,
  });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function resizeTerminal(
  terminalId: string,
  cols: number,
  rows: number,
): Promise<void> {
  const reply = await invoke({ type: "terminal_resize", terminal_id: terminalId, cols, rows });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function closeTerminal(terminalId: string): Promise<void> {
  const reply = await invoke({ type: "terminal_close", terminal_id: terminalId });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function snapshotTerminal(
  terminalId: string,
): Promise<{ data_base64: string; exited: boolean; exit_code: number | null }> {
  const reply = await invoke({ type: "terminal_snapshot", terminal_id: terminalId });
  if (reply.type !== "terminal_snapshot") throw unexpected(reply);
  return { data_base64: reply.data_base64, exited: reply.exited, exit_code: reply.exit_code };
}

export async function listBgTasks(sessionId: string): Promise<BgTaskInfo[]> {
  const reply = await invoke({ type: "bg_task_list", session_id: sessionId });
  if (reply.type !== "bg_tasks") throw unexpected(reply);
  return reply.tasks;
}

export async function startBgTask(sessionId: string, command: string): Promise<BgTaskInfo> {
  const reply = await invoke({ type: "bg_task_start", session_id: sessionId, command });
  if (reply.type !== "bg_task") throw unexpected(reply);
  const { type: _, ...task } = reply;
  return task;
}

export async function stopBgTask(taskId: string): Promise<BgTaskInfo> {
  const reply = await invoke({ type: "bg_task_stop", task_id: taskId });
  if (reply.type !== "bg_task") throw unexpected(reply);
  const { type: _, ...task } = reply;
  return task;
}

export async function readBgTaskLog(
  taskId: string,
): Promise<{ output: string; truncated: boolean }> {
  const reply = await invoke({ type: "bg_task_log", task_id: taskId });
  if (reply.type !== "bg_task_log") throw unexpected(reply);
  return { output: reply.output, truncated: reply.truncated };
}

export async function fetchWebProxy(url: string): Promise<WebProxyResponse> {
  const reply = await invoke({ type: "web_proxy_fetch", url });
  if (reply.type !== "web_proxy") throw unexpected(reply);
  const { type: _, ...resp } = reply;
  return resp;
}

export async function listCdpTargets(port = 9222): Promise<CdpTargetInfo[]> {
  const reply = await invoke({ type: "web_cdp_targets", port });
  if (reply.type !== "web_cdp_targets") throw unexpected(reply);
  return reply.targets;
}

export async function attachCdp(
  sessionId: string,
  tabId: string,
  wsUrl: string,
  maxWidth = 1024,
  maxHeight = 640,
): Promise<void> {
  const reply = await invoke({
    type: "web_cdp_attach",
    session_id: sessionId,
    tab_id: tabId,
    ws_url: wsUrl,
    max_width: maxWidth,
    max_height: maxHeight,
  });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function detachCdp(tabId: string): Promise<void> {
  const reply = await invoke({ type: "web_cdp_detach", tab_id: tabId });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function sendCdpInput(tabId: string, input: WebCdpInputEvent): Promise<void> {
  const reply = await invoke({ type: "web_cdp_input", tab_id: tabId, input });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function navigateCdp(tabId: string, action: WebCdpNavAction): Promise<void> {
  const reply = await invoke({ type: "web_cdp_navigate", tab_id: tabId, action });
  if (reply.type !== "ok") throw unexpected(reply);
}
