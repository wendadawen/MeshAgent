// 浏览器模拟桥的工作区、日志与用量排行处理器（文件树、Git、PTY 终端、进程树、宿主机浏览器实况）。

import type {
  BgTaskInfo,
  CdpTargetInfo,
  Command,
  Event,
  FileEntry,
  FileSearchMatch,
  GitCommitDetail,
  GitCommitInfo,
  Reply,
  Session,
  SessionProcessEntry,
  TerminalInfo,
} from "../protocol";
import { mockError } from "./mockHub";

interface MockWorkspaceDeps {
  sessions: Session[];
  find: (id: string) => Session | undefined;
  push: (sid: string | null, event: Event) => void;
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
    timestamp: Date.now() - 1800_000,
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

function encodeUtf8Base64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

function decodeUtf8Base64(b64: string): string {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) bytes[i] = bin.charCodeAt(i);
  return new TextDecoder().decode(bytes);
}

export function createMockWorkspaceHandler(deps: MockWorkspaceDeps) {
  const terminals = new Map<string, { info: TerminalInfo; buffer: string }>();
  const procKilled = new Set<number>();
  let mockTabs: CdpTargetInfo[] = [
    {
      id: "tab-1",
      title: "MeshAgent Preview",
      url: "https://github.com/wendadawen/MeshAgent",
      ws_url: "ws://127.0.0.1:9222/devtools/page/tab-1",
    },
  ];
  let termSeq = 0;
  let tabSeq = 1;
  const bgStopped = new Set<string>();
  const tabOwners = new Map<string, string>();
  const resolveOwner = (sid: string | null | undefined): string | null => {
    if (!sid) return null;
    const sess = deps.find(sid);
    return sess?.parent_id ?? sess?.id ?? sid;
  };
  const tabsForOwner = (owner: string | null): CdpTargetInfo[] =>
    owner ? mockTabs.filter((t) => tabOwners.get(t.id) === owner) : mockTabs;

  function listDir(rel: string): FileEntry[] {
    const prefix = rel ? `${rel.replace(/^\/+|\/+$/g, "")}/` : "";
    const dirs = new Set<string>();
    const files: FileEntry[] = [];
    for (const [path, content] of Object.entries(SAMPLE_FILES)) {
      if (!path.startsWith(prefix)) continue;
      const rest = path.slice(prefix.length);
      const slash = rest.indexOf("/");
      if (slash >= 0) {
        dirs.add(rest.slice(0, slash));
      } else {
        files.push({ name: rest, path, is_dir: false, size: content.length });
      }
    }
    const dirEntries: FileEntry[] = [...dirs].sort().map((name) => ({
      name,
      path: `${prefix}${name}`,
      is_dir: true,
      size: 0,
    }));
    files.sort((a, b) => a.name.localeCompare(b.name));
    return [...dirEntries, ...files];
  }

  return function handle(command: Command): Reply | null {
    switch (command.type) {
      case "workspace_list_files": {
        const rel = (command.path ?? "").replace(/^\/+|\/+$/g, "");
        return { type: "workspace_files", entries: listDir(rel) };
      }
      case "workspace_read_file": {
        const content = SAMPLE_FILES[command.path];
        if (content === undefined) throw mockError("not_found", command.path);
        return {
          type: "workspace_file",
          path: command.path,
          content,
          size: content.length,
          total_lines: content.split("\n").length,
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
      case "web_download_list":
        return { type: "web_downloads", downloads: [] };
      case "workspace_search_files": {
        const q = command.query.trim().toLowerCase();
        const matches: FileSearchMatch[] = [];
        for (const [path, content] of Object.entries(SAMPLE_FILES)) {
          if (command.search_content) {
            const lines = content.split("\n");
            for (let i = 0; i < lines.length; i += 1) {
              const line = lines[i] ?? "";
              if (line.toLowerCase().includes(q)) {
                matches.push({ path, line: i + 1, preview: line });
              }
            }
          } else if (path.toLowerCase().includes(q)) {
            matches.push({ path, line: null, preview: null });
          }
        }
        return { type: "workspace_search", matches };
      }
      case "workspace_git_graph": {
        const q = (command.search ?? "").trim().toLowerCase();
        const commits = q
          ? SAMPLE_COMMITS.filter(
              (c) =>
                c.message.toLowerCase().includes(q) ||
                c.short_sha.toLowerCase().includes(q) ||
                c.author.toLowerCase().includes(q),
            )
          : SAMPLE_COMMITS;
        return {
          type: "workspace_git_graph",
          current_branch: "main",
          dirty_count: 1,
          dirty_files: [{ path: "crates/server/src/lib.rs", status: "M", staged: false }],
          branches: [
            {
              name: "main",
              current: true,
              head_sha: "a1b2c3d",
              remote: false,
              ahead: 1,
              behind: 0,
            },
            {
              name: "origin/main",
              current: false,
              head_sha: "9988776",
              remote: true,
              ahead: 0,
              behind: 0,
            },
          ],
          commits,
        };
      }
      case "workspace_git_diff":
        return {
          type: "workspace_git_diff",
          diff: `--- a/${command.path ?? "crates/server/src/lib.rs"}\n+++ b/${command.path ?? "crates/server/src/lib.rs"}\n@@ -1,2 +1,3 @@\n //! Hub 核心服务端入口。\n+println!("updated");\n`,
          truncated: false,
        };
      case "workspace_git_commit": {
        const commit = SAMPLE_COMMITS.find((c) => c.sha === command.sha) ?? SAMPLE_COMMITS[0]!;
        const detail: GitCommitDetail = {
          sha: commit.sha,
          author: commit.author,
          timestamp: commit.timestamp,
          message: commit.message,
          files: [{ status: "M", path: "crates/server/src/lib.rs", additions: 12, deletions: 3 }],
          diff: "@@ -1,3 +1,5 @@\n //! Hub 核心服务端入口。\n+pub async fn start_server() {}\n",
          truncated: false,
        };
        return { type: "workspace_git_commit", ...detail };
      }
      case "terminal_list":
        return {
          type: "terminals",
          terminals: [...terminals.values()]
            .map((t) => t.info)
            .filter((t) => t.session_id === command.session_id),
        };
      case "terminal_create": {
        termSeq += 1;
        const id = `mock-term-${termSeq}`;
        const info: TerminalInfo = {
          id,
          session_id: command.session_id,
          title: `终端 ${termSeq}`,
          cols: command.cols,
          rows: command.rows,
          exited: false,
          exit_code: null,
          created_at: Date.now(),
        };
        const banner = "MeshAgent 模拟终端\r\n$ ";
        terminals.set(id, { info, buffer: banner });
        return { type: "terminal", ...info };
      }
      case "terminal_write": {
        const entry = terminals.get(command.terminal_id);
        if (!entry) throw mockError("not_found", command.terminal_id);
        const text = decodeUtf8Base64(command.data_base64);
        const echo = text.includes("\r") ? `${text}\r\n$ ` : text;
        entry.buffer += echo;
        deps.pushEphemeral(entry.info.session_id, {
          type: "terminal_output",
          terminal_id: command.terminal_id,
          data_base64: encodeUtf8Base64(echo),
        });
        return { type: "ok" };
      }
      case "terminal_resize": {
        const entry = terminals.get(command.terminal_id);
        if (entry) {
          entry.info.cols = command.cols;
          entry.info.rows = command.rows;
        }
        return { type: "ok" };
      }
      case "terminal_close":
        terminals.delete(command.terminal_id);
        return { type: "ok" };
      case "terminal_snapshot": {
        const entry = terminals.get(command.terminal_id);
        if (!entry) throw mockError("not_found", command.terminal_id);
        return {
          type: "terminal_snapshot",
          data_base64: encodeUtf8Base64(entry.buffer),
          exited: entry.info.exited,
          exit_code: entry.info.exit_code,
        };
      }
      case "session_process_tree": {
        const base: SessionProcessEntry[] = [
          {
            pid: 4100,
            ppid: 1,
            source: "agent",
            command: "agy acp",
            cpu_percent_tenths: 12,
            memory_bytes: 98 * 1024 * 1024,
            elapsed: "12:04",
            is_root: true,
          },
          {
            pid: 4188,
            ppid: 4100,
            source: "agent",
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
        const tasks: BgTaskInfo[] = [
          {
            id: "bg-demo01",
            name: "监控发布流水线",
            kind: "command",
            command: "gh run watch --exit-status",
            status: bgStopped.has("bg-demo01") ? "stopped" : "running",
            pid: 5120,
            exit_code: null,
            started_at: now - 45_000,
            finished_at: bgStopped.has("bg-demo01") ? now : null,
            fire_at: null,
            log_preview: "✓ CI passed, waiting for Release macOS...",
          },
        ];
        return { type: "bg_tasks", tasks };
      }
      case "bg_task_log":
        return {
          type: "bg_task_log",
          task_id: command.task_id,
          log: "正在监听 GitHub Actions 流水线...\n✓ CI passed\n⏳ Release build in progress...\n",
          truncated: false,
        };
      case "bg_task_stop":
        bgStopped.add(command.task_id);
        deps.pushEphemeral(command.session_id, { type: "bg_tasks_changed" });
        return { type: "ok" };
      case "read_server_log":
        return {
          type: "server_log",
          path: "/Users/me/.meshagent/server.log",
          content: "2026-12-08T07:00:00Z INFO mesh_server: MeshAgent Hub 已启动\n",
          truncated: false,
          size_bytes: 68,
        };
      case "web_browser_ensure": {
        const owner = resolveOwner(command.session_id);
        let targets = tabsForOwner(owner);
        if (owner && targets.length === 0) {
          const unowned = mockTabs.find((t) => !tabOwners.has(t.id));
          if (unowned) {
            tabOwners.set(unowned.id, owner);
            targets = [unowned];
          } else {
            tabSeq += 1;
            const created: CdpTargetInfo = {
              id: `tab-${tabSeq}`,
              title: "新标签页",
              url: "about:blank",
              ws_url: `ws://127.0.0.1:9222/devtools/page/tab-${tabSeq}`,
            };
            mockTabs = [...mockTabs, created];
            tabOwners.set(created.id, owner);
            targets = [created];
          }
        }
        return {
          type: "web_browser",
          port: 9222,
          cdp_url: "http://127.0.0.1:9222",
          browser_name: "Chrome/135.0",
          managed: true,
          targets,
        };
      }
      case "web_cdp_targets":
        return {
          type: "web_cdp_targets",
          targets: tabsForOwner(resolveOwner(command.session_id)),
        };
      case "web_cdp_new_tab": {
        tabSeq += 1;
        const created: CdpTargetInfo = {
          id: `tab-${tabSeq}`,
          title: command.url || "新标签页",
          url: command.url || "about:blank",
          ws_url: `ws://127.0.0.1:${command.port}/devtools/page/tab-${tabSeq}`,
        };
        mockTabs = [...mockTabs, created];
        const owner = resolveOwner(command.session_id);
        if (owner) {
          tabOwners.set(created.id, owner);
          deps.pushEphemeral(owner, {
            type: "web_targets_changed",
            owner_id: owner,
            active_target_id: created.id,
          });
        }
        return { type: "web_cdp_target", ...created };
      }
      case "web_cdp_close_tab":
        tabOwners.delete(command.target_id);
        mockTabs = mockTabs.filter((t) => t.id !== command.target_id);
        return { type: "ok" };
      case "web_cdp_attach":
      case "web_cdp_resize":
      case "web_cdp_detach":
      case "web_cdp_input":
      case "web_cdp_navigate":
        return { type: "ok" };
      case "web_cdp_extract_text":
        return {
          type: "web_cdp_text",
          text: command.selection_only
            ? "MeshAgent Preview"
            : "MeshAgent Preview\nhttps://github.com/wendadawen/MeshAgent",
        };
      case "session_usage_ranking":
        return {
          type: "session_usage_ranking",
          items: deps.sessions
            .filter((s) => !s.archived)
            .slice(0, command.limit ?? 20)
            .map((s, idx) => ({
              session_id: s.id,
              title: s.title || "未命名会话",
              provider: s.provider,
              model: s.model,
              input_tokens: 18_000 + idx * 4_200,
              output_tokens: 3_600 + idx * 900,
              cache_read_tokens: 12_000 + idx * 2_000,
              turns: 4 + idx,
              cost_usd_micros: 120_000 + idx * 35_000,
            })),
        };
      default:
        return null;
    }
  };
}
