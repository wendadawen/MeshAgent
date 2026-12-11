// 工作区辅助套件（文件树、Git 视图、远端终端 PTY、进程树观测、宿主机 Chrome 实况与服务日志）的状态操作层。

import type {
  BgTaskInfo,
  CdpTargetInfo,
  FileContent,
  FileEntry,
  FileSearchMatch,
  GitBranchInfo,
  GitCommitDetail,
  GitCommitInfo,
  GitStatusFile,
  SessionProcessEntry,
  TerminalInfo,
  WebBrowserInfo,
  WebCdpInputEvent,
  WebCdpNavAction,
  WebDownloadInfo,
} from "../protocol";
import { invoke } from "./connection";
import { unexpected } from "./errors";
export { onWorkspaceEvent } from "./workspaceEvents";

export interface GitGraphResult {
  branch: string | null;
  dirty_count: number;
  dirty_files: GitStatusFile[];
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

export async function setWorkspaceFileShared(sessionId: string, path: string, shared: boolean) {
  const reply = await invoke({
    type: "workspace_set_file_shared",
    session_id: sessionId,
    path,
    shared,
  });
  if (reply.type !== "ok") throw unexpected(reply);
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

export async function loadGitGraph(
  sessionId: string,
  limit = 80,
  branch: string | null = null,
  search: string | null = null,
): Promise<GitGraphResult> {
  const reply = await invoke({
    type: "workspace_git_graph",
    session_id: sessionId,
    limit,
    branch,
    search,
  });
  if (reply.type !== "workspace_git_graph") throw unexpected(reply);
  return {
    branch: reply.current_branch,
    dirty_count: reply.dirty_count,
    dirty_files: reply.dirty_files ?? [],
    branches: reply.branches,
    commits: reply.commits,
  };
}

export async function loadGitDiff(
  sessionId: string,
  path: string | null,
  staged: boolean,
): Promise<{ diff: string; truncated: boolean }> {
  const reply = await invoke({
    type: "workspace_git_diff",
    session_id: sessionId,
    path,
    staged,
  });
  if (reply.type !== "workspace_git_diff") throw unexpected(reply);
  return { diff: reply.diff, truncated: reply.truncated };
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

export async function listSessionProcessTree(sessionId: string): Promise<SessionProcessEntry[]> {
  const reply = await invoke({ type: "session_process_tree", session_id: sessionId });
  if (reply.type !== "session_process_tree") throw unexpected(reply);
  return reply.processes;
}

export async function killSessionProcess(sessionId: string, pid: number): Promise<void> {
  const reply = await invoke({ type: "kill_session_process", session_id: sessionId, pid });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function listBgTasks(sessionId: string): Promise<BgTaskInfo[]> {
  const reply = await invoke({ type: "bg_task_list", session_id: sessionId });
  if (reply.type !== "bg_tasks") throw unexpected(reply);
  return reply.tasks;
}

export async function readBgTaskLog(
  sessionId: string,
  taskId: string,
): Promise<{ task_id: string; log: string; truncated: boolean }> {
  const reply = await invoke({
    type: "bg_task_log",
    session_id: sessionId,
    task_id: taskId,
  });
  if (reply.type !== "bg_task_log") throw unexpected(reply);
  return { task_id: reply.task_id, log: reply.log, truncated: reply.truncated };
}

export async function stopBgTask(sessionId: string, taskId: string): Promise<void> {
  const reply = await invoke({ type: "bg_task_stop", session_id: sessionId, task_id: taskId });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function ensureWebBrowser(sessionId: string): Promise<WebBrowserInfo> {
  const reply = await invoke({ type: "web_browser_ensure", session_id: sessionId });
  if (reply.type !== "web_browser") throw unexpected(reply);
  const { type: _, ...info } = reply;
  return info;
}

export async function listCdpTargets(port: number, sessionId: string): Promise<CdpTargetInfo[]> {
  const reply = await invoke({ type: "web_cdp_targets", port, session_id: sessionId });
  if (reply.type !== "web_cdp_targets") throw unexpected(reply);
  return reply.targets;
}

export async function createCdpTab(
  port: number,
  url: string | null = null,
  sessionId: string | null = null,
): Promise<CdpTargetInfo> {
  const reply = await invoke({ type: "web_cdp_new_tab", port, url, session_id: sessionId });
  if (reply.type !== "web_cdp_target") throw unexpected(reply);
  const { type: _, ...target } = reply;
  return target;
}

export async function closeCdpTab(port: number, targetId: string): Promise<void> {
  const reply = await invoke({ type: "web_cdp_close_tab", port, target_id: targetId });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function attachCdp(
  sessionId: string,
  tabId: string,
  wsUrl: string,
  maxWidth = 1280,
  maxHeight = 800,
  deviceScaleFactor = 2,
  mobile?: boolean,
): Promise<void> {
  const reply = await invoke({
    type: "web_cdp_attach",
    session_id: sessionId,
    tab_id: tabId,
    ws_url: wsUrl,
    max_width: maxWidth,
    max_height: maxHeight,
    device_scale_factor: deviceScaleFactor,
    ...(mobile !== undefined ? { mobile } : {}),
  });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function resizeCdp(
  tabId: string,
  width: number,
  height: number,
  deviceScaleFactor = 2,
  mobile?: boolean,
): Promise<void> {
  const reply = await invoke({
    type: "web_cdp_resize",
    tab_id: tabId,
    width,
    height,
    device_scale_factor: deviceScaleFactor,
    ...(mobile !== undefined ? { mobile } : {}),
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

export async function extractCdpText(tabId: string, selectionOnly: boolean): Promise<string> {
  const reply = await invoke({
    type: "web_cdp_extract_text",
    tab_id: tabId,
    selection_only: selectionOnly,
  });
  if (reply.type !== "web_cdp_text") throw unexpected(reply);
  return reply.text;
}

export async function listWebDownloads(sessionId: string): Promise<WebDownloadInfo[]> {
  const reply = await invoke({ type: "web_download_list", session_id: sessionId });
  if (reply.type !== "web_downloads") throw unexpected(reply);
  return reply.downloads;
}

export async function removeWebDownload(sessionId: string, downloadId: string) {
  const reply = await invoke({
    type: "web_download_remove",
    session_id: sessionId,
    download_id: downloadId,
  });
  if (reply.type !== "ok") throw unexpected(reply);
}

export async function readServerLog(
  tailLines = 400,
): Promise<{ path: string; content: string; truncated: boolean; size_bytes: number }> {
  const reply = await invoke({ type: "read_server_log", tail_lines: tailLines });
  if (reply.type !== "server_log") throw unexpected(reply);
  return {
    path: reply.path,
    content: reply.content,
    truncated: reply.truncated,
    size_bytes: reply.size_bytes,
  };
}
