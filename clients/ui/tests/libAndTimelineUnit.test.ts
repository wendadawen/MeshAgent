// 纯工具与时间线状态单元测试：压缩回合展示、工具元信息分类、CodeReader 标签/滚动 LRU 与流式草稿回滚跨页缝合。

import { beforeEach, describe, expect, it, vi } from "vitest";
import { describeCommand, describeMeshTool } from "../src/components/commandTitle";
import { commandOf, kindOf, toolSummary } from "../src/components/toolMeta";
import type { Event, EventEnvelope } from "../src/protocol";
import {
  closeCodeTab,
  getFileScroll,
  getFileScrollCount,
  makeCodeReaderScopeKey,
  MAX_OPEN_TABS,
  MAX_READER_SCOPES,
  MAX_SCROLL_ENTRIES,
  openCodeTab,
  pruneCodeReaderHubs,
  saveFileScroll,
  setActiveCodeTab,
  useCodeReader,
} from "../src/state/codeReader";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { trimTrailingChars } from "../src/state/timelineHelpers";
import type { TurnEntry } from "../src/state/types";
import { testEnvelope, testTurnFinished } from "./fixtures/domain";

describe("foldEvents 压缩回合注记展示", () => {
  const env = (seq: number, event: Event) => testEnvelope(seq, "s-1", event, 1000 + seq);
  const done = (turn_id: string): Event => testTurnFinished(turn_id, true, { duration_ms: 1000 });

  it("压缩后水位真正下降时展示精确降幅", () => {
    const tl = foldEvents([
      env(1, { type: "context_updated", used: 510_800, limit: 1_048_576, measured: true }),
      env(2, { type: "turn_started", turn_id: "c1", kind: "compact" }),
      env(3, { type: "context_updated", used: 18_500, limit: 1_048_576, measured: true }),
      env(4, done("c1")),
    ]);
    expect(tl.entries).toHaveLength(1);
    expect(tl.entries[0]).toMatchObject({
      kind: "note",
      text: "上下文已压缩 · 510.8k → 18.5k",
    });
  });

  it("压缩轮仅收到大于等于原水位的摘要调用消耗时，退化为简洁「上下文已压缩」而不显示反向变大", () => {
    const tl = foldEvents([
      env(1, { type: "context_updated", used: 510_849, limit: 1_048_576, measured: true }),
      env(2, { type: "turn_started", turn_id: "c2", kind: "compact" }),
      env(3, { type: "context_updated", used: 516_730, limit: 1_048_576, measured: true }),
      env(4, done("c2")),
    ]);
    expect(tl.entries).toHaveLength(1);
    expect(tl.entries[0]).toMatchObject({
      kind: "note",
      text: "上下文已压缩",
    });
  });
});

describe("toolMeta 工具分类与摘要", () => {
  it("将历史 other 与 ACP/MCP 工具名准确归类为中文语义标签，绝不裸露 other", () => {
    expect(kindOf("other", "Run mcp_browser_browser_navigate").label).toBe("浏览器");
    expect(kindOf("mcp_browser_browser_run_code_unsafe").label).toBe("浏览器");
    expect(kindOf("other", "Run mcp_mesh_team_mesh_team_spawn_child").label).toBe("协作");
    expect(kindOf("mesh_team_read_child").label).toBe("协作");
    expect(kindOf("other", "Run mcp_mesh_bg_mesh_bg_run").label).toBe("后台");
    expect(kindOf("other", "Run update_steps").label).toBe("计划");
    expect(kindOf("other", "Run ask_question").label).toBe("提问");
    expect(kindOf("other", "Run mcp_forge_list_prs").label).toBe("MCP");
    expect(kindOf("other", "查看当前页面").label).toBe("工具");
    expect(kindOf("other").label).toBe("工具");
    expect(kindOf("unknown").label).toBe("工具");
  });

  it("清理 MCP 重复前缀并保留有意义的命令标题", () => {
    expect(commandOf("Run mcp_browser_browser_navigate")).toBe("browser_navigate");
    expect(commandOf("Run mcp_browser_browser_run_code_unsafe")).toBe("browser_run_code_unsafe");
    expect(commandOf("Run mcp_mesh_team_mesh_team_spawn_child")).toBe("mesh_team_spawn_child");
    expect(commandOf("Run mcp_mesh_bg_mesh_bg_run")).toBe("mesh_bg_run");
    expect(commandOf("Run mcp_forge_list_prs")).toBe("forge:list_prs");
    expect(commandOf("Run update_steps")).toBe("update_steps");
    expect(commandOf("cargo test --lib")).toBe("cargo test --lib");
  });

  it.each([
    ["sed -n '150,223p' tests/sw/test_mat_bits.py", "读取 test_mat_bits.py 第 150–223 行"],
    ["sed -i '' 's/a/b/' src/a.ts", "修改 a.ts"],
    ["rg -n -g '*.ts' 'HAS_AVX|quant' src | head -5", "搜索 HAS_AVX|quant"],
    [
      "python3 - <<'PY'\nfrom pathlib import Path\np=Path('docs/todo.md')\np.write_text('x')\nPY\ngit status",
      "用脚本改写 todo.md · 查看 Git 状态",
    ],
    ["python3 -B - <<'PY'\nprint(open('a.txt').read())\nPY", "运行一段 Python 脚本"],
    ["set -eu\ncd /repo && cat > notes.md <<'EOF'\nrm -rf /\nEOF", "写入 notes.md"],
    ["make check 2>&1 | tail -5", "make check"],
    ["cat a.txt; echo ok; rm -f b.txt", "删除 b.txt · 读取 a.txt"],
    ["ssh -o BatchMode=yes V80 'cd /srv && git log -3'", "在 V80 上查看提交记录"],
    ["cd /repo", "cd /repo"],
    ["cat 'unterminated", "读取 unterminated"],
  ])("终端命令显示成看得懂的一句话：%s", (command, title) => {
    expect(describeCommand(command)).toBe(title);
  });

  it("混合引号的外壳参数完整还原；内置工具显示中文动作与任务名", () => {
    const raw = `/bin/zsh -lc 'set -e; python3 - <<'"'PY'\nimport os\nPY"`;
    expect(commandOf(raw, "终端")).toBe("set -e; python3 - <<'PY'\nimport os\nPY");
    expect(describeMeshTool("mcp", "mesh_bg_logs")).toBe("查看任务日志");
    expect(describeMeshTool("mcp", "mesh_bg_run 跑全量测试")).toBe("启动后台任务 · 跑全量测试");
    expect(describeMeshTool("shell", "git status")).toBeNull();
  });

  it("折叠摘要结合 input 聚合中文分类，不再出现 other", () => {
    const summary = toolSummary([
      { name: "other", input: "Run mcp_browser_browser_navigate", ok: true },
      { name: "other", input: "Run mcp_browser_browser_take_screenshot", ok: true },
      { name: "other", input: "Run mcp_mesh_team_mesh_team_spawn_child", ok: true },
      { name: "other", input: "Run update_steps", ok: false },
    ]);
    expect(summary.breakdown).toBe("浏览器 ×2 · 协作 ×1 · 计划 ×1");
    expect(summary.failedCount).toBe(1);
    expect(summary.runningCount).toBe(0);
    expect(summary.breakdown).not.toContain("other");
    expect(summary.title).not.toContain("other");
  });
});

describe("codeReader store", () => {
  beforeEach(() => {
    useCodeReader.setState({ scopes: Object.create(null), scopeOrder: [] });
  });

  it("isolates tabs and scrolls by hubId + sessionId scopeKey", () => {
    const k1 = makeCodeReaderScopeKey("hub-a", "s1");
    const k2 = makeCodeReaderScopeKey("hub-b", "s1");
    openCodeTab(k1, { path: "src/a.ts", title: "a.ts", lastOpenedAt: 10 });
    openCodeTab(k2, { path: "src/b.ts", title: "b.ts", lastOpenedAt: 20 });
    saveFileScroll(k1, "src/a.ts", 120);
    saveFileScroll(k2, "src/a.ts", 340);

    expect(useCodeReader.getState().scopes[k1]?.tabs.map((t) => t.path)).toEqual(["src/a.ts"]);
    expect(useCodeReader.getState().scopes[k2]?.tabs.map((t) => t.path)).toEqual(["src/b.ts"]);
    expect(getFileScroll(k1, "src/a.ts")).toBe(120);
    expect(getFileScroll(k2, "src/a.ts")).toBe(340);
  });

  it("activates existing tab without duplication and updates metadata", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: 1 });
    openCodeTab(k, { path: "b.ts", title: "b.ts", lastOpenedAt: 2 });
    openCodeTab(k, {
      path: "a.ts",
      title: "a.ts (renamed)",
      gitStatus: "M",
      gitPath: "src/a.ts",
      gitStaged: true,
      lastOpenedAt: 3,
    });
    const scope = useCodeReader.getState().scopes[k]!;
    expect(scope.tabs).toHaveLength(2);
    expect(scope.activePath).toBe("a.ts");
    expect(scope.tabs[0]).toEqual({
      path: "a.ts",
      title: "a.ts (renamed)",
      gitStatus: "M",
      gitPath: "src/a.ts",
      gitStaged: true,
      lastOpenedAt: 3,
    });
  });

  it("evicts least recently used tab when exceeding MAX_OPEN_TABS", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    for (let i = 0; i < MAX_OPEN_TABS; i += 1) {
      openCodeTab(k, { path: `f${i}.ts`, title: `f${i}.ts`, lastOpenedAt: i + 1 });
    }
    // 刷新 f0 的最近访问时间，使 f1 成为最久未用项
    openCodeTab(k, { path: "f0.ts", title: "f0.ts", lastOpenedAt: 100 });
    openCodeTab(k, { path: "new.ts", title: "new.ts", lastOpenedAt: 101 });

    const paths = useCodeReader.getState().scopes[k]!.tabs.map((t) => t.path);
    expect(paths).toHaveLength(MAX_OPEN_TABS);
    expect(paths).toContain("f0.ts");
    expect(paths).toContain("new.ts");
    expect(paths).not.toContain("f1.ts");
  });

  it("selects adjacent tab when closing active tab and retains scroll memory", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: 1 });
    openCodeTab(k, { path: "b.ts", title: "b.ts", lastOpenedAt: 2 });
    openCodeTab(k, { path: "c.ts", title: "c.ts", lastOpenedAt: 3 });
    setActiveCodeTab(k, "b.ts");
    closeCodeTab(k, "b.ts");
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("c.ts");

    closeCodeTab(k, "c.ts");
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("a.ts");

    saveFileScroll(k, "a.ts", 256);
    closeCodeTab(k, "a.ts");
    expect(useCodeReader.getState().scopes[k]?.tabs).toEqual([]);
    expect(useCodeReader.getState().scopes[k]?.activePath).toBeNull();
    expect(getFileScroll(k, "a.ts")).toBe(256);
  });

  it("ignores activating unopened tab and supports clearing activePath with null", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: 1 });
    setActiveCodeTab(k, "missing.ts");
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("a.ts");
    setActiveCodeTab(k, null);
    expect(useCodeReader.getState().scopes[k]?.activePath).toBeNull();
  });

  it("caps scopes at MAX_READER_SCOPES and scrolls at MAX_SCROLL_ENTRIES via LRU", () => {
    for (let i = 0; i < MAX_READER_SCOPES; i += 1) {
      const k = makeCodeReaderScopeKey("h1", `s${i}`);
      openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: i + 1 });
    }
    setActiveCodeTab(makeCodeReaderScopeKey("h1", "s0"), "a.ts");
    openCodeTab(makeCodeReaderScopeKey("h1", "sNew"), {
      path: "a.ts",
      title: "a.ts",
      lastOpenedAt: 999,
    });
    const state = useCodeReader.getState();
    expect(state.scopeOrder).toHaveLength(MAX_READER_SCOPES);
    expect(state.scopes[makeCodeReaderScopeKey("h1", "s0")]).toBeDefined();
    expect(state.scopes[makeCodeReaderScopeKey("h1", "s1")]).toBeUndefined();

    const k = makeCodeReaderScopeKey("h1", "scrolls");
    for (let i = 0; i < MAX_SCROLL_ENTRIES; i += 1) {
      saveFileScroll(k, `p${i}.ts`, i + 10);
    }
    saveFileScroll(k, "p0.ts", 555);
    saveFileScroll(k, "pNew.ts", 777);
    expect(getFileScroll(k, "p0.ts")).toBe(555);
    expect(getFileScroll(k, "p1.ts")).toBe(0);
    expect(getFileScroll(k, "pNew.ts")).toBe(777);
    expect(getFileScrollCount(k)).toBe(MAX_SCROLL_ENTRIES);
  });

  it("rejects prototype-pollution keys and non-finite scroll values", () => {
    for (const bad of ["__proto__", "constructor", "prototype", ""]) {
      openCodeTab(bad, { path: "a.ts", title: "a.ts" });
      saveFileScroll("ok\0s1", bad, 100);
      expect(getFileScroll("ok\0s1", bad)).toBe(0);
    }
    const k = makeCodeReaderScopeKey("h1", "s1");
    saveFileScroll(k, "a.ts", -40);
    expect(getFileScroll(k, "a.ts")).toBe(0);
    saveFileScroll(k, "a.ts", Number.NaN);
    expect(getFileScroll(k, "a.ts")).toBe(0);
    saveFileScroll(k, "a.ts", 120);
    const spy = vi.fn();
    const unsub = useCodeReader.subscribe(spy);
    saveFileScroll(k, "a.ts", 120);
    saveFileScroll(k, "a.ts", 360);
    expect(spy).not.toHaveBeenCalled();
    expect(getFileScroll(k, "a.ts")).toBe(360);
    unsub();
  });

  it("prunes scopes belonging to other hubs", () => {
    const keep = makeCodeReaderScopeKey("hub-keep", "s1");
    const drop = makeCodeReaderScopeKey("hub-drop", "s1");
    const nilHub = makeCodeReaderScopeKey(null, "s1");
    openCodeTab(keep, { path: "a.ts", title: "a.ts" });
    openCodeTab(drop, { path: "b.ts", title: "b.ts" });
    openCodeTab(nilHub, { path: "c.ts", title: "c.ts" });

    pruneCodeReaderHubs("hub-keep");
    expect(useCodeReader.getState().scopes[keep]).toBeDefined();
    expect(useCodeReader.getState().scopes[drop]).toBeUndefined();
    expect(useCodeReader.getState().scopes[nilHub]).toBeUndefined();
  });
});

describe("流式草稿回滚与跨页缝合", () => {
  const env = (seq: number, ts: number, event: Event) => testEnvelope(seq, "s1", event, ts);

  function firstTurn(entries: ReturnType<typeof foldEvents>["entries"]): TurnEntry {
    const found = entries.find((e): e is TurnEntry => e.kind === "turn");
    if (!found) throw new Error("expected turn entry");
    return found;
  }

  it("trimTrailingChars 精确按 Unicode 标量值裁切中文与代理对 emoji", () => {
    expect(trimTrailingChars("A⭐🚀B", 1)).toEqual({ text: "A⭐🚀", trimmed: 1 });
    expect(trimTrailingChars("A⭐🚀B", 2)).toEqual({ text: "A⭐", trimmed: 2 });
    expect(trimTrailingChars("A⭐🚀B", 3)).toEqual({ text: "A", trimmed: 3 });
    expect(trimTrailingChars("A⭐🚀B", 9)).toEqual({ text: "", trimmed: 4 });
  });

  it("复现多轮断流重试：撤回前 3 稿废稿，完整保留已提交播报、工具与第 4 稿", () => {
    const draft1 = "# 周报草稿\n## 1. 本周进展 ⭐⭐⭐⭐⭐\n🚀半截断";
    const draft2 = "# 周报草稿（二稿）\n## 1. 重写半截";
    const draft3 = "# 周报草稿（三稿）\n- **#566";
    const finalDraft = "# 每周项目进展汇总\n\n正式完整汇总。";
    const codePoints = (s: string) => Array.from(s).length;

    const tl = foldEvents([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "text_delta", text: "我先核对三天提交。" }),
      env(3, 1200, {
        type: "tool_started",
        call_id: "c1",
        name: "search",
        input_summary: "release notes",
      }),
      env(4, 1300, {
        type: "tool_finished",
        call_id: "c1",
        ok: true,
        output_summary: "249 commits",
      }),
      env(5, 2000, { type: "text_delta", text: draft1 }),
      env(6, 2500, { type: "stream_rollback", channel: "text", chars: codePoints(draft1) }),
      env(7, 3000, { type: "text_delta", text: draft2 }),
      env(8, 3500, { type: "stream_rollback", channel: "text", chars: codePoints(draft2) }),
      env(9, 4000, { type: "text_delta", text: draft3 }),
      env(10, 4500, { type: "stream_rollback", channel: "text", chars: codePoints(draft3) }),
      env(11, 5000, { type: "text_delta", text: finalDraft }),
      env(
        12,
        5500,
        testTurnFinished("t1", true, { duration_ms: 4500, model: "gpt-5", provider: "codex" }),
      ),
    ]);

    const turn = firstTurn(tl.entries);
    expect(turn.parts.map((p) => p.kind)).toEqual(["text", "tool", "text"]);
    expect(turn.parts[0]?.kind === "text" && turn.parts[0].text).toBe("我先核对三天提交。");
    expect(turn.parts[2]?.kind === "text" && turn.parts[2].text).toBe(finalDraft);
  });

  it("同时撤回正文与思考且不留空分片，且绝不越过工具边界误删工具前正文", () => {
    const tl = foldEvents([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "thinking_delta", text: "废思考" }),
      env(3, 1200, { type: "text_delta", text: "废正文🚀" }),
      env(4, 1300, { type: "stream_rollback", channel: "text", chars: 4 }),
      env(5, 1301, { type: "stream_rollback", channel: "thinking", chars: 3 }),
      env(6, 1400, { type: "text_delta", text: "工具前正文" }),
      env(7, 1500, { type: "tool_started", call_id: "c1", name: "shell", input_summary: "ls" }),
      env(8, 1600, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(9, 1700, { type: "text_delta", text: "工具后草稿" }),
      env(10, 1800, { type: "stream_rollback", channel: "text", chars: 999 }),
      env(11, 1900, { type: "text_delta", text: "工具后正式" }),
    ]);

    const turn = firstTurn(tl.entries);
    expect(turn.parts.map((p) => p.kind)).toEqual(["text", "tool", "text"]);
    expect(turn.parts[0]?.kind === "text" && turn.parts[0].text).toBe("工具前正文");
    expect(turn.parts[2]?.kind === "text" && turn.parts[2].text).toBe("工具后正式");
    expect(turn.pendingRollback).toBeUndefined();
  });

  it("同轮插话不阻挡正文和思考回滚，跨页时保留插话", () => {
    const old = [
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "thinking_delta", text: "想" }),
      env(3, 1200, { type: "text_delta", text: "先🚀" }),
    ];
    const newer = [
      env(4, 1300, { type: "user_steered", turn_id: "t1", text: "补充", images: [] }),
      env(5, 1400, { type: "text_delta", text: "看" }),
      env(6, 1500, { type: "stream_rollback", channel: "text", chars: 3 }),
      env(7, 1501, { type: "stream_rollback", channel: "thinking", chars: 1 }),
      env(8, 1600, { type: "text_delta", text: "完整回复" }),
      env(9, 1700, testTurnFinished("t1", true, { duration_ms: 700 })),
    ];
    for (const timeline of [
      foldEvents([...old, ...newer]),
      prependOlderEvents(old, false, foldEvents(newer)),
    ]) {
      expect(firstTurn(timeline.entries).parts).toMatchObject([
        { kind: "steer", text: "补充" },
        { kind: "text", text: "完整回复" },
      ]);
    }
  });

  it("跨页切分在废稿正中间时，向上翻页缝合仍精确抹除较早页残留废稿", () => {
    const olderEvents: EventEnvelope[] = [
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "text_delta", text: "已提交前言。" }),
      env(3, 1200, { type: "thinking_delta", text: "废思" }),
      env(4, 1300, { type: "text_delta", text: "废稿前半🚀" }),
    ];
    const newerEvents: EventEnvelope[] = [
      env(5, 1400, { type: "text_delta", text: "后半" }),
      env(6, 1500, { type: "stream_rollback", channel: "text", chars: 7 }),
      env(7, 1501, { type: "stream_rollback", channel: "thinking", chars: 2 }),
      env(8, 1600, { type: "text_delta", text: "最终正式回复" }),
      env(9, 1700, testTurnFinished("t1", true, { duration_ms: 700 })),
    ];

    const newer = foldEvents(newerEvents, EMPTY_TIMELINE);
    expect(firstTurn(newer.entries).pendingRollback).toEqual({ text: 5, think: 2 });

    const stitched = prependOlderEvents(olderEvents, false, newer);
    const turn = firstTurn(stitched.entries);
    expect(turn.pendingRollback).toBeUndefined();
    expect(turn.parts).toHaveLength(1);
    expect(turn.parts[0]?.kind === "text" && turn.parts[0].text).toBe("已提交前言。最终正式回复");
  });

  it("重复推送同一 call_id 的 tool_started 原地更新而不产生重复工具卡片", () => {
    const tl = foldEvents([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "tool_started", call_id: "c1", name: "shell", input_summary: "" }),
      env(3, 1200, {
        type: "tool_started",
        call_id: "c1",
        name: "shell",
        input_summary: "git status",
      }),
      env(4, 1300, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "clean" }),
    ]);

    const turn = firstTurn(tl.entries);
    expect(turn.parts).toHaveLength(1);
    expect(turn.parts[0]?.kind === "tool" && turn.parts[0].input).toBe("git status");
    expect(turn.parts[0]?.kind === "tool" && turn.parts[0].ok).toBe(true);
  });
});
