// 把终端命令和内置工具调用翻成一句看得懂的标题。只说能从命令里确定的事，认不出就显示命令本身。

const MESH_TOOLS: Record<string, string> = {
  mesh_bg_run: "启动后台任务",
  mesh_bg_list: "查看后台任务",
  mesh_bg_logs: "查看任务日志",
  mesh_bg_timer: "设置定时提醒",
  mesh_bg_stop: "停止后台任务",
  mesh_team_list_models: "查看可用模型",
  mesh_team_spawn_child: "派出子会话",
  mesh_team_list_children: "查看子会话",
  mesh_team_read_child: "读取子会话结果",
  mesh_team_send_to_child: "给子会话发消息",
  mesh_team_stop_child: "停止子会话",
  mesh_team_decide_request: "答复子会话",
};

const GIT: Record<string, string> = {
  status: "查看 Git 状态",
  diff: "查看 Git 改动",
  log: "查看提交记录",
  show: "查看提交内容",
  add: "暂存改动",
  commit: "提交改动",
  push: "推送代码",
  pull: "拉取代码",
  fetch: "获取远端更新",
  merge: "合并分支",
  checkout: "切换分支或还原文件",
  switch: "切换分支",
  worktree: "管理 Git 工作树",
};

// 只做准备、不说明意图的步骤。全是这类步骤时才显示原命令。
const NOISE =
  /^(?:set|cd|export|unset|pwd|date|uptime|echo|printf|true|test|\[|\[\[|source|sleep|wait|exit|fi|done|for|while|if|function|trap|ulimit|chmod|local|return|\{|\}|\)|[A-Za-z_]\w*=(?:\S*|"[^"]*"|'[^']*'|\$\(.*\))$)(?:\s|$)|^[A-Za-z_]\w*=/;
const SCRIPT = /^(?:python3?|node|ruby|perl|osascript)$/;
const SCRIPT_NAME: Record<string, string> = { node: "Node", ruby: "Ruby", perl: "Perl" };
const MAX_SCAN = 20_000;
const MAX_STEPS = 2;
const CHANGES = /^(?:修改|用脚本改写|写入|删除|移动|提交改动|推送代码)/;
// 这些参数后面跟的是它自己的值，不是搜索词或文件。
const VALUE_FLAG = /^-(?:[ABCmgtT]|e|-glob|-type|-max-count|-context|-include|-exclude)$/;

interface Step {
  words: string[];
  body: string;
  writes: string | null;
}

const base = (path: string) => path.replace(/\/+$/, "").split("/").pop() || path;
const clip = (text: string, max = 48) => (text.length > max ? `${text.slice(0, max)}…` : text);

function names(paths: string[]): string {
  const all = [...new Set(paths.map(base))];
  return all.length > 2 ? `${all.slice(0, 2).join("、")} 等 ${all.length} 个文件` : all.join("、");
}

/** 按引号、反斜杠和 heredoc 切出各步。管道只看第一段，后面多是筛选输出。 */
function splitSteps(source: string): Step[] {
  const text = source.slice(0, MAX_SCAN);
  const steps: Step[] = [];
  let words: string[] = [];
  let word = "";
  let started = false;
  let piped = false;
  let writes: string | null = null;
  let redirect = false;
  let heredocs: string[] = [];
  let body = "";
  const endWord = () => {
    if (!started) return;
    if (redirect) {
      if (!word.startsWith("&") && word !== "/dev/null") writes = word;
      redirect = false;
    } else if (!piped) words.push(word);
    word = "";
    started = false;
  };
  const endStep = () => {
    endWord();
    // 循环和判断只是外壳，取里面真正执行的命令。
    while (/^(?:do|then|else|time|sudo|nohup|exec|!)$/.test(words[0] ?? "")) words = words.slice(1);
    if (words.length > 0) steps.push({ words, body, writes });
    words = [];
    writes = null;
    piped = false;
    body = "";
  };
  for (let i = 0; i < text.length; i += 1) {
    const c = text[i]!;
    if (c === "\\" && text[i + 1] === "\n") {
      endWord();
      i += 1;
    } else if (c === "\\") {
      word += text[i + 1] ?? "";
      started = true;
      i += 1;
    } else if (c === "'" || c === '"') {
      started = true;
      for (i += 1; i < text.length && text[i] !== c; i += 1) {
        if (c === '"' && text[i] === "\\") i += 1;
        word += text[i] ?? "";
      }
    } else if (c === "$" && text[i + 1] === "(") {
      started = true;
      let depth = 0;
      do {
        if (text[i] === "(") depth += 1;
        if (text[i] === ")") depth -= 1;
        word += text[i];
        i += 1;
      } while (i < text.length && (depth > 0 || text[i - 1] === "$"));
      i -= 1;
    } else if (text.startsWith("<<", i) && text[i + 2] !== "<") {
      endWord();
      const tag = /^<<-?\s*(['"]?)([A-Za-z_]\w*)\1/.exec(text.slice(i, i + 80));
      if (tag?.[2]) {
        heredocs.push(tag[2]);
        i += tag[0].length - 1;
      } else i += 1;
    } else if (c === ">") {
      if (/^\d$/.test(word)) {
        if (word !== "1") {
          // 2>&1、2>/dev/null 不是写文件。
          const rest = /^>+\s*(?:&\d|[^\s;|&]*)/.exec(text.slice(i, i + 400));
          i += (rest?.[0].length ?? 1) - 1;
          word = "";
          started = false;
          continue;
        }
        word = "";
        started = false;
      }
      endWord();
      if (text[i + 1] === ">") i += 1;
      redirect = true;
    } else if (c === "|" && text[i + 1] !== "|") {
      endWord();
      piped = true;
    } else if (c === "\n" && heredocs.length > 0) {
      endWord();
      for (const tag of heredocs) {
        const end = new RegExp(`^\\t*${tag}\\s*$`, "m").exec(text.slice(i + 1));
        const stop = end ? i + 1 + end.index : text.length;
        body += text.slice(i + 1, stop);
        i = end ? stop + end[0].length : text.length;
      }
      heredocs = [];
      endStep();
    } else if (c === ";" || c === "\n" || c === "&" || c === "|") {
      if (c === "&" && redirect) {
        word += c;
        started = true;
        continue;
      }
      if (text[i + 1] === c) i += 1;
      endStep();
    } else if (c === "#" && !started) {
      while (i + 1 < text.length && text[i + 1] !== "\n") i += 1;
    } else if (/\s/.test(c)) {
      endWord();
    } else {
      word += c;
      started = true;
    }
  }
  endStep();
  return steps;
}

const args = (words: string[]) =>
  words.slice(1).filter((w, i) => w && !w.startsWith("-") && !VALUE_FLAG.test(words[i]!));

/** 找出脚本确实写入的文件：直接写路径，或先存进变量再写。 */
function scriptWrites(code: string): string[] {
  const vars = new Map<string, string>();
  const found: string[] = [];
  const scan =
    /(\w+)\s*=\s*(?:pathlib\.)?(?:Path\(\s*)?(['"])([^'"\n]+)\2\s*\)?|(?:Path\(\s*(['"])([^'"\n]+)\4\s*\)|(\w+))\.write_(?:text|bytes)\(|open\(\s*(?:(['"])([^'"\n]+)\7|(\w+))\s*,\s*(?:mode\s*=\s*)?['"][wax]|write(?:FileSync|File)\(\s*(?:(['"`])([^'"`\n]+)\10|(\w+))/g;
  for (const m of code.matchAll(scan)) {
    if (m[1] && m[3] && !m[0].includes("write_")) vars.set(m[1], m[3]);
    const path = m[5] ?? m[8] ?? m[11] ?? vars.get(m[6] ?? m[9] ?? m[12] ?? "");
    if (path) found.push(path);
  }
  return found;
}

function patchFiles(body: string): string[] {
  return [...body.matchAll(/^\*\*\* (?:Add|Update|Delete) File: (.+)$/gm)].map((m) => m[1]!.trim());
}

function describeStep(step: Step): string {
  const { words, body, writes } = step;
  const raw = clip(words.join(" ").replace(/\s+/g, " "), 80);
  const cmd = base(words[0] ?? "");
  const rest = args(words);
  if (cmd === "apply_patch") {
    const files = patchFiles(body || words.slice(1).join("\n"));
    return files.length > 0 ? `修改 ${names(files)}` : "修改文件";
  }
  if (SCRIPT.test(cmd)) {
    const inline = words.findIndex((w) => w === "-c" || w === "-e" || w === "-p");
    const code = body || (inline > 0 ? (words[inline + 1] ?? "") : "");
    if (!code) {
      const mod = words.indexOf("-m");
      if (mod > 0 && words[mod + 1]) return `运行 ${words.slice(mod + 1, mod + 3).join(" ")}`;
      return rest[0] ? `运行 ${base(rest[0])}` : raw;
    }
    const files = scriptWrites(code);
    if (files.length > 0) return `用脚本改写 ${names(files)}`;
    return `运行一段 ${SCRIPT_NAME[cmd] ?? (cmd === "osascript" ? "AppleScript" : "Python")} 脚本`;
  }
  if (writes && /^(?:cat|echo|printf|tee)$/.test(cmd)) return `写入 ${base(writes)}`;
  if (cmd === "ssh") {
    let at = 1;
    while (words[at]?.startsWith("-")) at += /^-[bcDEeFIiJLlmOopQRSWw]$/.test(words[at]!) ? 2 : 1;
    const host = words[at];
    if (!host) return raw;
    const inner = words.slice(at + 1).join(" ") || body;
    return inner ? `在 ${host} 上${describeCommand(inner)}` : `连接 ${host}`;
  }
  if (cmd === "git") {
    let at = 1;
    while (words[at]?.startsWith("-")) at += /^-[Cc]$/.test(words[at]!) ? 2 : 1;
    return GIT[words[at] ?? ""] ?? raw;
  }
  if (cmd === "sed") {
    if (words.some((w) => /^-[a-zA-Z]*i/.test(w))) {
      const files = rest.slice(1);
      return files.length > 0 ? `修改 ${names(files)}` : raw;
    }
    const files = rest.slice(1);
    const range = /^(\d+),(\d+)p$/.exec(rest[0] ?? "");
    if (files.length === 0) return raw;
    return range && files.length === 1
      ? `读取 ${base(files[0]!)} 第 ${range[1]}–${range[2]} 行`
      : `读取 ${names(files)}`;
  }
  if (/^(?:cat|head|tail|less|nl|bat)$/.test(cmd)) {
    const files = rest.filter((w) => !/^\d+$/.test(w));
    return files.length > 0 ? `读取 ${names(files)}` : raw;
  }
  if (/^(?:rg|grep|egrep|fgrep|ag)$/.test(cmd)) {
    const flag = words.findIndex((w) => w === "-e" || w === "--regexp");
    const pattern = flag > 0 ? words[flag + 1] : rest[0];
    if (words.includes("--files")) return "查找文件";
    return pattern ? `搜索 ${clip(pattern)}` : raw;
  }
  if (cmd === "ls" || cmd === "tree") return rest[0] ? `列出 ${names(rest)}` : "列出文件";
  if (cmd === "find" || cmd === "fd") return "查找文件";
  if (cmd === "rm") return rest.length > 0 ? `删除 ${names(rest)}` : raw;
  if (cmd === "mkdir") return rest.length > 0 ? `新建目录 ${names(rest)}` : raw;
  if ((cmd === "cp" || cmd === "mv") && rest.length > 1)
    return `${cmd === "cp" ? "复制" : "移动"} ${names(rest.slice(0, -1))}`;
  return raw;
}

/** 多步命令先说改了什么，再说做了什么，最多两件。相邻的同类读取和搜索并成一件。 */
export function describeCommand(command: string): string {
  const steps = splitSteps(command).filter((s) => s.writes || !NOISE.test(s.words.join(" ")));
  if (steps.length === 0) return command.trim().split("\n")[0]?.trim() ?? "";
  const merged: string[] = [];
  for (const title of new Set(steps.map(describeStep).filter(Boolean))) {
    const verb = /^(?:读取|搜索) /.exec(title)?.[0];
    const at = verb ? merged.findIndex((t) => t.startsWith(verb)) : -1;
    if (!verb || at < 0) merged.push(title);
    else if (!merged[at]!.endsWith("等")) merged[at] = `${merged[at]} 等`;
  }
  const ordered = [
    ...merged.filter((t) => CHANGES.test(t)),
    ...merged.filter((t) => !CHANGES.test(t)),
  ];
  return ordered.slice(0, MAX_STEPS).join(" · ") + (ordered.length > MAX_STEPS ? " …" : "");
}

/** 内置协作与后台工具的中文动作，附带任务名（如有）。 */
export function describeMeshTool(name: string, command: string): string | null {
  const hit = /(mesh_(?:bg|team)_[a-z_]+)/;
  const tool = hit.exec(command.split(/\s/)[0] ?? "")?.[1] ?? hit.exec(name)?.[1];
  const title = tool ? MESH_TOOLS[tool] : undefined;
  if (!title) return null;
  const detail = hit.test(command)
    ? command
        .replace(/^\S+\s*/, "")
        .split("\n")[0]!
        .trim()
    : "";
  return detail && !detail.startsWith("{") ? `${title} · ${clip(detail)}` : title;
}
