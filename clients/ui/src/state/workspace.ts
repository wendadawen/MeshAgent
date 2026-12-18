// 工作区辅助套件（文件树、Git 视图、进程树观测、宿主机 Chrome 实况与服务日志）的状态操作层。

import type {
  BgTaskInfo,
  CdpTargetInfo,
  Command,
  FileContent,
  FileEntry,
  FileSearchMatch,
  GitBranchDiff,
  GitBranchInfo,
  GitCommitDetail,
  GitCommitInfo,
  GitStatusFile,
  Reply,
  SessionProcessEntry,
  WebBrowserInfo,
  WebCdpInputEvent,
  WebCdpNavAction,
  WorktreeInfo,
} from "../protocol";
import type { WebControlHolder } from "../protocol/generated/WebControlHolder";
import type { WebControlState } from "../protocol/generated/WebControlState";
import { invoke } from "./connection";
import { expectReply } from "./rpc";
export { onWorkspaceEvent } from "./workspaceEvents";

export interface GitGraphResult {
  branch: string | null;
  dirty_files: GitStatusFile[];
  dirty_dirs?: string[];
  repo_root?: string | null;
  branches: GitBranchInfo[];
  commits: GitCommitInfo[];
}

async function call<T extends Reply["type"]>(
  command: Command,
  expected: T,
): Promise<Extract<Reply, { type: T }>> {
  return expectReply(await invoke(command), expected);
}

async function callOk(command: Command): Promise<void> {
  await call(command, "ok");
}

export async function listWorkspaceFiles(
  sessionId: string,
  path: string | null = null,
): Promise<{ path: string; entries: FileEntry[] }> {
  const reply = await call(
    { type: "workspace_list_files", session_id: sessionId, path },
    "workspace_files",
  );
  return { path: path ?? "", entries: reply.entries };
}

export async function readWorkspaceFile(sessionId: string, path: string): Promise<FileContent> {
  const { type: _, ...file } = await call(
    { type: "workspace_read_file", session_id: sessionId, path },
    "workspace_file",
  );
  return file;
}

export async function searchWorkspaceFiles(
  sessionId: string,
  query: string,
): Promise<FileSearchMatch[]> {
  return (
    await call({ type: "workspace_search_files", session_id: sessionId, query }, "workspace_search")
  ).matches;
}

export async function loadGitGraph(
  sessionId: string,
  limit = 80,
  branch: string | null = null,
  search: string | null = null,
): Promise<GitGraphResult> {
  const reply = await call(
    { type: "workspace_git_graph", session_id: sessionId, limit, branch, search },
    "workspace_git_graph",
  );
  return {
    branch: reply.current_branch,
    dirty_files: reply.dirty_files ?? [],
    dirty_dirs: reply.dirty_dirs ?? [],
    repo_root: reply.repo_root ?? null,
    branches: reply.branches,
    commits: reply.commits,
  };
}

export async function loadGitDiff(
  sessionId: string,
  path: string | null,
  staged: boolean,
  ignoreWhitespace = false,
): Promise<{ diff: string; truncated: boolean }> {
  const { diff, truncated } = await call(
    {
      type: "workspace_git_diff",
      session_id: sessionId,
      path,
      staged,
      ...(ignoreWhitespace ? { ignore_whitespace: true } : {}),
    },
    "workspace_git_diff",
  );
  return { diff, truncated };
}

export async function loadGitCommit(
  sessionId: string,
  sha: string,
  path?: string,
  ignoreWhitespace = false,
): Promise<GitCommitDetail> {
  const { type: _, ...detail } = await call(
    {
      type: "workspace_git_commit",
      session_id: sessionId,
      sha,
      ...(path ? { path } : {}),
      ...(ignoreWhitespace ? { ignore_whitespace: true } : {}),
    },
    "workspace_git_commit",
  );
  return detail;
}

export async function loadGitBranchDiff(
  sessionId: string,
  baseRef: string | null = null,
  path?: string,
  ignoreWhitespace = false,
): Promise<GitBranchDiff> {
  const { type: _, ...detail } = await call(
    {
      type: "workspace_git_branch_diff",
      session_id: sessionId,
      base_ref: baseRef,
      ...(path ? { path } : {}),
      ...(ignoreWhitespace ? { ignore_whitespace: true } : {}),
    },
    "workspace_git_branch_diff",
  );
  return detail;
}

export async function listWorktrees(sessionId: string): Promise<WorktreeInfo[]> {
  return (
    await call({ type: "workspace_worktree_list", session_id: sessionId }, "workspace_worktrees")
  ).worktrees;
}

export async function createWorktree(
  sessionId: string,
  branchName: string | null = null,
  baseRef: string | null = null,
  bindSession = false,
): Promise<WorktreeInfo> {
  const { type: _, ...info } = await call(
    {
      type: "workspace_worktree_create",
      session_id: sessionId,
      branch_name: branchName,
      base_ref: baseRef,
      ...(bindSession ? { bind_session: true } : {}),
    },
    "workspace_worktree_created",
  );
  return info;
}

export async function removeWorktree(
  sessionId: string,
  path: string,
): Promise<{ removed: boolean; reason?: string }> {
  const { removed, reason } = await call(
    { type: "workspace_worktree_remove", session_id: sessionId, path },
    "workspace_worktree_removed",
  );
  return { removed, reason };
}

export async function pruneWorktrees(
  sessionId: string,
): Promise<{ removed: string[]; skipped: string[] }> {
  const { removed, skipped } = await call(
    { type: "workspace_worktree_prune", session_id: sessionId },
    "workspace_worktree_pruned",
  );
  return { removed, skipped };
}

export async function listSessionProcessTree(sessionId: string): Promise<SessionProcessEntry[]> {
  return (
    await call({ type: "session_process_tree", session_id: sessionId }, "session_process_tree")
  ).processes;
}

export const killSessionProcess = (sessionId: string, pid: number) =>
  callOk({ type: "kill_session_process", session_id: sessionId, pid });

export async function listBgTasks(sessionId: string): Promise<BgTaskInfo[]> {
  return (await call({ type: "bg_task_list", session_id: sessionId }, "bg_tasks")).tasks;
}

export async function readBgTaskLog(
  sessionId: string,
  taskId: string,
): Promise<{ task_id: string; log: string; truncated: boolean }> {
  const { task_id, log, truncated } = await call(
    { type: "bg_task_log", session_id: sessionId, task_id: taskId },
    "bg_task_log",
  );
  return { task_id, log, truncated };
}

export const stopBgTask = (sessionId: string, taskId: string) =>
  callOk({ type: "bg_task_stop", session_id: sessionId, task_id: taskId });

export async function getWebBrowserStatus(): Promise<WebBrowserInfo> {
  const { type: _, ...info } = await call({ type: "web_browser_status" }, "web_browser");
  return info;
}

export const closeWebBrowser = () => callOk({ type: "web_browser_close" });

export async function ensureWebBrowser(sessionId: string): Promise<WebBrowserInfo> {
  const { type: _, ...info } = await call(
    { type: "web_browser_ensure", session_id: sessionId },
    "web_browser",
  );
  return info;
}

export async function listCdpTargets(port: number, sessionId: string): Promise<CdpTargetInfo[]> {
  return (await call({ type: "web_cdp_targets", port, session_id: sessionId }, "web_cdp_targets"))
    .targets;
}

export async function createWebTab(
  port: number,
  sessionId: string,
  url: string | null = null,
): Promise<CdpTargetInfo> {
  const { type: _, ...target } = await call(
    { type: "web_cdp_new_tab", port, url, session_id: sessionId },
    "web_cdp_target",
  );
  return target;
}

export const closeCdpTab = (port: number, targetId: string) =>
  callOk({ type: "web_cdp_close_tab", port, target_id: targetId });

export const focusBrowserTab = (
  port: number,
  targetId: string,
  sessionId: string,
  action?: WebCdpNavAction,
) =>
  callOk({
    type: "web_browser_focus",
    port,
    target_id: targetId,
    session_id: sessionId,
    ...(action ? { action } : {}),
  });

export const attachCdp = (
  sessionId: string,
  tabId: string,
  wsUrl: string,
  maxWidth = 1280,
  maxHeight = 800,
  deviceScaleFactor = 2,
  mobile?: boolean,
) =>
  callOk({
    type: "web_cdp_attach",
    session_id: sessionId,
    tab_id: tabId,
    ws_url: wsUrl,
    max_width: maxWidth,
    max_height: maxHeight,
    device_scale_factor: deviceScaleFactor,
    ...(mobile !== undefined ? { mobile } : {}),
  });

export const resizeCdp = (
  tabId: string,
  width: number,
  height: number,
  deviceScaleFactor = 2,
  mobile?: boolean,
) =>
  callOk({
    type: "web_cdp_resize",
    tab_id: tabId,
    width,
    height,
    device_scale_factor: deviceScaleFactor,
    ...(mobile !== undefined ? { mobile } : {}),
  });

export const detachCdp = (tabId: string) => callOk({ type: "web_cdp_detach", tab_id: tabId });

export const sendCdpInput = (tabId: string, input: WebCdpInputEvent) =>
  callOk({ type: "web_cdp_input", tab_id: tabId, input });

export const navigateCdp = (tabId: string, action: WebCdpNavAction) =>
  callOk({ type: "web_cdp_navigate", tab_id: tabId, action });

export async function extractCdpSelection(tabId: string): Promise<string> {
  return (await call({ type: "web_cdp_extract_selection", tab_id: tabId }, "web_cdp_text")).text;
}

export async function getWebControl(sessionId: string): Promise<WebControlState> {
  const { type: _, ...state } = await call(
    { type: "web_control_get", session_id: sessionId },
    "web_control",
  );
  return state;
}

export async function setWebControl(
  sessionId: string,
  holder: WebControlHolder,
): Promise<WebControlState> {
  const { type: _, ...state } = await call(
    { type: "web_control_set", session_id: sessionId, holder },
    "web_control",
  );
  return state;
}

export const ackCdpFrame = (tabId: string, frameId: number) =>
  callOk({ type: "web_cdp_frame_ack", tab_id: tabId, frame_id: frameId });

export const handleCdpDialog = (tabId: string, accept: boolean, promptText?: string) =>
  callOk({
    type: "web_cdp_handle_dialog",
    tab_id: tabId,
    accept,
    ...(promptText !== undefined ? { prompt_text: promptText } : {}),
  });

export const selectCdpOption = (tabId: string, selectorId: string, indices: number[]) =>
  callOk({ type: "web_cdp_select_option", tab_id: tabId, selector_id: selectorId, indices });

export const setCdpFileInput = (
  tabId: string,
  sessionId: string,
  backendNodeId: number,
  paths: string[],
) =>
  callOk({
    type: "web_cdp_set_file_input",
    tab_id: tabId,
    session_id: sessionId,
    backend_node_id: backendNodeId,
    paths,
  });

export async function readServerLog(
  tailLines = 400,
): Promise<{ path: string; content: string; truncated: boolean; size_bytes: number }> {
  const { path, content, truncated, size_bytes } = await call(
    { type: "read_server_log", tail_lines: tailLines },
    "server_log",
  );
  return { path, content, truncated, size_bytes };
}
