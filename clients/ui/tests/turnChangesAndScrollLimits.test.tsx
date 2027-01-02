// 变更摘要路径提取、思考区链接拦截、自动补页上限与草稿模型恢复回归测试。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ProviderInfo } from "../src/protocol";
import { patchNewChatDraft } from "../src/state/drafts";
import * as linkRouter from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import type { Part } from "../src/state/types";
import { NewChat } from "../src/views/chat/NewChat";
import { collectTurnFileChanges } from "../src/views/chat/TurnChangesBar";
import { Thinking } from "../src/views/chat/TurnThinking";
import { createChatScrollActions } from "../src/views/chat/chatScrollActions";
import { MAX_AUTO_FILL_PAGES } from "../src/views/chat/chatScrollInput";
import { createChatScrollState, type ChatScrollOptions } from "../src/views/chat/chatWindow";
import { testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testModel, testSession } from "./fixtures/domain";

function editPart(id: string, output: string): Part {
  return {
    kind: "tool",
    id,
    name: "edit_file",
    input: "",
    output,
    ok: true,
    startedAt: 1,
    durationMs: 1,
  };
}

function makeScrollBox(clientHeight: number, scrollHeight: number, scrollTop = 0) {
  const box = document.createElement("div");
  let ch = clientHeight;
  let sh = scrollHeight;
  let st = scrollTop;
  Object.defineProperty(box, "clientHeight", { get: () => ch, configurable: true });
  Object.defineProperty(box, "scrollHeight", { get: () => sh, configurable: true });
  Object.defineProperty(box, "scrollTop", {
    get: () => st,
    set: (v: number) => {
      st = v;
    },
    configurable: true,
  });
  return {
    box,
    setDims(next: { clientHeight?: number; scrollHeight?: number; scrollTop?: number }) {
      if (next.clientHeight !== undefined) ch = next.clientHeight;
      if (next.scrollHeight !== undefined) sh = next.scrollHeight;
      if (next.scrollTop !== undefined) st = next.scrollTop;
    },
  };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1")],
    connection: { state: "disconnected", reason: null },
    sessions: [],
    activeId: null,
    providers: [],
    newChat: null,
  });
});

describe("TurnChangesBar 路径提取、多文件统计与无回溯守卫", () => {
  it("提取各类 Applied edit 输出（含冒号直跟、to、括号内斜杠与反引号空格路径）", () => {
    const cases: Array<{ out: string; paths: string[]; added?: number; removed?: number }> = [
      { out: "Applied 2 edits: src/app/page.tsx", paths: ["src/app/page.tsx"] },
      { out: "Applied 1 edit to foo/bar.ts", paths: ["foo/bar.ts"] },
      { out: "Applied 2 edits to src/a.ts (+3/-1)", paths: ["src/a.ts"], added: 3, removed: 1 },
      { out: "Applied 1 edit (replace foo/bar) in src/a.ts", paths: ["src/a.ts"] },
      { out: "Applied 1 edit: in src/a.ts", paths: ["src/a.ts"] },
      { out: "Applied 1 edit in `src/with spaces/a.ts`", paths: ["src/with spaces/a.ts"] },
    ];
    for (const [idx, tc] of cases.entries()) {
      const res = collectTurnFileChanges([editPart(`t-${idx}`, tc.out)], "/repo");
      expect(
        res.files.map((f) => f.path),
        tc.out,
      ).toEqual(tc.paths);
      if (tc.added !== undefined) expect(res.totalAdded, tc.out).toBe(tc.added);
      if (tc.removed !== undefined) expect(res.totalRemoved, tc.out).toBe(tc.removed);
    }
  });

  it("全局迭代多文件 (+A/-D) 统计并取 before 中最后一个 in/to/file 匹配", () => {
    const out = [
      "Ready to write changes in src/app/page.tsx (+3/-1)",
      "Prepared to update file src/lib/util.ts (+5/-2)",
    ].join("\n");
    const res = collectTurnFileChanges([editPart("multi-stat", out)], "/repo");
    expect(res.files).toEqual([
      { path: "src/app/page.tsx", added: 3, removed: 1 },
      { path: "src/lib/util.ts", added: 5, removed: 2 },
    ]);
    expect(res.totalAdded).toBe(8);
    expect(res.totalRemoved).toBe(3);
  });

  it("独立段落回退拒绝未加引号含空白整句，仍保留裸路径与反引号含空格路径", () => {
    const out = [
      "Done. See docs/guide.md",
      "No changes needed for src/a.ts",
      "Replaced foo in src/bar.ts",
      "src/real.ts",
      "`src/with space/file.ts`",
    ].join("\n\n");
    const res = collectTurnFileChanges([editPart("prose", out)], "/repo");
    expect(res.files.map((f) => f.path)).toEqual(["src/real.ts", "src/with space/file.ts"]);
  });

  it("剥离句末标点与不成对的外围括号，同时保留路径内合法括号", () => {
    const out = [
      "Updated file src/a.ts,",
      "Updated file src/b.ts。",
      "Updated file src/c.ts.",
      "Updated file src/d.ts).",
      "Updated file (src/e.ts",
      "Updated file src/app/(group)/page.tsx",
    ].join("\n");
    const res = collectTurnFileChanges([editPart("punct", out)], "/repo");
    expect(res.files.map((f) => f.path)).toEqual([
      "src/a.ts",
      "src/b.ts",
      "src/c.ts",
      "src/d.ts",
      "src/e.ts",
      "src/app/(group)/page.tsx",
    ]);
  });

  it("长对抗输入无回溯且仍能捕获尾部真实路径", () => {
    expect(
      collectTurnFileChanges([editPart("adv-1", "Applied 1 edit ".repeat(2200))], "/repo").files,
    ).toEqual([]);
    expect(
      collectTurnFileChanges([editPart("adv-2", "Applied 1 edit (unclosed ".repeat(200))], "/repo")
        .files,
    ).toEqual([]);
    expect(
      collectTurnFileChanges([editPart("adv-3", "Applied 1 edit " + "x".repeat(12_000))], "/repo")
        .files,
    ).toEqual([]);
    expect(
      collectTurnFileChanges([editPart("adv-4", "Applied 1 edit: ".repeat(2200))], "/repo").files,
    ).toEqual([]);
    expect(
      collectTurnFileChanges([editPart("adv-5", "Ready to write ".repeat(2200))], "/repo").files,
    ).toEqual([]);
    const tail = collectTurnFileChanges(
      [editPart("adv-tail", "Applied 1 edit ".repeat(1500) + "Applied 2 edits: src/tail.ts")],
      "/repo",
    );
    expect(tail.files.map((f) => f.path)).toEqual(["src/tail.ts"]);
  });
});

describe("TurnThinking Markdown onOpenLink 拦截", () => {
  it("实时态与折叠展开态点击相对路径链接均阻止默认导航并经 handleMarkdownLink 处理", () => {
    const linkSpy = vi.spyOn(linkRouter, "handleMarkdownLink").mockImplementation(() => {});
    useMesh.setState({ activeId: "s-1", sessions: [testSession({ id: "s-1" })] });

    const liveView = render(
      <Thinking partId="th-live" text="参考 [doc](other.md)" live sessionId="s-1" />,
    );
    const liveLink = screen.getByRole("link", { name: "doc" });
    expect(
      liveLink.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true })),
    ).toBe(false);
    expect(linkSpy).toHaveBeenCalledWith("s-1", "other.md");
    liveView.unmount();

    linkSpy.mockClear();
    render(<Thinking partId="th-done" text="查看 [spec](docs/spec.md)" live={false} />);
    fireEvent.click(screen.getByRole("button", { name: "思考过程" }));
    const doneLink = screen.getByRole("link", { name: "spec" });
    expect(
      doneLink.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true })),
    ).toBe(false);
    expect(linkSpy).toHaveBeenCalledWith("s-1", "docs/spec.md");
  });
});

describe("chatScrollActions 连续纯协作事件自动补页有界上限", () => {
  it("最多连续自动补页 MAX_AUTO_FILL_PAGES 次；手动拉取、真实滚动与满屏可重置计数", () => {
    const onLoadEarlier = vi.fn();
    const { box, setDims } = makeScrollBox(600, 200, 0);
    const state = createChatScrollState(1000, 1000, 0);
    const optsRef = {
      current: {
        entries: [],
        firstSeq: 1000,
        lastSeq: 1000,
        loaded: true,
        hasMore: true,
        loadingMore: false,
        connected: true,
        onLoadEarlier,
      } satisfies ChatScrollOptions,
    };
    const act = createChatScrollActions({
      state,
      optsRef,
      scrollRef: { current: box },
      flowRef: { current: null },
      setPill: vi.fn(),
      setWin: vi.fn(),
    });

    const results: boolean[] = [];
    for (let i = 0; i < MAX_AUTO_FILL_PAGES + 4; i += 1) {
      optsRef.current.firstSeq = 1000 - i * 50;
      results.push(act.maybeAutoFill(box));
    }
    expect(results.slice(0, MAX_AUTO_FILL_PAGES).every(Boolean)).toBe(true);
    expect(results.slice(MAX_AUTO_FILL_PAGES).every((v) => !v)).toBe(true);
    expect(onLoadEarlier).toHaveBeenCalledTimes(MAX_AUTO_FILL_PAGES);

    act.triggerLoadEarlier();
    expect(onLoadEarlier).toHaveBeenCalledTimes(MAX_AUTO_FILL_PAGES + 1);
    optsRef.current.firstSeq = 200;
    expect(act.maybeAutoFill(box)).toBe(true);
    expect(onLoadEarlier).toHaveBeenCalledTimes(MAX_AUTO_FILL_PAGES + 2);

    for (let i = 1; i < MAX_AUTO_FILL_PAGES; i += 1) {
      optsRef.current.firstSeq = 200 - i * 10;
      expect(act.maybeAutoFill(box)).toBe(true);
    }
    optsRef.current.firstSeq = 90;
    expect(act.maybeAutoFill(box)).toBe(false);

    state.lastClientH = 600;
    state.lastScrollH = 500;
    state.lastScrollTop = 100;
    setDims({ scrollHeight: 400, scrollTop: 0 });
    act.handleScroll();
    expect(act.maybeAutoFill(box)).toBe(false);

    setDims({ scrollHeight: 900, scrollTop: 120 });
    act.handleScroll();
    setDims({ scrollHeight: 200, scrollTop: 0 });
    optsRef.current.firstSeq = 80;
    expect(act.maybeAutoFill(box)).toBe(true);

    state.autoFillPages = MAX_AUTO_FILL_PAGES;
    setDims({ scrollHeight: 900 });
    expect(act.maybeAutoFill(box)).toBe(false);
    expect(state.autoFillPages).toBe(0);
  });
});

describe("NewChat 按 provider 恢复模型选择", () => {
  it("切换 provider 时优先恢复本草稿 selectedByProvider 中的模型与参数，而非全局默认", () => {
    const providers: ProviderInfo[] = [
      {
        kind: "claude",
        label: "Claude",
        protocol: "Stream",
        available: true,
        version: "1.0.0",
        default_model: "claude-sonnet-4",
        auto_compact: { mode: "fixed_default", default_label: "默认" },
        native_steer: false,
        native_compact: false,
        models: [
          testModel("claude-sonnet-4", "Claude Sonnet 4", {
            efforts: ["low", "high"],
            default_effort: "low",
            supports_thinking: true,
          }),
          testModel("claude-opus-4", "Claude Opus 4", {
            efforts: ["low", "high"],
            default_effort: "low",
            supports_thinking: true,
          }),
        ],
      },
      {
        kind: "codex",
        label: "Codex",
        protocol: "JSON-RPC",
        available: true,
        version: "1.0.0",
        default_model: "gpt-5",
        auto_compact: { mode: "fixed_default", default_label: "默认" },
        native_steer: false,
        native_compact: false,
        models: [
          testModel("gpt-5", "GPT-5", {
            efforts: ["medium", "high"],
            default_effort: "medium",
          }),
          testModel("gpt-5-mini", "GPT-5 Mini", {
            efforts: ["medium", "high"],
            default_effort: "medium",
          }),
        ],
      },
    ];
    let draft = patchNewChatDraft(
      { key: "nc-1", dir: null, noDir: true },
      {
        selected: {
          provider: "claude",
          model: "claude-opus-4",
          effort: "high",
          fast: false,
          thinking: true,
          context_tier: null,
        },
      },
    );
    draft = patchNewChatDraft(draft, {
      selected: {
        provider: "codex",
        model: "gpt-5-mini",
        effort: "high",
        fast: false,
        thinking: false,
        context_tier: null,
      },
    });
    useMesh.setState({
      hubId: "h1",
      hubName: "Hub 1",
      hubs: [testHub("h1", "Hub 1")],
      connection: testConnectedState("h1", "Hub 1"),
      providers,
      newChat: draft,
      modelPrefs: {
        last_provider: "codex",
        by_provider: {
          claude: {
            model: "claude-sonnet-4",
            effort: "low",
            fast: false,
            thinking: false,
          },
          codex: {
            model: "gpt-5",
            effort: "medium",
            fast: false,
            thinking: false,
          },
        },
      },
    });

    const view = render(
      <NewChat draft={draft} narrow={false} collapsed={false} onExpand={vi.fn()} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /GPT|gpt/ }));
    fireEvent.click(screen.getByRole("tab", { name: "Claude Code" }));
    const claudeSelected = useMesh.getState().newChat?.selected;
    expect(claudeSelected?.provider).toBe("claude");
    expect(claudeSelected?.model).toBe("claude-opus-4");
    expect(claudeSelected?.effort).toBe("high");

    const updatedDraft = useMesh.getState().newChat!;
    view.rerender(
      <NewChat draft={updatedDraft} narrow={false} collapsed={false} onExpand={vi.fn()} />,
    );
    fireEvent.click(screen.getByRole("tab", { name: "Codex" }));
    const codexSelected = useMesh.getState().newChat?.selected;
    expect(codexSelected?.provider).toBe("codex");
    expect(codexSelected?.model).toBe("gpt-5-mini");
    expect(codexSelected?.effort).toBe("high");
  });
});
