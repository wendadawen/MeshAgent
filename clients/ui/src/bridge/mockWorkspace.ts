// 浏览器模拟桥的第 5/6 期扩展处理器：文件树、Git 图、终端 PTY、后台任务、网页代理/CDP、用量排行与旁路对话。

import type {
  BgTaskInfo,
  Command,
  Event,
  FileEntry,
  FileSearchMatch,
  GitCommitDetail,
  GitCommitInfo,
  Reply,
  Session,
  TerminalInfo,
} from "../protocol";
import { makeSession } from "./mockData";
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
    message: "feat: 第五期工作区与第六期旁路对话",
    refs: ["HEAD -> main"],
  },
  {
    sha: "99887766554433221100ffeeddccbbaa99887766",
    short_sha: "9988776",
    parents: [],
    author: "MeshAgent Dev",
    timestamp: Date.now() - 86_400_000,
    message: "chore: 初始化核心工作区",
    refs: ["tag: v0.4.4"],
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
  const bgTasks = new Map<string, { info: BgTaskInfo; log: string }>();
  let termSeq = 0;
  let taskSeq = 0;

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
        };
      }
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
      case "workspace_git_graph":
        return {
          type: "workspace_git_graph",
          current_branch: "main",
          dirty_count: 1,
          branches: [{ name: "main", current: true, head_sha: "a1b2c3d" }],
          commits: SAMPLE_COMMITS,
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
        if (!entry) throw mockError("not_found");
        const input = decodeUtf8Base64(command.data_base64);
        const echoed = input.endsWith("\r") || input.endsWith("\n") ? `${input}\r\n$ ` : input;
        entry.buffer += echoed;
        deps.pushEphemeral(entry.info.session_id, {
          type: "terminal_output",
          terminal_id: command.terminal_id,
          data_base64: encodeUtf8Base64(echoed),
        });
        return { type: "ok" };
      }
      case "terminal_resize":
        return { type: "ok" };
      case "terminal_close":
        terminals.delete(command.terminal_id);
        return { type: "ok" };
      case "terminal_snapshot": {
        const entry = terminals.get(command.terminal_id);
        if (!entry) throw mockError("not_found");
        return {
          type: "terminal_snapshot",
          data_base64: encodeUtf8Base64(entry.buffer),
          exited: entry.info.exited,
          exit_code: entry.info.exit_code,
        };
      }
      case "bg_task_list":
        return {
          type: "bg_tasks",
          tasks: [...bgTasks.values()]
            .map((t) => t.info)
            .filter((t) => t.session_id === command.session_id),
        };
      case "bg_task_start": {
        taskSeq += 1;
        const id = `mock-bg-${taskSeq}`;
        const info: BgTaskInfo = {
          id,
          session_id: command.session_id,
          command: command.command,
          pid: 42000 + taskSeq,
          running: true,
          exit_code: null,
          started_at: Date.now(),
          finished_at: null,
        };
        const initial = `$ ${command.command}\n[mock] 后台任务已启动 (PID ${info.pid})\n`;
        bgTasks.set(id, { info, log: initial });
        deps.pushEphemeral(command.session_id, { type: "bg_task_updated", task: info });
        return { type: "bg_task", ...info };
      }
      case "bg_task_stop": {
        const entry = bgTasks.get(command.task_id);
        if (!entry) throw mockError("not_found");
        entry.info = {
          ...entry.info,
          running: false,
          exit_code: 0,
          finished_at: Date.now(),
        };
        deps.pushEphemeral(entry.info.session_id, { type: "bg_task_updated", task: entry.info });
        return { type: "bg_task", ...entry.info };
      }
      case "bg_task_log": {
        const entry = bgTasks.get(command.task_id);
        if (!entry) throw mockError("not_found");
        return { type: "bg_task_log", output: entry.log, truncated: false };
      }
      case "web_proxy_fetch":
        return {
          type: "web_proxy",
          final_url: command.url,
          status: 200,
          content_type: "text/html; charset=utf-8",
          body: `<!doctype html><html><body><h3>本机开发服务预览</h3><p>${command.url}</p></body></html>`,
          is_base64: false,
        };
      case "web_cdp_targets":
        return {
          type: "web_cdp_targets",
          targets: [
            {
              id: "mock-cdp-page-1",
              title: "Local Dev App",
              url: "http://localhost:5173/",
              ws_url: "ws://127.0.0.1:9222/devtools/page/mock-cdp-page-1",
            },
          ],
        };
      case "web_cdp_attach":
      case "web_cdp_detach":
      case "web_cdp_input":
      case "web_cdp_navigate":
        return { type: "ok" };
      case "session_usage_ranking": {
        const items = deps.sessions
          .filter((s) => !s.archived && !s.side_of)
          .slice(0, command.limit ?? 15)
          .map((s, idx) => ({
            session_id: s.id,
            title: s.title,
            provider: s.provider,
            model: s.model,
            turns: 8 - Math.min(idx, 6),
            input_tokens: 24_000 * (4 - Math.min(idx, 3)),
            output_tokens: 6_200 * (4 - Math.min(idx, 3)),
            cache_read_tokens: 12_000 * (4 - Math.min(idx, 3)),
            cost_usd_micros: 185_000 * (4 - Math.min(idx, 3)),
          }));
        return { type: "session_usage_ranking", items };
      }
      case "open_side_session": {
        const main = deps.find(command.main_session_id);
        if (!main) throw mockError("not_found");
        if (main.side_of) throw mockError("invalid_input", "旁路内部不可嵌套开启旁路");
        const existing = deps.sessions.find(
          (s) => s.side_of === command.main_session_id && !s.archived,
        );
        if (existing && !command.reset) {
          return { type: "session", ...existing };
        }
        if (existing && command.reset) {
          existing.archived = true;
          deps.push(existing.id, { type: "session_updated", session: { ...existing } });
        }
        const side = makeSession({
          id: `side-${Date.now().toString(36)}`,
          title: `旁路 · ${main.title || "未命名"}`,
          provider: main.provider,
          model: main.model,
          cwd: main.cwd,
          side_of: main.id,
        });
        deps.sessions.unshift(side);
        deps.push(side.id, { type: "session_updated", session: { ...side } });
        return { type: "session", ...side };
      }
      case "promote_side_session": {
        const target = deps.find(command.session_id);
        if (!target || !target.side_of) throw mockError("invalid_input", "该会话不是旁路对话");
        target.side_of = null;
        target.updated_at = Date.now();
        deps.push(target.id, { type: "session_updated", session: { ...target } });
        return { type: "session", ...target };
      }
      default:
        return null;
    }
  };
}
