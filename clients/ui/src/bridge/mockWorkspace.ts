// 浏览器模拟桥的工作区与日志处理器（文件树、Git、任务、宿主机浏览器实况）。

import type {
  CdpTargetInfo,
  Command,
  Event,
  FileEntry,
  FileSearchMatch,
  GitCommitInfo,
  Reply,
  Session,
} from "../protocol";
import { MOCK_LOG_PATH } from "./mockData";
import { mockError } from "./mockHub";

interface MockWorkspaceDeps {
  find: (id: string) => Session | undefined;
  pushEphemeral: (sid: string | null, event: Event) => void;
}

const DIRTY_PATH = "crates/server/src/lib.rs";
const SAMPLE_FILES: Record<string, string> = {
  "README.md": "# MeshAgent\n\n多端同步的 AI Agent 协作桌面与移动工作台。\n",
  "Cargo.toml": '[workspace]\nmembers = ["crates/protocol", "crates/server"]\n',
  [DIRTY_PATH]:
    '//! Hub 核心服务端入口。\n\npub async fn start_server() {\n    println!("MeshAgent Hub ready");\n}\n',
};

const SAMPLE_COMMIT: GitCommitInfo = {
  sha: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
  short_sha: "a1b2c3d",
  parents: [],
  author: "MeshAgent Dev",
  timestamp: Date.now() - 1_800_000,
  message: "feat: 工作区初始化",
  refs: ["HEAD -> main"],
};

const mkTab = (id: string, title: string, url: string, port = 9222): CdpTargetInfo => ({
  id,
  title,
  url,
  ws_url: `ws://127.0.0.1:${port}/devtools/page/${id}`,
});

const utf8Len = (s: string) => new TextEncoder().encode(s).length;
const toBase64 = (s: string) =>
  btoa(Array.from(new TextEncoder().encode(s), (b) => String.fromCharCode(b)).join(""));

export function createMockWorkspaceHandler(deps: MockWorkspaceDeps) {
  const procKilled = new Set<number>();
  const bgStopped = new Set<string>();
  let tabSeq = 1;
  const mockTabs = new Map<string, CdpTargetInfo[]>();
  const mockControl = new Map<string, "ai" | "human">();

  const requireOwner = (sessionId: string): string => {
    const s = deps.find(sessionId);
    if (!s) throw mockError("not_found");
    if (s.archived) throw mockError("session_archived");
    return s.parent_id ?? s.id;
  };
  const ownerTabs = (owner: string) => mockTabs.get(owner) ?? [];
  const setOwnerTabs = (owner: string, next: CdpTargetInfo[], active: string | null) => {
    if (next.length === 0) mockTabs.delete(owner);
    else mockTabs.set(owner, next);
    deps.pushEphemeral(owner, {
      type: "web_targets_changed",
      owner_id: owner,
      active_target_id: active,
    });
  };

  function listDir(rel: string): FileEntry[] {
    const prefix = rel ? `${rel}/` : "";
    const dirs = new Set<string>();
    const files: FileEntry[] = [];
    for (const [path, content] of Object.entries(SAMPLE_FILES)) {
      if (!path.startsWith(prefix)) continue;
      const rest = path.slice(prefix.length);
      const slash = rest.indexOf("/");
      if (slash >= 0) dirs.add(rest.slice(0, slash));
      else
        files.push({
          name: rest,
          path,
          is_dir: false,
          size: utf8Len(content),
          ...(path === DIRTY_PATH ? { git_status: "M" } : {}),
        });
    }
    return [
      ...[...dirs].sort().map((name) => {
        const dirPath = `${prefix}${name}`;
        return {
          name,
          path: dirPath,
          is_dir: true,
          size: 0,
          ...(DIRTY_PATH.startsWith(`${dirPath}/`) ? { git_status: "M" } : {}),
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
          size: utf8Len(content),
          truncated: false,
          binary: false,
          mime_type: null,
          data_base64: null,
        };
      }
      case "workspace_read_file_chunk": {
        const content = SAMPLE_FILES[command.path];
        if (content === undefined) throw mockError("not_found", command.path);
        const size = utf8Len(content);
        if (command.offset !== 0 && command.offset !== size) throw mockError("invalid_input");
        return {
          type: "file_chunk",
          file_name: command.path.split("/").pop() ?? "download",
          mime_type: "text/plain",
          revision: "sample",
          offset: command.offset,
          size,
          data_base64: command.offset === 0 ? toBase64(content) : "",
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
        const commits =
          q && !`${SAMPLE_COMMIT.message} ${SAMPLE_COMMIT.short_sha}`.toLowerCase().includes(q)
            ? []
            : [SAMPLE_COMMIT];
        return {
          type: "workspace_git_graph",
          current_branch: "main",
          dirty_files: [{ path: DIRTY_PATH, status: "M", staged: false }],
          dirty_dirs: ["crates", "crates/server", "crates/server/src"],
          repo_root: "/workspace/meshagent",
          branches: [
            { name: "main", current: true, remote: false, ahead: 0, behind: 0 },
            { name: "origin/main", current: false, remote: true, ahead: 0, behind: 0 },
          ],
          commits,
        };
      }
      case "workspace_git_diff": {
        const file = command.path ?? DIRTY_PATH;
        return {
          type: "workspace_git_diff",
          diff: `--- a/${file}\n+++ b/${file}\n@@ -1 +1,2 @@\n //! Hub\n+println!("updated");\n`,
          truncated: false,
        };
      }
      case "workspace_git_branch_diff":
        return {
          type: "workspace_git_branch_diff",
          current_branch: "main",
          base_ref: command.base_ref ?? "main",
          files: [{ status: "M", path: DIRTY_PATH, additions: 1, deletions: 0 }],
          diff: "",
          truncated: false,
        };
      case "workspace_git_commit":
        return {
          type: "workspace_git_commit",
          sha: SAMPLE_COMMIT.sha,
          author: SAMPLE_COMMIT.author,
          timestamp: SAMPLE_COMMIT.timestamp,
          message: SAMPLE_COMMIT.message,
          files: command.path
            ? []
            : [{ status: "M", path: DIRTY_PATH, additions: 1, deletions: 0 }],
          diff: "",
          truncated: false,
        };
      case "workspace_worktree_list":
        return {
          type: "workspace_worktrees",
          worktrees: [
            {
              path: "/workspace/meshagent",
              branch: "main",
              head_sha: "a1b2c3d",
              is_main: true,
              is_managed: false,
              dirty: false,
              active_sessions: 1,
            },
          ],
        };
      case "workspace_worktree_create":
        return {
          type: "workspace_worktree_created",
          path: `/workspace/meshagent/.meshagent-worktrees/${(command.branch_name ?? "wt").replaceAll("/", "-")}`,
          branch: command.branch_name ?? "wt",
          head_sha: "a1b2c3d",
          is_main: false,
          is_managed: true,
          dirty: false,
          active_sessions: command.bind_session ? 1 : 0,
        };
      case "workspace_worktree_remove":
        return { type: "workspace_worktree_removed", removed: true };
      case "workspace_worktree_prune":
        return { type: "workspace_worktree_pruned", removed: [], skipped: [] };
      case "session_process_tree":
        return {
          type: "session_process_tree",
          processes: [
            {
              pid: 4100,
              ppid: 1,
              command: deps.find(command.session_id)?.provider ?? "agent",
              cpu_percent_tenths: 10,
              memory_bytes: 98 * 1024 * 1024,
              elapsed: "01:00",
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
          ].filter((p) => !procKilled.has(p.pid)),
        };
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
              command: "watch",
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
          log: "正在监听 GitHub Actions 流水线...\n✓ CI passed\n",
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
        const targets = [...mockTabs.values()].flat();
        return { type: "web_browser", port: targets.length > 0 ? 9222 : 0, targets };
      }
      case "web_browser_close":
        setOwnerTabs(requireOwner(command.session_id), [], null);
        return { type: "ok" };
      case "web_browser_ensure": {
        const owner = requireOwner(command.session_id);
        let tabs = ownerTabs(owner);
        if (tabs.length === 0) {
          tabs = [mkTab(`tab-${++tabSeq}`, "MeshAgent Preview", "https://example.com/")];
          mockTabs.set(owner, tabs);
        }
        return { type: "web_browser", port: 9222, targets: tabs };
      }
      case "web_cdp_targets":
        return { type: "web_cdp_targets", targets: ownerTabs(requireOwner(command.session_id)) };
      case "web_cdp_new_tab": {
        const owner = requireOwner(command.session_id);
        const created = mkTab(
          `tab-${++tabSeq}`,
          command.url || "新标签页",
          command.url || "about:blank",
          command.port,
        );
        setOwnerTabs(owner, [...ownerTabs(owner), created], created.id);
        return { type: "web_cdp_target", ...created };
      }
      case "web_cdp_close_tab": {
        const owner = requireOwner(command.session_id);
        setOwnerTabs(
          owner,
          ownerTabs(owner).filter((t) => t.id !== command.target_id),
          null,
        );
        return { type: "ok" };
      }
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
          ...(command.holder === "human" ? { reason: "用户正在亲自操作网页" } : {}),
        };
        deps.pushEphemeral(owner, { type: "web_control_changed", state });
        return { type: "web_control", ...state };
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
      case "web_cdp_frame_ack":
      case "web_cdp_handle_dialog":
      case "web_cdp_select_option":
        return { type: "ok" };
      default:
        return null;
    }
  };
}
