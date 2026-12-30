// 工作区辅助套件（文件树、Git 视图、进程树观测与服务日志）的状态操作层。

import type {
  BgTaskInfo,
  Command,
  FileContent,
  FileEntry,
  FileSearchMatch,
  GitBranchDiff,
  GitBranchInfo,
  GitCommitDetail,
  GitCommitInfo,
  GitDiffCommitRef,
  GitDiffScope,
  GitDiffSource,
  GitStatusFile,
  Reply,
  SessionProcessEntry,
} from "../protocol";
import { invoke } from "./connection";
import { expectReply } from "./rpc";

export interface GitGraphResult {
  branch: string | null;
  repo_prefix?: string;
  dirty_files: GitStatusFile[];
  dirty_dirs?: string[];
  branches: GitBranchInfo[];
  commits: GitCommitInfo[];
}

interface GitDiffResult {
  diff: string;
  truncated: boolean;
  source: GitDiffSource;
  has_unstaged: boolean;
  has_staged: boolean;
  commit?: GitDiffCommitRef;
}

interface GitDiffQueryOptions {
  scope?: GitDiffScope;
  pathInRepo?: boolean;
  baseSha?: string;
  headSha?: string;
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
    repo_prefix: reply.repo_prefix,
    dirty_files: reply.dirty_files ?? [],
    dirty_dirs: reply.dirty_dirs ?? [],
    branches: reply.branches,
    commits: reply.commits,
  };
}

export async function loadGitDiff(
  sessionId: string,
  path: string | null,
  opts: GitDiffQueryOptions = {},
): Promise<GitDiffResult> {
  const reply = await call(
    {
      type: "workspace_git_diff",
      session_id: sessionId,
      path,
      scope: opts.scope ?? "unstaged",
      ...(opts.pathInRepo ? { path_in_repo: true } : {}),
      ...(opts.baseSha ? { base_sha: opts.baseSha } : {}),
      ...(opts.headSha ? { head_sha: opts.headSha } : {}),
    },
    "workspace_git_diff",
  );
  return {
    diff: reply.diff,
    truncated: reply.truncated,
    source: reply.source,
    has_unstaged: Boolean(reply.has_unstaged),
    has_staged: Boolean(reply.has_staged),
    commit: reply.commit,
  };
}

export async function loadGitCommit(
  sessionId: string,
  sha: string,
  path?: string,
): Promise<GitCommitDetail> {
  const { type: _, ...detail } = await call(
    {
      type: "workspace_git_commit",
      session_id: sessionId,
      sha,
      ...(path ? { path } : {}),
    },
    "workspace_git_commit",
  );
  return detail;
}

export async function loadGitBranchDiff(
  sessionId: string,
  opts: { baseRef?: string | null; path?: string; includeDiff?: boolean } = {},
): Promise<GitBranchDiff> {
  const { type: _, ...detail } = await call(
    {
      type: "workspace_git_branch_diff",
      session_id: sessionId,
      base_ref: opts.baseRef ?? null,
      ...(opts.path ? { path: opts.path } : {}),
      ...(opts.includeDiff ? { include_diff: true } : {}),
    },
    "workspace_git_branch_diff",
  );
  return detail;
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

export async function readServerLog(
  tailLines = 400,
): Promise<{ path: string; content: string; truncated: boolean; size_bytes: number }> {
  const { path, content, truncated, size_bytes } = await call(
    { type: "read_server_log", tail_lines: tailLines },
    "server_log",
  );
  return { path, content, truncated, size_bytes };
}
