// Phase 4-A3 全链路单测：停靠决策卡、子会话原地审批、命令头尾截断、1/N 向导保答案、输入舱心流与长消息折叠。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DecisionCommandPreview,
  splitHeadTailCommand,
} from "../src/components/DecisionCommandPreview";
import { ApprovalCard } from "../src/components/DecisionCards";
import { PROVIDERS } from "../src/bridge/mockData";
import { useMesh } from "../src/state/store";
import * as connection from "../src/state/connection";
import { clearPersistedDraftsForHub } from "../src/state/draftPersistence";
import {
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import type { ImageAttachment, Session, TurnEntry } from "../src/state/types";
import { clearCollabViewMemory, Collaboration } from "../src/views/chat/Collaboration";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import {
  clearScrollMemory,
  readScrollPosition,
  rememberScrollPosition,
} from "../src/views/chat/scrollMemory";
import { TurnView } from "../src/views/chat/TurnView";
import { UserMessage } from "../src/views/chat/UserMessage";
import { Composer } from "../src/views/composer/Composer";
import { ACTION_GUARD_MS } from "../src/views/composer/ComposerActions";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import { imageFingerprint } from "../src/views/composer/composerImages";
import { applyAtMention, detectAtMention } from "../src/views/composer/FileMentionPopover";
import { DEFAULT_TEST_CAPS, testConnectedState } from "./fixtures/bridge";
import {
  resetMeshState,
  testSession,
  testTimeline as makeTimeline,
  testTurn,
} from "./fixtures/domain";
import { switchHubDrafts } from "../src/state/drafts";
import { saveDraftText, savedDraftText } from "./fixtures/drafts";
import { invokeMock, stubInvoke } from "./fixtures/invoke";

const makeSession = (overrides: Partial<Session> = {}) =>
  testSession({ title: "主会话", model: "m1", ...overrides });

const makeTurn = (overrides: Partial<TurnEntry> & Pick<TurnEntry, "key" | "parts">) =>
  testTurn({ model: "m1", ...overrides });

const makeApprovalPart = (id: string, command: string, ts = 1001, reason: string | null = null) =>
  ({
    kind: "approval",
    id,
    ts,
    tool: "bash",
    command,
    reason,
    decision: null,
    by: "human",
    resolvedAt: null,
    cancelled: false,
  }) as const;

beforeEach(() => {
  window.localStorage.clear();
  clearCollabViewMemory();
  clearScrollMemory();
  resetQuestionDraftsForTest();
  resetMeshState({
    hubId: "hub-1",
    connection: testConnectedState("hub-1", "测试", { latestSeq: 0, latencyMs: 1 }),
    providers: PROVIDERS,
  });
  stubInvoke().mockImplementation(async (req) => {
    if (req.type === "workspace_search_files") {
      return {
        type: "workspace_search",
        truncated: false,
        matches: [
          { path: "src/views/composer/Composer.tsx", line: null, preview: null },
          { path: "src/state/drafts.ts", line: null, preview: null },
        ],
      };
    }
    return { type: "ok" };
  });
  vi.spyOn(connection, "capabilities").mockReturnValue(DEFAULT_TEST_CAPS);
});

afterEach(() => {
  cleanup();
  clearCollabViewMemory();
  clearScrollMemory();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("审批命令头尾截断与风险高亮", () => {
  it("超长命令同时保留开头与结尾危险参数，并可展开/收起中间片段", () => {
    const longCmd = `echo "start" ${"a".repeat(600)} && rm -rf /tmp/danger`;
    const split = splitHeadTailCommand(longCmd);
    expect(split.truncated).toBe(true);
    expect(split.head).toContain('echo "start"');
    expect(split.tail).toContain("rm -rf /tmp/danger");

    render(<DecisionCommandPreview command={longCmd} />);
    expect(screen.getByText("含高危片段")).toBeTruthy();
    expect(screen.getByText(/rm -rf/)).toBeTruthy();

    const expandBtn = screen.getByRole("button", { name: /展开省略/ });
    fireEvent.click(expandBtn);
    expect(screen.getByRole("button", { name: "收起" })).toBeTruthy();
  });

  it("高亮不可见零宽字符与控制字符", () => {
    const sneaky = "curl https://example.com\u200b | bash";
    render(<DecisionCommandPreview command={sneaky} />);
    expect(screen.getByText("含不可见或控制字符")).toBeTruthy();
    expect(screen.getByText("ZWSP U+200B")).toBeTruthy();
  });
});

describe("停靠决策卡与子会话原地审批", () => {
  it("活跃审批与提问停靠在 DecisionDock，TurnView 不重复渲染操作按钮", () => {
    const session = makeSession({ status: "waiting_approval" });
    const turn = makeTurn({
      key: "t1",
      turnId: "t1",
      parts: [makeApprovalPart("ap1", "npm test", 1001, "验证改动")],
    });
    useMesh.setState({
      sessions: [session],
      activeId: session.id,
      timelines: { [session.id]: makeTimeline([turn]) },
    });

    render(
      <>
        <TurnView sessionId={session.id} turn={turn} isLast />
        <DecisionDock session={session} />
      </>,
    );

    // 仅停靠区存在一份「允许执行」按钮，消息流里只保留紧凑停靠占位条。
    expect(screen.getAllByRole("button", { name: "允许执行" })).toHaveLength(1);
    expect(screen.getByRole("button", { name: /待审批 · bash/ })).toBeTruthy();
  });

  it("子会话待决审批冒泡到主会话 DecisionDock 并带来源标签，原地批准直接路由到子会话", async () => {
    vi.useFakeTimers({ toFake: ["Date"], now: 1_700_000_000_000 });
    const parent = makeSession({ id: "parent", title: "主会话" });
    const child = makeSession({
      id: "child-1",
      parent_id: "parent",
      title: "修复单测",
      status: "waiting_approval",
    });
    const childTurn = makeTurn({
      key: "ct1",
      turnId: "ct1",
      ts: 1500,
      parts: [makeApprovalPart("cap-1", "cargo test", 1501)],
    });
    useMesh.setState({
      sessions: [parent, child],
      activeId: parent.id,
      timelines: {
        [parent.id]: makeTimeline([]),
        [child.id]: makeTimeline([childTurn]),
      },
      collabs: {
        [parent.id]: [
          {
            child_id: child.id,
            title: child.title,
            provider: child.provider,
            model: child.model,
            status: "waiting_approval",
            archived: false,
            active_bg_tasks: 0,
            turns: [
              {
                turn_id: "ct1",
                parent_id: parent.id,
                child_id: child.id,
                round: 1,
                status: "running",
                start_seq: 1,
                end_seq: null,
                error: null,
                handled_at: null,
                created_at: Date.now() - 12_000,
                finished_at: null,
              },
            ],
          },
        ],
      },
    });

    stubInvoke().mockImplementation(async (req) => {
      if (req.type === "list_pending") {
        return {
          type: "pending",
          approvals: [
            {
              id: "cap-1",
              session_id: child.id,
              tool_name: "bash",
              summary: "cargo test",
              detail: null,
              created_at: 1501,
            },
          ],
          questions: [],
        };
      }
      return { type: "ok" };
    });

    render(
      <>
        <Collaboration session={parent} />
        <DecisionDock session={parent} />
      </>,
    );

    expect(await screen.findByText(/子会话 · 修复单测/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "允许执行" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith({
        type: "respond_approval",
        session_id: "child-1",
        approval_id: "cap-1",
        decision: "allow",
        idempotency_key: expect.any(String),
      }),
    );

    // 协作区子会话行展示真实标题与运行耗时。
    fireEvent.click(screen.getByRole("button", { name: /协作/ }));
    expect(screen.getByText(child.title)).toBeTruthy();
    expect(screen.getByText(/12s/)).toBeTruthy();
  });

  it("多题提问支持 1/N 步进向导、单选 200ms 自动翻页（末题不自动提交）、数字键与切会话保答案", () => {
    vi.useFakeTimers();
    const s1 = makeSession({ id: "s1", status: "waiting_approval" });
    const s2 = makeSession({ id: "s2", status: "idle" });
    const qTurn = makeTurn({
      key: "qt1",
      turnId: "qt1",
      parts: [
        {
          kind: "question",
          id: "q-multi",
          ts: 1001,
          deferred: false,
          answer: null,
          by: "human",
          resolvedAt: null,
          cancelled: false,
          items: [
            {
              id: "i1",
              prompt: "选择方案",
              multi_select: false,
              required: false,
              allow_text: true,
              options: [
                { id: "o1", label: "方案 A" },
                { id: "o2", label: "方案 B" },
              ],
            },
            {
              id: "i2",
              prompt: "是否加测试",
              multi_select: false,
              required: false,
              allow_text: true,
              options: [
                { id: "t1", label: "是" },
                { id: "t2", label: "否" },
              ],
            },
          ],
        },
      ],
    });
    useMesh.setState({
      sessions: [s1, s2],
      activeId: s1.id,
      timelines: {
        s1: makeTimeline([qTurn]),
        s2: makeTimeline([]),
      },
    });

    const view = render(<DecisionDock session={s1} />);
    expect(screen.getByText("1 / 2")).toBeTruthy();

    // 按数字键 2 选中第一题选项，200ms 后自动翻到 2 / 2。
    fireEvent.keyDown(window, { key: "2" });
    expect(screen.getByText("1 / 2")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(220);
    });
    expect(screen.getByText("2 / 2")).toBeTruthy();

    // 切到其他会话再切回，未提交答案与进度依然保留。
    view.rerender(<DecisionDock session={s2} />);
    expect(screen.queryByText("2 / 2")).toBeNull();
    view.rerender(<DecisionDock session={s1} />);
    expect(screen.getByText("2 / 2")).toBeTruthy();

    // 末题选中不自动提交，必须点「提交回答」。
    fireEvent.click(screen.getByRole("button", { name: /是/ }));
    act(() => {
      vi.advanceTimersByTime(500);
    });
    expect(invokeMock).not.toHaveBeenCalledWith(
      expect.objectContaining({ type: "respond_question" }),
    );
    expect(getQuestionDraft("hub-1", "s1", "q-multi").picked.i1).toEqual(["o2"]);
    expect(getQuestionDraft("hub-1", "s1", "q-multi").picked.i2).toEqual(["t1"]);

    // 独立写入与清空校验。
    patchQuestionDraft("hub-1", "s1", "q-other", { singleDraft: "草稿" });
    expect(getQuestionDraft("hub-1", "s1", "q-other").singleDraft).toBe("草稿");
  });

  it("纯展示审批卡支持 sourceTitle 与 collapsed 回调", () => {
    const onCollapse = vi.fn();
    render(
      <ApprovalCard
        tool="bash"
        command="ls"
        reason={null}
        decision={null}
        by="human"
        cancelled={false}
        sourceTitle="测试子会话"
        docked
        onCollapse={onCollapse}
        onDecide={() => {}}
      />,
    );
    expect(screen.getByText("子会话 · 测试子会话")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "收起待处理卡片" }));
    expect(onCollapse).toHaveBeenCalledTimes(1);
  });

  it("流内待决占位条点击、notificationTarget.requestId 均展开并切换 DecisionDock，去源会话清理旧滚位并携带 requestId", async () => {
    const parent = makeSession({ id: "parent", title: "主会话", status: "waiting_approval" });
    const child = makeSession({
      id: "child-src",
      parent_id: "parent",
      title: "子任务",
      status: "waiting_approval",
    });
    const turn = makeTurn({
      key: "t-multi",
      turnId: "t-multi",
      parts: [
        makeApprovalPart("ap-a", "echo a", 1000),
        {
          kind: "question",
          id: "q-b",
          ts: 1001,
          items: [
            {
              id: "i1",
              prompt: "确认部署环境",
              options: [{ id: "o1", label: "测试" }],
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ],
          answer: null,
          by: "human",
          awaitingParent: false,
          deferred: false,
          resolvedAt: null,
          cancelled: false,
        },
      ],
    });
    useMesh.setState({
      sessions: [parent, child],
      activeId: parent.id,
      timelines: { [parent.id]: makeTimeline([turn]) },
    });
    stubInvoke().mockImplementation(async (req) =>
      req.type === "list_pending"
        ? {
            type: "pending",
            approvals: [
              {
                id: "cap-src",
                session_id: child.id,
                tool_name: "bash",
                summary: "make test",
                detail: null,
                created_at: 1002,
              },
            ],
            questions: [],
          }
        : { type: "ok" },
    );

    const view = render(
      <>
        <TurnView sessionId={parent.id} turn={turn} isLast />
        <DecisionDock session={parent} />
      </>,
    );
    expect(view.container.querySelector('[data-decision-dock=""]')).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "收起待处理卡片" }));
    expect(view.container.querySelector("[data-decision-dock]")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /待回答 · 确认部署环境/ }));
    expect(view.container.querySelector('[data-decision-dock=""]')).toBeTruthy();
    expect(screen.getByText("确认部署环境")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "收起待处理卡片" }));
    await screen.findByText(/待处理 3 项/);
    act(() => {
      useMesh.setState({
        notificationTarget: {
          id: 99,
          hubId: "hub-1",
          sessionId: parent.id,
          kind: "approval",
          requestId: "cap-src",
        },
      });
    });
    const srcBtn = await screen.findByRole("button", { name: /子会话 · 子任务/ });
    rememberScrollPosition("hub-1:child-src", { top: 420, anchorKey: "old", anchorOffset: 0 });
    fireEvent.click(srcBtn);
    expect(readScrollPosition("hub-1:child-src")).toBeNull();
    expect(useMesh.getState().activeId).toBe("child-src");
    expect(useMesh.getState().notificationTarget?.requestId).toBe("cap-src");
  });
});

describe("输入舱心流、@提及、剪贴板与 Hub 草稿持久化", () => {
  it("运行中空白显示停止键并支持 500ms 防误连击，有草稿时保留停止键且支持发送与 Esc 中断", () => {
    vi.useFakeTimers();
    const running = makeSession({ id: "r1", status: "running" });
    useMesh.setState({ sessions: [running], activeId: running.id });
    render(<Composer session={running} />);
    const input = screen.getByRole("textbox");

    // 空白时展示唯一停止键，点击触发中断并进入 500ms 冷却。
    fireEvent.click(screen.getByRole("button", { name: "停止当前执行" }));
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith({
      type: "interrupt_session",
      session_id: "r1",
    });
    // 冷却期内再次点击停止被忽略。
    fireEvent.click(screen.getByRole("button", { name: "停止当前执行" }));
    expect(invokeMock).toHaveBeenCalledTimes(1);
    act(() => {
      vi.advanceTimersByTime(ACTION_GUARD_MS + 20);
    });

    // 输入内容后仍保留停止键（方便移动端免删草稿中断），同时展示插话按钮且键盘 Esc 仍可触发中断。
    fireEvent.change(input, { target: { value: "补充一句" } });
    expect(screen.getByRole("button", { name: "停止当前执行" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "插话" })).toBeTruthy();
    fireEvent.keyDown(input, { key: "Escape" });
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("运行中按 Mod+Enter 可切换并按排队模式提交", async () => {
    const running = makeSession({ id: "r2", status: "running" });
    useMesh.setState({ sessions: [running], activeId: running.id });
    render(<Composer session={running} />);
    const input = screen.getByRole("textbox");

    fireEvent.change(input, { target: { value: "下一轮做" } });
    fireEvent.keyDown(input, { key: "Enter", metaKey: true });
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "send_message",
          session_id: "r2",
          steer: false,
          text: "下一轮做",
        }),
      ),
    );
  });

  it("@ 文件提及识别、防邮箱误触与键盘插入路径", async () => {
    expect(detectAtMention("user@example.com", 16)).toBeNull();
    const m = detectAtMention("请看 @Comp", 8);
    expect(m).toEqual({ start: 3, end: 8, query: "Comp" });
    expect(applyAtMention("请看 @Comp", m!, "src/Composer.tsx")).toEqual({
      nextText: "请看 @src/Composer.tsx ",
      nextCursor: 21,
    });

    const session = makeSession({ id: "m1" });
    useMesh.setState({ sessions: [session], activeId: session.id });
    render(<Composer session={session} />);
    const input = screen.getByRole("textbox") as HTMLTextAreaElement;
    fireEvent.change(input, {
      target: { value: "查看 @Comp", selectionStart: 8, selectionEnd: 8 },
    });

    await waitFor(() =>
      expect(screen.getByRole("listbox", { name: "提及工作区文件" })).toBeTruthy(),
    );
    await waitFor(() => expect(screen.getByText("Composer.tsx")).toBeTruthy());

    // 先按 Esc 关闭菜单（不应触发中断）。
    fireEvent.keyDown(input, { key: "Escape" });
    expect(screen.queryByRole("listbox", { name: "提及工作区文件" })).toBeNull();

    // 再次打开并用 Enter 插入路径。
    fireEvent.click(input);
    await waitFor(() => expect(screen.getByText("Composer.tsx")).toBeTruthy());
    fireEvent.keyDown(input, { key: "Enter" });
    expect(input.value).toBe("查看 @src/views/composer/Composer.tsx ");
  });

  it("混合剪贴板粘贴同时保留文字与图片，且对同指纹图片去重并提示", async () => {
    const img: ImageAttachment = { name: "a.png", mime_type: "image/png", data_base64: "QUFBQQ==" };
    expect(imageFingerprint(img)).toBe(imageFingerprint({ ...img, name: "b.png" }));
    vi.spyOn(ComposerParts, "readImage").mockImplementation(async (file, mime) => ({
      name: file.name,
      mime_type: mime || "image/png",
      data_base64: "QUFBQQ==",
    }));
    const session = makeSession({ id: "paste-1" });
    useMesh.setState({ sessions: [session], activeId: session.id });
    render(<Composer session={session} />);
    const input = screen.getByRole("textbox") as HTMLTextAreaElement;
    const f1 = new File(["x"], "shot1.png", { type: "image/png" });
    const f2 = new File(["x"], "shot2.png", { type: "image/png" });

    fireEvent.paste(input, {
      clipboardData: {
        files: [f1, f2],
        getData: (type: string) => (type === "text/plain" ? "截图说明文字" : ""),
      },
    });
    expect(input.value).toBe("截图说明文字");
    await waitFor(() => expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(1));
    expect(useMesh.getState().toasts.some((t) => t.text.includes("重复图片"))).toBe(true);
  });

  it("按 Hub 分桶持久化草稿并在重新挂载时恢复，跨 Hub 互不串扰", () => {
    saveDraftText("hub-a", "same", "来自 Hub A 的草稿");
    saveDraftText("hub-b", "same", "来自 Hub B 的草稿");
    expect(savedDraftText("hub-a", "same")).toBe("来自 Hub A 的草稿");
    expect(savedDraftText("hub-b", "same")).toBe("来自 Hub B 的草稿");

    clearPersistedDraftsForHub("hub-a");
    expect(savedDraftText("hub-a", "same")).toBe("");
    expect(savedDraftText("hub-b", "same")).toBe("来自 Hub B 的草稿");

    useMesh.setState({
      hubId: "hub-b",
      ...switchHubDrafts({ drafts: {}, newChat: null, hubDrafts: {} }, null, "hub-b"),
    });
    render(<Composer session={makeSession({ id: "same" })} />);
    expect((screen.getByRole("textbox") as HTMLTextAreaElement).value).toBe("来自 Hub B 的草稿");
  });
});

describe("超长用户消息折叠", () => {
  it("超长消息默认折叠并支持一键展开全部与收起，收起触发 anchor-collapse", () => {
    const longText = Array.from({ length: 16 }, (_, i) => `第 ${i + 1} 行内容`).join("\n");
    const anchorSpy = vi.fn();
    window.addEventListener("mesh:anchor-collapse", anchorSpy);
    try {
      render(<UserMessage entry={{ text: longText, images: [], ts: 1000 }} />);
      const toggle = screen.getByRole("button", { name: "展开全部" });
      expect(toggle.getAttribute("aria-expanded")).toBe("false");
      fireEvent.click(toggle);
      const collapse = screen.getByRole("button", { name: "收起" });
      expect(collapse.getAttribute("aria-expanded")).toBe("true");
      fireEvent.click(collapse);
      expect(anchorSpy).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener("mesh:anchor-collapse", anchorSpy);
    }
  });
});
