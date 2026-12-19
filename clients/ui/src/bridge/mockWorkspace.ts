// 浏览器模拟桥的工作区与日志处理器（文件树、Git、进程树、宿主机浏览器实况）。

import type {
  CdpTargetInfo,
  Command,
  Event,
  FileEntry,
  FileSearchMatch,
  GitCommitInfo,
  Reply,
  Session,
  SessionProcessEntry,
} from "../protocol";
import { MOCK_LOG_PATH } from "./mockData";
import { mockError } from "./mockHub";

interface MockWorkspaceDeps {
  find: (id: string) => Session | undefined;
  pushEphemeral: (sid: string | null, event: Event) => void;
}

const SAMPLE_FILES: Record<string, string> = {
  "README.md": "# MeshAgent\n\n多端同步的 AI Agent 协作桌面与移动工作台。\n",
  "Cargo.toml": '[workspace]\nmembers = ["crates/protocol", "crates/server"]\n',
  "crates/server/src/lib.rs":
    '//! Hub 核心服务端入口。\n\npub async fn start_server() {\n    println!("MeshAgent Hub ready");\n}\n',
  "clients/ui/src/App.tsx":
    'export function App() {\n  return <main className="app">MeshAgent</main>;\n}\n',
};

const SAMPLE_COMMITS: GitCommitInfo[] = [
  {
    sha: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
    short_sha: "a1b2c3d",
    parents: ["99887766554433221100ffeeddccbbaa99887766"],
    author: "MeshAgent Dev",
    timestamp: Date.now() - 1_800_000,
    message: "feat: 工作区与多端协同增强",
    refs: ["HEAD -> main"],
  },
  {
    sha: "99887766554433221100ffeeddccbbaa99887766",
    short_sha: "9988776",
    parents: [],
    author: "MeshAgent Dev",
    timestamp: Date.now() - 86_400_000,
    message: "chore: 初始化核心工作区",
    refs: ["tag: v0.5.1"],
  },
];

const CLI_CMD: Record<string, string> = {
  codex: "codex app-server",
  agy: "agy acp",
};

const mkTab = (id: string, title: string, url: string, port = 9222): CdpTargetInfo => ({
  id,
  title,
  url,
  ws_url: `ws://127.0.0.1:${port}/devtools/page/${id}`,
});

function encodeUtf8Base64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

export function createMockWorkspaceHandler(deps: MockWorkspaceDeps) {
  const procKilled = new Set<number>();
  const bgStopped = new Set<string>();
  let tabSeq = 1;
  const mockTabs = new Map<string, CdpTargetInfo[]>();
  const mockControl = new Map<string, "ai" | "human">();

  function requireOwner(sessionId: string): string {
    const s = deps.find(sessionId);
    if (!s) throw mockError("not_found");
    if (s.archived) throw mockError("session_archived");
    return s.parent_id ?? s.id;
  }

  function ownerTabs(owner: string): CdpTargetInfo[] {
    return mockTabs.get(owner) ?? [];
  }

  function listDir(rel: string): FileEntry[] {
    const prefix = rel ? `${rel}/` : "";
    const dirs = new Set<string>();
    const files: FileEntry[] = [];
    const dirtyPath = "crates/server/src/lib.rs";
    for (const [path, content] of Object.entries(SAMPLE_FILES)) {
      if (!path.startsWith(prefix)) continue;
      const rest = path.slice(prefix.length);
      const slash = rest.indexOf("/");
      if (slash >= 0) dirs.add(rest.slice(0, slash));
      else {
        files.push({
          name: rest,
          path,
          is_dir: false,
          size: new TextEncoder().encode(content).length,
          ...(path === dirtyPath ? { git_status: "M" } : {}),
        });
      }
    }
    return [
      ...[...dirs].sort().map((name) => {
        const dirPath = `${prefix}${name}`;
        const hasDirty = dirtyPath.startsWith(`${dirPath}/`);
        return {
          name,
          path: dirPath,
          is_dir: true,
          size: 0,
          ...(hasDirty ? { git_status: "M" } : {}),
        };
      }),
      ...files.sort((a, b) => a.name.localeCompare(b.name)),
    ];
  }

  return function handle(command: Command): Reply | null {
    switch (command.type) {
      case "workspace_list_files":
        return {
          type: "workspace_files",
          entries: listDir((command.path ?? "").replace(/^\/+|\/+$/g, "")),
        };
      case "workspace_read_file": {
        const content = SAMPLE_FILES[command.path];
        if (content === undefined) throw mockError("not_found", command.path);
        return {
          type: "workspace_file",
          path: command.path,
          content,
          size: new TextEncoder().encode(content).length,
          truncated: false,
          binary: false,
          mime_type: null,
          data_base64: null,
        };
      }
      case "workspace_read_file_chunk": {
        const content = SAMPLE_FILES[command.path];
        if (content === undefined) throw mockError("not_found", command.path);
        const size = new TextEncoder().encode(content).length;
        if (command.offset !== 0 && command.offset !== size) throw mockError("invalid_input");
        return {
          type: "file_chunk",
          file_name: command.path.split("/").pop() ?? "download",
          mime_type: "text/plain",
          revision: "sample",
          offset: command.offset,
          size,
          data_base64: command.offset === 0 ? encodeUtf8Base64(content) : "",
        };
      }
      case "workspace_search_files": {
        const q = command.query.trim().toLowerCase();
        const names: FileSearchMatch[] = [];
        const lines: FileSearchMatch[] = [];
        for (const [path, content] of Object.entries(SAMPLE_FILES)) {
          if (path.toLowerCase().includes(q)) names.push({ path, line: null, preview: null });
          content.split("\n").forEach((line, i) => {
            if (line.toLowerCase().includes(q)) lines.push({ path, line: i + 1, preview: line });
          });
        }
        return { type: "workspace_search", matches: [...names, ...lines] };
      }
      case "workspace_git_graph": {
        const q = (command.search ?? "").trim().toLowerCase();
        const commits = q
          ? SAMPLE_COMMITS.filter((c) =>
              `${c.message} ${c.short_sha} ${c.author}`.toLowerCase().includes(q),
            )
          : SAMPLE_COMMITS;
        return {
          type: "workspace_git_graph",
          current_branch: "main",
          dirty_files: [{ path: "crates/server/src/lib.rs", status: "M", staged: false }],
          dirty_dirs: ["crates", "crates/server", "crates/server/src"],
          repo_root: "/workspace/meshagent",
          branches: [
            { name: "main", current: true, remote: false, ahead: 1, behind: 0 },
            { name: "origin/main", current: false, remote: true, ahead: 0, behind: 0 },
          ],
          commits,
        };
      }
      case "workspace_git_branch_diff": {
        return {
          type: "workspace_git_branch_diff",
          current_branch: "feat/demo",
          base_ref: command.base_ref ?? "main",
          files: [{ status: "M", path: "crates/server/src/lib.rs", additions: 2, deletions: 1 }],
          diff: `diff --git a/crates/server/src/lib.rs b/crates/server/src/lib.rs\n--- a/crates/server/src/lib.rs\n+++ b/crates/server/src/lib.rs\n@@ -1,3 +1,4 @@\n //! Hub 核心服务端入口。\n-println!("old");\n+println!("new");\n+println!("branch");\n`,
          truncated: false,
        };
      }
      case "workspace_worktree_list":
        return {
          type: "workspace_worktrees",
          worktrees: [
            {
              path: "/workspace/meshagent",
              branch: "main",
              head_sha: "a1b2c3d4e5f6",
              is_main: true,
              is_managed: false,
              dirty: true,
              active_sessions: 1,
            },
          ],
        };
      case "workspace_worktree_create":
        return {
          type: "workspace_worktree_created",
          path: `/workspace/meshagent/.meshagent-worktrees/${(command.branch_name ?? "wt-demo").replaceAll("/", "-")}`,
          branch: command.branch_name ?? "wt-demo",
          head_sha: "a1b2c3d4e5f6",
          is_main: false,
          is_managed: true,
          dirty: false,
          active_sessions: command.bind_session ? 1 : 0,
        };
      case "workspace_worktree_remove":
        return { type: "workspace_worktree_removed", removed: true };
      case "workspace_worktree_prune":
        return { type: "workspace_worktree_pruned", removed: [], skipped: [] };
      case "workspace_git_diff": {
        const file = command.path ?? "crates/server/src/lib.rs";
        return {
          type: "workspace_git_diff",
          diff: `--- a/${file}\n+++ b/${file}\n@@ -1,2 +1,3 @@\n //! Hub 核心服务端入口。\n+println!("updated");\n`,
          truncated: false,
        };
      }
      case "workspace_git_commit": {
        const commit = SAMPLE_COMMITS.find((c) => c.sha === command.sha) ?? SAMPLE_COMMITS[0]!;
        const target = command.path ?? "crates/server/src/lib.rs";
        return {
          type: "workspace_git_commit",
          sha: commit.sha,
          author: commit.author,
          timestamp: commit.timestamp,
          message: commit.message,
          files: command.path
            ? []
            : [{ status: "M", path: "crates/server/src/lib.rs", additions: 12, deletions: 3 }],
          diff: `diff --git a/${target} b/${target}\n--- a/${target}\n+++ b/${target}\n@@ -1,3 +1,5 @@\n //! Hub 核心服务端入口。\n+pub async fn start_server() {}\n`,
          truncated: false,
        };
      }
      case "session_process_tree": {
        const provider = deps.find(command.session_id)?.provider;
        const base: SessionProcessEntry[] = [
          {
            pid: 4100,
            ppid: 1,
            command: (provider && CLI_CMD[provider]) || provider || "agent",
            cpu_percent_tenths: 12,
            memory_bytes: 98 * 1024 * 1024,
            elapsed: "12:04",
            is_root: true,
          },
          {
            pid: 4188,
            ppid: 4100,
            command: "cargo test -p mesh-server --lib",
            cpu_percent_tenths: 45,
            memory_bytes: 214 * 1024 * 1024,
            elapsed: "00:32",
            is_root: false,
          },
        ];
        return {
          type: "session_process_tree",
          processes: base.filter((p) => !procKilled.has(p.pid)),
        };
      }
      case "kill_session_process":
        procKilled.add(command.pid);
        return { type: "ok" };
      case "bg_task_list": {
        const now = Date.now();
        const stopped = bgStopped.has(`${command.session_id}:bg-demo01`);
        return {
          type: "bg_tasks",
          tasks: [
            {
              id: "bg-demo01",
              name: "监控发布流水线",
              kind: "command",
              command: "gh run watch --exit-status",
              status: stopped ? "stopped" : "running",
              pid: 5120,
              exit_code: null,
              started_at: now - 45_000,
              finished_at: stopped ? now : null,
              fire_at: null,
            },
          ],
        };
      }
      case "bg_task_log":
        return {
          type: "bg_task_log",
          task_id: command.task_id,
          log: "正在监听 GitHub Actions 流水线...\n✓ CI passed\n⏳ Release build in progress...\n",
          truncated: false,
        };
      case "bg_task_stop":
        bgStopped.add(`${command.session_id}:${command.task_id}`);
        deps.pushEphemeral(command.session_id, { type: "bg_tasks_changed" });
        return { type: "ok" };
      case "read_server_log":
        return {
          type: "server_log",
          path: MOCK_LOG_PATH,
          content: "2026-12-08T07:00:00Z INFO mesh_server: MeshAgent Hub 已启动\n",
          truncated: false,
          size_bytes: 68,
        };
      case "web_browser_status": {
        const allTargets = [...mockTabs.values()].flat();
        return {
          type: "web_browser",
          port: allTargets.length > 0 ? 9222 : 0,
          targets: allTargets,
        };
      }
      case "web_browser_close": {
        const owner = requireOwner(command.session_id);
        mockTabs.delete(owner);
        deps.pushEphemeral(owner, {
          type: "web_targets_changed",
          owner_id: owner,
          active_target_id: null,
        });
        return { type: "ok" };
      }
      case "web_browser_ensure": {
        const owner = requireOwner(command.session_id);
        let tabs = ownerTabs(owner);
        if (tabs.length === 0) {
          tabSeq += 1;
          tabs = [
            mkTab(`tab-${tabSeq}`, "MeshAgent Preview", "https://github.com/wendadawen/MeshAgent"),
          ];
          mockTabs.set(owner, tabs);
        }
        return { type: "web_browser", port: 9222, targets: tabs };
      }
      case "web_cdp_targets": {
        const owner = requireOwner(command.session_id);
        return { type: "web_cdp_targets", targets: ownerTabs(owner) };
      }
      case "web_cdp_new_tab": {
        const owner = requireOwner(command.session_id);
        tabSeq += 1;
        const created = mkTab(
          `tab-${tabSeq}`,
          command.url || "新标签页",
          command.url || "about:blank",
          command.port,
        );
        mockTabs.set(owner, [...ownerTabs(owner), created]);
        deps.pushEphemeral(owner, {
          type: "web_targets_changed",
          owner_id: owner,
          active_target_id: created.id,
        });
        return { type: "web_cdp_target", ...created };
      }
      case "web_cdp_close_tab": {
        const owner = requireOwner(command.session_id);
        const remaining = ownerTabs(owner).filter((t) => t.id !== command.target_id);
        if (remaining.length === 0) mockTabs.delete(owner);
        else mockTabs.set(owner, remaining);
        deps.pushEphemeral(owner, {
          type: "web_targets_changed",
          owner_id: owner,
          active_target_id: null,
        });
        return { type: "ok" };
      }
      case "web_browser_focus":
      case "web_cdp_attach":
      case "web_cdp_set_file_input":
        requireOwner(command.session_id);
        return { type: "ok" };
      case "web_cdp_resize":
      case "web_cdp_detach":
      case "web_cdp_input":
      case "web_cdp_navigate":
        return { type: "ok" };
      case "web_cdp_extract_selection":
        return { type: "web_cdp_text", text: "MeshAgent Preview" };
      case "web_control_get": {
        const owner = requireOwner(command.session_id);
        return {
          type: "web_control",
          session_id: owner,
          holder: mockControl.get(owner) ?? "ai",
          updated_at: Date.now(),
        };
      }
      case "web_control_set": {
        const owner = requireOwner(command.session_id);
        mockControl.set(owner, command.holder);
        const state = {
          session_id: owner,
          holder: command.holder,
          updated_at: Date.now(),
          ...(command.holder === "human"
            ? { reason: "用户正在亲自操作网页，请等待交还控制权后再继续写操作" }
            : {}),
        };
        deps.pushEphemeral(owner, { type: "web_control_changed", state });
        return { type: "web_control", ...state };
      }
      case "web_cdp_frame_ack":
      case "web_cdp_handle_dialog":
      case "web_cdp_select_option":
        return { type: "ok" };
      default:
        return null;
    }
  };
}
