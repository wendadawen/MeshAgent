// 移动端切后台再切回前台防白屏专项回归：覆盖虚拟窗口越界夹紧、waiting_approval 原地保旧、重连清挂起槽与前台恢复补拉。

import { createRef } from "react";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, Event, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { ensureLoaded } from "../src/state/sessionLoad";
import { loadingBuffers, restoreSessionList, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { ChatView } from "../src/views/chat/ChatView";
import { Flow } from "../src/views/chat/Flow";
import { computeChatWindow } from "../src/views/chat/chatWindow";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testDetail, testEnvelope } from "./fixtures/domain";

const HUB_A = testHub("hub-a", "Hub A");
let stopConn: (() => void) | null = null;
const hiddenDescriptor = Object.getOwnPropertyDescriptor(document, "hidden");

function setDocumentHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
}

function restoreDocumentHidden() {
  if (hiddenDescriptor) Object.defineProperty(document, "hidden", hiddenDescriptor);
  else delete (document as { hidden?: boolean }).hidden;
}

const env = (seq: number, sid: string, event: Event) => testEnvelope(seq, sid, event, seq * 1000);

afterEach(() => {
  stopConn?.();
  stopConn = null;
  cleanup();
  restoreDocumentHidden();
  loadingBuffers.clear();
  resetMeshState();
  vi.restoreAllMocks();
});

describe("切后台恢复防白屏回归", () => {
  it("computeChatWindow 在时间线缩短导致旧 scrollTop 越界时自动夹紧，不留整屏空白垫片", () => {
    const events = Array.from({ length: 30 }, (_, i) =>
      env(i + 1, "s1", { type: "user_message", text: `消息 ${i + 1}`, images: [] }),
    );
    const tl = foldEvents(events, EMPTY_TIMELINE);
    const heights = new Map(tl.entries.map((e) => [e.key, 120]));
    // 总高 3600px，但沿用了重载前长历史残留的 scrollTop=18000px
    const range = computeChatWindow(tl.entries, heights, 18_000, 700, false, null, {
      narrow: true,
    });
    expect(range.end).toBe(tl.entries.length - 1);
    // 窗口必须覆盖夹紧后的真实底部视口，而不是只剩末尾 1 条把视口全留给 topPx 空白垫片
    expect(range.end - range.start).toBeGreaterThanOrEqual(8);
    expect(range.topPx).toBeLessThan(3600 - 700);
  });

  it("restoreSessionList 对已渲染的 waiting_approval 会话保留旧画面仅标未加载，Flow 未就绪时展示加载提示而非纯白屏", () => {
    const s1 = makeSession({ id: "s1", title: "审批中", provider: "codex", model: "gpt-5" });
    const tl = {
      ...foldEvents([env(1, "s1", { type: "user_message", text: "已有对话内容", images: [] })]),
      loaded: true,
    };
    useMesh.setState({
      hubId: "hub-a",
      sessions: [s1],
      activeId: "s1",
      timelines: { s1: tl },
    });

    restoreSessionList([{ ...s1, status: "waiting_approval", updated_at: s1.updated_at + 1000 }]);
    const after = useMesh.getState().timelines.s1;
    expect(after).toBeDefined();
    expect(after?.loaded).toBe(false);
    expect(after?.entries).toHaveLength(1);

    render(
      <Flow
        session={s1}
        entries={[]}
        loaded={false}
        loadingMore={false}
        range={{ start: 0, end: -1, topPx: 0, bottomPx: 0 }}
        topSpacerRef={createRef<HTMLDivElement>()}
        bottomSpacerRef={createRef<HTMLDivElement>()}
      />,
    );
    expect(screen.getByRole("status").textContent).toContain("正在加载会话");
  });

  it("后台冻结期不盲发 get_session；重连清空旧挂起槽且切回前台立刻清错恢复加载", async () => {
    const s1 = makeSession({ id: "s1", title: "恢复测试", provider: "codex", model: "gpt-5" });
    const staleReq = deferred<Reply>();
    let getCount = 0;
    let connState: HubConnectionState = testConnectedState("hub-a", "Hub A");
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      connect: async () => {
        connState = testConnectedState("hub-a", "Hub A");
        emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
      },
      getHubState: async () => connState,
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "get_session" && cmd.session_id === "s1") {
          getCount += 1;
          if (getCount === 1) return staleReq.promise;
          return testDetail(s1, [
            env(2, "s1", { type: "user_message", text: "前台恢复成功", images: [] }),
          ]);
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1], providers: PROVIDERS });
      },
    });

    setDocumentHidden(true);
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    // 后台隐藏态不会触发无谓的 get_session
    expect(getCount).toBe(0);

    // 模拟切网前已有挂起中的旧 get_session，随后经历断线重连
    const hungLoad = ensureLoaded("s1");
    await waitFor(() => expect(getCount).toBe(1));
    expect(loadingBuffers.has("s1")).toBe(true);

    setDocumentHidden(false);
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
      connState = { state: "reconnecting", attempt: 1 };
      emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
      connState = testConnectedState("hub-a", "Hub A");
      emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
    });

    // 重连应立即清理旧挂起槽并发起第 2 次新鲜加载，成功渲染会话内容
    await waitFor(() => expect(getCount).toBe(2));
    await screen.findByText("前台恢复成功");

    // 即使旧套接字随后晚到报错，也不得反咬新连接的 sessionLoadErrors
    await act(async () => {
      staleReq.reject({ code: "disconnected", detail: "旧连接已关闭" });
      await hungLoad;
    });
    expect(useMesh.getState().sessionLoadErrors.s1).toBeUndefined();
    expect(useMesh.getState().timelines.s1?.loaded).toBe(true);
  });
});
