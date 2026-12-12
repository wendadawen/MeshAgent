// 用真实时间线和视图验证单次查阅；只在 Hub 指令边界替换回包。
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { HistoryApprovalCard } from "../src/components/DecisionCards";
import type { ApprovalRequest, EventEnvelope, Reply } from "../src/protocol";
import { decide, decideHistory, ensureLoaded } from "../src/state/actions";
import * as connection from "../src/state/connection";
import { ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { ChatView } from "../src/views/chat/ChatView";
import { Flow } from "../src/views/chat/Flow";
import { InboxMenu } from "../src/views/sidebar/SidebarMenus";

const receiver = makeSession({
  id: "self",
  title: "当前会话",
  provider: "codex",
  model: "test",
  status: "waiting_approval",
});
const a = { ...receiver, id: "a-12345678", title: "同名", status: "idle" as const };
const b = { ...a, id: "b-12345678" };
const archived = { ...a, id: "archived", archived: true };
const sessions = [receiver, a, b, archived];
const admin = { id: "phone", name: "手机", level: "admin" as const, paired_at: 0, last_seen_at: 0 };
const request: ApprovalRequest = {
  id: "approval",
  session_id: receiver.id,
  created_at: 100,
  history: true,
  tool_name: "未指定工具",
  summary: "请求查阅",
  detail: '<img src="x"> [允许](https://example.org) **自动批准**',
  awaiting_parent: false,
};
const ordinary: ApprovalRequest = {
  ...request,
  history: undefined,
  tool_name: "mesh_history_read",
  summary: "普通工具",
  detail: null,
};
function requested(req = request, seq = 1): EventEnvelope {
  return {
    seq,
    ts: 100,
    session_id: receiver.id,
    event: { type: "approval_requested", request: req },
  };
}
function resolved(source?: string): EventEnvelope {
  return {
    seq: 3,
    ts: 200,
    session_id: receiver.id,
    event: {
      type: "approval_resolved",
      approval_id: request.id,
      decision: source ? "allow" : "deny",
      resolved_by: "human",
      history_source_id: source,
    },
  };
}
function detail(pending: ApprovalRequest[], events: EventEnvelope[] = []): Reply {
  return {
    type: "session_detail",
    session: receiver,
    events,
    pending_approvals: pending,
    pending_questions: [],
    has_more: false,
    queue: [],
  };
}
function push(...events: EventEnvelope[]) {
  act(() => {
    ingest(events);
  });
}
const select = () => screen.getByRole<HTMLSelectElement>("combobox", { name: "来源会话" });
const grant = () => screen.getByRole<HTMLButtonElement>("button", { name: "仅允许本次查阅" });
const deny = () => screen.getByRole<HTMLButtonElement>("button", { name: "拒绝" });
const choose = (id: string) => fireEvent.change(select(), { target: { value: id } });

beforeEach(() => {
  useMesh.setState({
    hubId: "hub",
    activeId: receiver.id,
    currentLink: admin,
    sessions,
    mode: "chat",
    narrowView: "chat",
    connection: {
      state: "connected",
      via: "lan",
      latencyMs: 2,
      latestSeq: 0,
      server: {
        node_id: "hub",
        name: "Hub",
        version: "1",
        platform: "macos",
        data_dir: "",
        log_path: "",
      },
    },
    timelines: { [receiver.id]: { ...EMPTY_TIMELINE, loaded: true } },
    lastSeq: 0,
    pendingVersion: 0,
  });
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useMesh.setState(useMesh.getInitialState(), true);
});

describe("单次查阅授权", () => {
  it("全自动会话收到 Hub 标记：纯文本理由、无默认来源，同名会话能区分，只发送选定的 ID", () => {
    const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
    const { container } = render(<Flow session={receiver} />);
    push(requested());
    expect(screen.getByText("单次查阅会话记录")).toBeTruthy();
    expect(container.textContent).toContain("只读");
    expect(container.textContent).toContain("确认时已保存的对话正文");
    expect(container.textContent).toContain("不含思考、附件、工具记录或后续消息");
    expect(container.textContent).toContain(request.detail);
    expect(container.querySelector("img, a, strong")).toBeNull();
    expect(screen.queryByText("允许执行")).toBeNull();
    expect(select().value).toBe("");
    expect(Array.from(select().options, (o) => o.value)).toEqual(["", a.id, b.id]);
    expect(select().options[1]?.text).not.toBe(select().options[2]?.text);
    expect(grant().disabled).toBe(true);
    fireEvent.click(grant());
    choose(b.id);
    expect(grant().disabled).toBe(false);
    expect(invoke).not.toHaveBeenCalled();
    fireEvent.click(grant());
    fireEvent.click(deny());
    expect(invoke.mock.calls).toEqual([
      [
        {
          type: "grant_history",
          session_id: receiver.id,
          approval_id: request.id,
          source_session_id: b.id,
        },
      ],
    ]);
    expect(screen.queryByText("已授权")).toBeNull();
    // 以 Hub 终态为准，不把本地选择当成最终来源。
    push(resolved(a.id));
    expect(screen.getByText("已授权")).toBeTruthy();
    expect(screen.getByText(`只读来源：同名 · ${a.id}`)).toBeTruthy();
    expect(screen.queryByRole("combobox")).toBeNull();
  });

  it("无其他会话仍能拒绝，拒绝不需要先选源", () => {
    const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
    useMesh.setState({ sessions: [receiver, archived] });
    render(<Flow session={receiver} />);
    push(requested());
    expect(select().disabled).toBe(true);
    expect(grant().disabled).toBe(true);
    fireEvent.click(deny());
    expect(invoke.mock.calls).toEqual([
      [
        {
          type: "respond_approval",
          session_id: receiver.id,
          approval_id: request.id,
          decision: "deny",
        },
      ],
    ]);
    push(resolved());
    expect(screen.getByText("已拒绝")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "拒绝" })).toBeNull();
  });

  it("来源归档、移除或切换会话 / Hub 不沿用旧选择，非管理员与掉线时禁止决定", () => {
    const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
    render(<Flow session={receiver} />);
    push(requested());
    for (const change of [
      { sessions: [receiver, { ...a, archived: true }, b] },
      { sessions: [receiver, b] },
      { activeId: b.id },
      { hubId: "other" },
      { currentLink: { ...admin, level: "write" as const } },
      { currentLink: null },
      { connection: { state: "reconnecting" as const, attempt: 1 } },
    ]) {
      const before = useMesh.getState();
      choose(a.id);
      act(() => useMesh.setState(change));
      expect(select().value).toBe("");
      expect(grant().disabled).toBe(true);
      if ("currentLink" in change || "connection" in change || "activeId" in change) {
        expect(select().disabled).toBe(true);
        expect(deny().disabled).toBe(true);
        fireEvent.click(deny());
      }
      act(() => useMesh.setState(before));
      expect(select().value).toBe("");
      expect(grant().disabled).toBe(true);
    }
    expect(invoke).not.toHaveBeenCalled();
  });

  it("提交瞬间复核权限、来源和在途卡片，普通允许不能穿透", async () => {
    const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
    push(requested());
    const turn = useMesh.getState().timelines[receiver.id]?.entries[0];
    const part = turn?.kind === "turn" ? turn.parts[0] : null;
    if (part?.kind !== "approval") throw new Error("应有待审批卡片");
    await decide(receiver.id, request.id, "allow");
    for (const id of ["", receiver.id, archived.id, "gone"]) {
      expect(await decideHistory("hub", receiver.id, part, id)).toBe(false);
    }
    expect(await decideHistory("old", receiver.id, part, a.id)).toBe(false);
    useMesh.setState({ currentLink: { ...admin, level: "write" } });
    expect(await decideHistory("hub", receiver.id, part, null)).toBe(false);
    expect(await decideHistory("hub", receiver.id, part, a.id)).toBe(false);
    useMesh.setState({ currentLink: admin });
    push(resolved());
    expect(await decideHistory("hub", receiver.id, part, a.id)).toBe(false);
    expect(invoke).not.toHaveBeenCalled();
  });

  it("拒绝失败可重试，授权失败不回退普通允许", async () => {
    const invoke = vi
      .spyOn(connection, "invoke")
      .mockRejectedValue({ code: "not_found", detail: "来源已失效" });
    render(<Flow session={receiver} />);
    push(requested());
    choose(a.id);
    fireEvent.click(grant());
    await waitFor(() => expect(deny().disabled).toBe(false));
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);
    fireEvent.click(deny());
    await waitFor(() => expect(deny().disabled).toBe(false));
    expect(invoke.mock.calls.map(([cmd]) => cmd.type)).toEqual([
      "grant_history",
      "respond_approval",
    ]);
    expect(invoke.mock.calls[1]?.[0]).toMatchObject({ decision: "deny" });
  });

  it.each([false, undefined])("工具名相同但 history=%s 时仍走普通审批", (history) => {
    const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
    render(<Flow session={receiver} />);
    push(requested({ ...ordinary, history }));
    expect(screen.queryByRole("combobox")).toBeNull();
    fireEvent.click(screen.getByText("允许执行"));
    expect(invoke.mock.calls).toEqual([
      [
        {
          type: "respond_approval",
          session_id: receiver.id,
          approval_id: request.id,
          decision: "allow",
        },
      ],
    ]);
  });

  it("重连详情覆盖旧事件的标记，重复补帧仍只有一张专用卡片", async () => {
    useMesh.setState({ timelines: {} });
    vi.spyOn(connection, "invoke").mockResolvedValue(detail([request], [requested(ordinary)]));
    const loading = ensureLoaded(receiver.id);
    push(requested(ordinary, 2));
    await loading;
    render(<Flow session={receiver} />);
    expect(screen.getByText(request.detail ?? "")).toBeTruthy();
    expect(select().value).toBe("");
    expect(screen.queryByText("允许执行")).toBeNull();
  });

  it("同一请求补到标记后改用专用卡片，回合取消后不能再操作", () => {
    render(<Flow session={receiver} />);
    push(requested(ordinary));
    expect(screen.getByText("允许执行")).toBeTruthy();
    push(requested(request, 2));
    expect(screen.queryByText("允许执行")).toBeNull();
    choose(a.id);
    push({
      seq: 3,
      ts: 200,
      session_id: receiver.id,
      event: { type: "turn_started", turn_id: "next", kind: "chat" },
    });
    expect(screen.getByText("已取消")).toBeTruthy();
    expect(screen.queryByRole("combobox")).toBeNull();
    expect(screen.queryByText("仅允许本次查阅")).toBeNull();
    expect(screen.queryByText("拒绝")).toBeNull();
  });

  it("只收到终态，翻页补到请求后仍能显示已删除的来源 ID", () => {
    const timeline = prependOlderEvents([requested()], false, foldEvents([resolved("gone")]));
    useMesh.setState({ timelines: { [receiver.id]: timeline } });
    render(<Flow session={receiver} />);
    expect(screen.getByText("只读来源：gone")).toBeTruthy();
    expect(screen.queryByRole("combobox")).toBeNull();
  });

  it("待处理入口不提供查阅快捷允许；普通审批仍可快捷允许", async () => {
    const invoke = vi
      .spyOn(connection, "invoke")
      .mockResolvedValue(detail([request, { ...ordinary, id: "normal" }]));
    useMesh.setState({ activeId: b.id, narrowView: "list" });
    render(<InboxMenu />);
    fireEvent.click(await screen.findByText("待处理"));
    fireEvent.click(screen.getByRole("button", { name: "允许" }));
    expect(invoke).toHaveBeenLastCalledWith({
      type: "respond_approval",
      session_id: receiver.id,
      approval_id: "normal",
      decision: "allow",
    });
    fireEvent.click(screen.getByRole("button", { name: "查看请求" }));
    expect(useMesh.getState().activeId).toBe(receiver.id);
    expect(useMesh.getState().narrowView).toBe("chat");
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it.each([
    { device: "手机", narrow: true },
    { device: "Mac", narrow: false },
  ])("$device 重连校准缓存：从待审批快照恢复查阅，离线处理后撤下控件", async ({ narrow }) => {
    const bridge = createMockBridge();
    const original = bridge.invoke.bind(bridge);
    let phase = "running";
    vi.spyOn(bridge, "invoke").mockImplementation(async (hub, cmd) => {
      if (cmd.type === "list_sessions")
        return {
          type: "sessions",
          sessions: [phase === "pending" ? receiver : { ...receiver, status: "running" }, a, b],
        };
      if (cmd.type === "get_session") {
        if (phase === "resolved") return detail([], [requested(), resolved(b.id)]);
        return detail(phase === "pending" ? [request] : []);
      }
      return original(hub, cmd);
    });
    useMesh.setState({ hubId: null, currentLink: null, timelines: {}, sessions: [] });
    const stop = connection.startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().currentLink?.level).toBe("admin"));
      render(<ChatView narrow={narrow} collapsed={false} onExpand={() => {}} />);
      await waitFor(() => expect(useMesh.getState().timelines[receiver.id]?.loaded).toBe(true));
      await act(() => bridge.disconnect("mock-hub"));
      phase = "pending";
      await act(() => bridge.connect("mock-hub"));
      await waitFor(() => expect(select().disabled).toBe(false));
      expect(select().value).toBe("");
      choose(a.id);
      expect(grant().disabled).toBe(false);
      await act(() => bridge.disconnect("mock-hub"));
      expect(deny().disabled).toBe(true);
      phase = "resolved";
      await act(() => bridge.connect("mock-hub"));
      expect(await screen.findByText(`只读来源：同名 · ${b.id}`)).toBeTruthy();
      expect(screen.queryByText("仅允许本次查阅")).toBeNull();
    } finally {
      stop();
    }
  });

  it("同位置切换会话、Hub 节点或更新审批理由时，不带入旧选择", () => {
    const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
    const other = { ...receiver, id: "other-self", title: "另一会话" };
    const otherReq: ApprovalRequest = { ...request, session_id: other.id, detail: "另一会话理由" };
    useMesh.setState({
      sessions: [receiver, other, a, b],
      timelines: {
        [receiver.id]: { ...EMPTY_TIMELINE, loaded: true },
        [other.id]: { ...EMPTY_TIMELINE, loaded: true },
      },
    });
    const view = render(<Flow session={receiver} />);
    push(requested());
    choose(a.id);
    expect(select().value).toBe(a.id);

    // 同位置更新同 ID 审批卡理由，不能沿用旧理由下选中的来源。
    push(requested({ ...request, detail: "新的敏感查阅理由" }, 2));
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);

    // 同 Hub ID 下底层服务端节点变化，也必须清空旧选择。
    choose(a.id);
    act(() => {
      const cur = useMesh.getState().connection;
      if (cur.state === "connected") {
        useMesh.setState({
          connection: { ...cur, server: { ...cur.server, node_id: "hub-node-2" } },
        });
      }
    });
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);

    // 同位置切换会话，即便新会话在相同位置有相同审批 ID 与相同候选来源，也不能带入旧选择。
    choose(a.id);
    act(() => {
      useMesh.setState({ activeId: other.id });
    });
    push({
      seq: 3,
      ts: 120,
      session_id: other.id,
      event: { type: "approval_requested", request: otherReq },
    });
    view.rerender(<Flow session={other} />);
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);
    expect(invoke).not.toHaveBeenCalled();
  });

  it("展示卡同位置复用防错批：空来源不默认放行，切换/失活清选择，连点与异常不穿透不锁死", async () => {
    const sources = [
      { value: "", label: "异常空项", description: "空" },
      { value: a.id, label: "a · 会话 A", description: "会话 A · /p1 · a" },
      { value: b.id, label: "b · 会话 B", description: "会话 B · /p2 · b" },
    ];
    let resolveFirst!: (ok: boolean) => void;
    const onRespond = vi
      .fn<(id: string | null) => Promise<boolean>>()
      .mockImplementationOnce(() => new Promise<boolean>((r) => (resolveFirst = r)))
      .mockRejectedValueOnce(new Error("网络中断"))
      .mockResolvedValueOnce(true);

    const view = render(
      <HistoryApprovalCard
        scopeKey="hub1:s1:a1"
        reason="理由一"
        decision={null}
        cancelled={false}
        blocked={null}
        sources={sources}
        onRespond={onRespond}
      />,
    );
    // 空值来源被过滤，无默认选中且不能直接授权。
    expect(Array.from(select().options, (o) => o.value)).toEqual(["", a.id, b.id]);
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);
    expect(screen.queryByText("允许执行")).toBeNull();

    // 同位置切换 scopeKey / 理由 / 来源描述变化 / 失活再恢复，均清掉旧选择。
    choose(a.id);
    view.rerender(
      <HistoryApprovalCard
        scopeKey="hub2:s1:a1"
        reason="理由一"
        decision={null}
        cancelled={false}
        blocked={null}
        sources={sources}
        onRespond={onRespond}
      />,
    );
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);

    choose(a.id);
    view.rerender(
      <HistoryApprovalCard
        scopeKey="hub2:s1:a1"
        reason="理由一"
        decision={null}
        cancelled={false}
        blocked={null}
        sources={[sources[2]!]}
        onRespond={onRespond}
      />,
    );
    expect(select().value).toBe("");
    view.rerender(
      <HistoryApprovalCard
        scopeKey="hub2:s1:a1"
        reason="理由一"
        decision={null}
        cancelled={false}
        blocked={null}
        sources={sources}
        onRespond={onRespond}
      />,
    );
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);

    choose(a.id);
    view.rerender(
      <HistoryApprovalCard
        scopeKey="hub2:s1:a1"
        reason="理由一"
        decision={null}
        cancelled={false}
        blocked={null}
        sources={[
          { value: a.id, label: "a · 已被替身替换", description: "新标题 · /p9 · a" },
          { value: b.id, label: "b · 会话 B", description: "会话 B · /p2 · b" },
        ]}
        onRespond={onRespond}
      />,
    );
    expect(select().value).toBe("");

    // 同一渲染帧内同步连点授权与拒绝，只发送一次；在途切卡后旧回包不污染新卡。
    choose(b.id);
    act(() => {
      fireEvent.click(grant());
      fireEvent.click(deny());
    });
    expect(onRespond).toHaveBeenCalledTimes(1);
    expect(onRespond).toHaveBeenLastCalledWith(b.id);

    view.rerender(
      <HistoryApprovalCard
        scopeKey="hub2:s1:a2"
        reason="理由二"
        decision={null}
        cancelled={false}
        blocked={null}
        sources={sources}
        onRespond={onRespond}
      />,
    );
    choose(a.id);
    await act(async () => {
      resolveFirst(false);
    });
    expect(select().value).toBe(a.id);
    expect(grant().disabled).toBe(false);

    // onRespond 抛出异常后清空选择并恢复可拒绝，绝不永久锁死。
    fireEvent.click(grant());
    await waitFor(() => expect(deny().disabled).toBe(false));
    expect(select().value).toBe("");
    expect(grant().disabled).toBe(true);
    fireEvent.click(deny());
    expect(onRespond).toHaveBeenLastCalledWith(null);
  });
});
