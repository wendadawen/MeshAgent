// 短闪断静默宽限窗口回归测试：覆盖横幅屏蔽、重连提示收敛、长断连/多次重试告警，以及闪断瞬间无缝发消息。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { registerHostResume, type HubConnectionState } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, Reply } from "../src/protocol";
import { send } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { RECONNECT_GRACE_MS } from "../src/state/reconnectGrace";
import { useHubStatus } from "../src/state/selectors";
import { useMesh } from "../src/state/store";
import { setDraft } from "../src/state/ui";
import { ConnBanner } from "../src/views/UpdateBanner";
import { Composer } from "../src/views/composer/Composer";
import { createTestBridge, testConnectedState, testHub, testLink } from "./fixtures/bridge";
import { flushMicrotasks } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const HUB = testHub("hub-1", "主力 Mac");
const SESSION = makeSession({
  id: "s1",
  title: "测试会话",
  provider: "codex",
  model: "gpt-5",
});

function StatusProbe() {
  const { meta } = useHubStatus();
  return <span data-testid="hub-meta">{meta}</span>;
}

describe("短闪断静默宽限与无感恢复", () => {
  let stopConn: (() => void) | null = null;

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cleanup();
    vi.useRealTimers();
    useMesh.setState({ toasts: [], drafts: {}, reconnectGrace: null });
  });

  function setup(opts?: {
    onInvoke?: (cmd: Command) => Reply | Promise<Reply> | undefined;
    connectedState?: HubConnectionState;
  }) {
    const sent: Command[] = [];
    const initial =
      opts?.connectedState ??
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 36, latestSeq: 10 });
    const h = createMultiHubHarness({
      hubs: [HUB],
      sessionsByHub: { [HUB.hubId]: [SESSION] },
      providers: PROVIDERS,
      initialStates: { [HUB.hubId]: initial },
      onInvoke: async (_hubId, cmd) => {
        sent.push(cmd);
        const custom = opts?.onInvoke?.(cmd);
        if (custom !== undefined) return await custom;
        if (cmd.type === "send_message") {
          return { type: "message_accepted", queued: false, queue_id: null };
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    const setConn = (next: HubConnectionState) => act(() => h.setState(HUB.hubId, next));
    return { sent, setConn };
  }

  it("宽限期内完成自动重连时：不闪出重连横幅、状态元信息保持稳定且不弹“已重连”提示", async () => {
    vi.useFakeTimers();
    const { setConn } = setup();
    await act(async () => {
      await flushMicrotasks();
    });
    expect(useMesh.getState().connection.state).toBe("connected");

    render(
      <>
        <ConnBanner />
        <StatusProbe />
      </>,
    );
    expect(screen.getByTestId("hub-meta").textContent).toBe("中继 · 36ms");

    // 首次闪断进入 3 秒静默宽限期：不显示重连横幅，状态文案也不跳成“重连第 1 次”。
    setConn({ state: "reconnecting", attempt: 1 });
    expect(screen.queryByText(/正在重连/)).toBeNull();
    expect(screen.getByTestId("hub-meta").textContent).toBe("中继 · 36ms");

    // 1.5 秒内快速恢复：彻底静默，不弹“已重连”轻提示。
    act(() => {
      vi.advanceTimersByTime(1500);
    });
    expect(screen.queryByText(/正在重连/)).toBeNull();

    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 28, latestSeq: 12 }),
    );
    expect(useMesh.getState().reconnectGrace).toBeNull();
    expect(useMesh.getState().toasts.some((t) => t.text.includes("已重连"))).toBe(false);
    expect(screen.getByTestId("hub-meta").textContent).toBe("中继 · 28ms");
  });

  it("宽限期内快速重试（含第 2 次）保持静默；超时未恢复后显式展示最新重试横幅，恢复后弹出“已重连”确认", async () => {
    vi.useFakeTimers();
    const { setConn } = setup();
    await act(async () => {
      await flushMicrotasks();
    });

    render(
      <>
        <ConnBanner />
        <StatusProbe />
      </>,
    );

    // 1. 超过 RECONNECT_GRACE_MS 仍未连上 -> 显式展示横幅与“重连第 1 次”
    setConn({ state: "reconnecting", attempt: 1 });
    expect(screen.queryByText(/重连中/)).toBeNull();
    act(() => {
      vi.advanceTimersByTime(RECONNECT_GRACE_MS);
    });
    expect(screen.getByText(/重连中（1）/)).toBeTruthy();
    expect(screen.getByTestId("hub-meta").textContent).toBe("重连第 1 次");

    // 此时恢复 -> 弹出带补齐计数的“已重连”提示
    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 40, latestSeq: 13 }),
    );
    expect(useMesh.getState().toasts.some((t) => t.text === "已重连，补齐 3 条事件")).toBe(true);

    // 2. 宽限期内快速升级至第 2 次并迅速恢复 -> 保持全程静默，不因 200ms 初始退避抖动闪横幅与提示
    useMesh.setState({ toasts: [] });
    setConn({ state: "reconnecting", attempt: 1 });
    act(() => {
      vi.advanceTimersByTime(300);
    });
    setConn({ state: "reconnecting", attempt: 2 });
    expect(screen.queryByText(/重连中/)).toBeNull();
    expect(screen.getByTestId("hub-meta").textContent).toBe("中继 · 40ms");
    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 32, latestSeq: 13 }),
    );
    expect(useMesh.getState().toasts.some((t) => t.text.includes("已重连"))).toBe(false);

    // 短暂恢复后再次断开，共享原来还剩的 4700ms。
    setConn({ state: "reconnecting", attempt: 2 });
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    setConn({ state: "reconnecting", attempt: 2 });
    expect(screen.queryByText(/重连中/)).toBeNull();
    act(() => {
      vi.advanceTimersByTime(RECONNECT_GRACE_MS - 1301);
    });
    expect(screen.queryByText(/重连中/)).toBeNull();
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.getByText(/重连中（2）/)).toBeTruthy();
    expect(screen.getByTestId("hub-meta").textContent).toBe("重连第 2 次");

    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 29, latestSeq: 13 }),
    );
    expect(useMesh.getState().toasts.some((t) => t.text === "已重连")).toBe(true);
  });

  it("静默闪断瞬间发送按钮保持可点，点击发送会等待重连完成后无缝发出且不报红错", async () => {
    vi.useFakeTimers();
    const { sent, setConn } = setup();
    await act(async () => {
      await flushMicrotasks();
    });
    setDraft(SESSION.id, { text: "闪断瞬间发送", images: [] });

    render(<Composer session={SESSION} />);
    setConn({ state: "reconnecting", attempt: 1 });

    const sendBtn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(sendBtn.disabled).toBe(false);

    fireEvent.click(sendBtn);
    await act(async () => {
      await flushMicrotasks(2);
    });
    // 尚未恢复前不提前打向死连接
    expect(sent.filter((c) => c.type === "send_message")).toHaveLength(0);

    // 400ms 后自动恢复 -> 消息立即无感发出，无任何错误提示
    act(() => {
      vi.advanceTimersByTime(400);
    });
    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 25, latestSeq: 11 }),
    );
    await act(async () => {
      await flushMicrotasks();
    });

    const sends = sent.filter((c) => c.type === "send_message");
    expect(sends).toHaveLength(1);
    expect(sends[0]).toMatchObject({ type: "send_message", text: "闪断瞬间发送" });
    expect(useMesh.getState().toasts.filter((t) => t.tone === "error")).toHaveLength(0);
  });

  it("点击发送 1ms 竞态撞上断线时，携带同一幂等键在静默恢复后自动补发一次", async () => {
    vi.useFakeTimers();
    let firstSend = true;
    let triggerReconnect: (() => void) | null = null;
    const { sent, setConn } = setup({
      onInvoke: (cmd) => {
        if (cmd.type === "send_message" && firstSend) {
          firstSend = false;
          triggerReconnect?.();
          return Promise.reject({ code: "disconnected", detail: "socket closed" });
        }
        return undefined;
      },
    });
    triggerReconnect = () => setConn({ state: "reconnecting", attempt: 1 });
    await act(async () => {
      await flushMicrotasks();
    });

    const draft = { text: "竞态补发", images: [] };
    setDraft(SESSION.id, draft);
    const pending = send(SESSION.id, draft.text, draft.images, false, draft);
    await act(async () => {
      await flushMicrotasks(4);
    });

    // 恢复连接后自动以相同 idempotency_key 补发成功
    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 30, latestSeq: 11 }),
    );
    const ok = await pending;
    expect(ok).toBe(true);

    const sends = sent.filter(
      (c): c is Extract<Command, { type: "send_message" }> => c.type === "send_message",
    );
    expect(sends).toHaveLength(2);
    expect(sends[0]?.idempotency_key).toBeTruthy();
    expect(sends[1]?.idempotency_key).toBe(sends[0]?.idempotency_key);
    expect(useMesh.getState().toasts.filter((t) => t.tone === "error")).toHaveLength(0);
  });

  it("静默等待期间真正断连时无损回填草稿；同机 Hub 停服立即显式提示“已停止”", async () => {
    vi.useFakeTimers();
    const { setConn } = setup();
    await act(async () => {
      await flushMicrotasks();
    });

    // 1. 闪断期间点发送，随后转入真正 disconnected -> 立刻中止等待、无损回填草稿，连接类错误由横幅承载不叠红框
    const draft = { text: "不能丢失的消息", images: [] };
    setDraft(SESSION.id, draft);
    setConn({ state: "reconnecting", attempt: 1 });
    const pending = send(SESSION.id, draft.text, draft.images, false, draft);
    await act(async () => {
      await flushMicrotasks(2);
    });
    setConn({ state: "disconnected", reason: { code: "transport", detail: "network lost" } });
    expect(await pending).toBe(false);
    expect(useMesh.getState().drafts[SESSION.id]?.text).toBe("不能丢失的消息");
    expect(useMesh.getState().reconnectGrace).toBeNull();
    expect(useMesh.getState().toasts.filter((t) => t.tone === "error")).toHaveLength(0);

    // 2. 同机 Hub 停服时即使刚进入 attempt=1 也绝不隐藏“已停止”提示
    const localHub = testHub("hub-local", "本机 Mac", { lanUrls: ["ws://127.0.0.1:4132/ws"] });
    useMesh.setState({
      hubs: [localHub],
      hubId: localHub.hubId,
      hubName: localHub.name,
      localHub: { nodeId: "hub-local", supported: true, running: false, pairingCode: null },
      connection: { state: "reconnecting", attempt: 1 },
      reconnectGrace: { via: "lan", meta: "局域网 · 4ms" },
    });
    render(
      <>
        <ConnBanner />
        <StatusProbe />
      </>,
    );
    expect(screen.getByText("Hub 服务已停止")).toBeTruthy();
    expect(screen.getByTestId("hub-meta").textContent).toBe("已停止");
  });

  it("真实 Rust 时序：RPC 拒绝早于 state_changed(reconnecting) 到达 JS 时仍能等待并幂等补发", async () => {
    vi.useFakeTimers();
    let firstSend = true;
    let scheduleReconnect: (() => void) | null = null;
    const { sent, setConn } = setup({
      onInvoke: (cmd) => {
        if (cmd.type === "send_message" && firstSend) {
          firstSend = false;
          // 模拟真实 Rust 顺序：先 reject 在途 RPC，20ms 后事件通道才送达 reconnecting。
          scheduleReconnect?.();
          return Promise.reject({ code: "disconnected", detail: "socket lost" });
        }
        return undefined;
      },
    });
    scheduleReconnect = () => {
      window.setTimeout(() => setConn({ state: "reconnecting", attempt: 1 }), 20);
    };
    await act(async () => {
      await flushMicrotasks();
    });

    const draft = { text: "真时序竞态消息", images: [] };
    setDraft(SESSION.id, draft);
    const pending = send(SESSION.id, draft.text, draft.images, false, draft);
    await act(async () => {
      await flushMicrotasks(4);
    });
    expect(useMesh.getState().connection.state).toBe("connected");

    // 20ms 后 state_changed(reconnecting) 到达，再过 200ms 恢复 connected -> 自动补发成功。
    act(() => {
      vi.advanceTimersByTime(25);
    });
    expect(useMesh.getState().connection.state).toBe("reconnecting");
    act(() => {
      vi.advanceTimersByTime(200);
    });
    setConn(
      testConnectedState(HUB.hubId, HUB.name, { via: "relay", latencyMs: 22, latestSeq: 11 }),
    );
    expect(await pending).toBe(true);

    const sends = sent.filter(
      (c): c is Extract<Command, { type: "send_message" }> => c.type === "send_message",
    );
    expect(sends).toHaveLength(2);
    expect(sends[1]?.idempotency_key).toBe(sends[0]?.idempotency_key);
  });

  it("静默宽限期内保留 currentLink/links/mcps 防设置页闪退，重连仍重拉校验；宽限到期即清空", async () => {
    vi.useFakeTimers();
    const selfLink = testLink("l-self", "测试手机");
    const { sent, setConn } = setup({
      connectedState: testConnectedState(HUB.hubId, HUB.name, {
        via: "relay",
        latencyMs: 30,
        latestSeq: 10,
        link: selfLink,
      }),
      onInvoke: (cmd) => {
        if (cmd.type === "list_links") return { type: "links", links: [selfLink] };
        if (cmd.type === "list_external_mcps") {
          return {
            type: "external_mcps",
            servers: [{ name: "docs", command: "npx", args: [], env: [] }],
          };
        }
        return undefined;
      },
    });
    await act(async () => {
      await flushMicrotasks();
    });
    expect(useMesh.getState().currentLink?.id).toBe("l-self");
    expect(useMesh.getState().externalMcps).toHaveLength(1);
    const linksBefore = sent.filter((c) => c.type === "list_links").length;

    // 1. 闪断进入静默宽限 -> 界面身份与列表不被清空
    setConn({ state: "reconnecting", attempt: 1 });
    expect(useMesh.getState().currentLink?.id).toBe("l-self");
    expect(useMesh.getState().links).toHaveLength(1);
    expect(useMesh.getState().externalMcps).toHaveLength(1);

    // 宽限期内恢复 -> 重新触发 list_links 校验权限
    setConn(
      testConnectedState(HUB.hubId, HUB.name, {
        via: "relay",
        latencyMs: 25,
        latestSeq: 11,
        link: selfLink,
      }),
    );
    await act(async () => {
      await flushMicrotasks();
    });
    expect(sent.filter((c) => c.type === "list_links").length).toBeGreaterThan(linksBefore);

    // 2. 再次闪断但超时未恢复 -> 满 RECONNECT_GRACE_MS 后立刻清空身份
    setConn({ state: "reconnecting", attempt: 1 });
    expect(useMesh.getState().currentLink?.id).toBe("l-self");
    act(() => {
      vi.advanceTimersByTime(RECONNECT_GRACE_MS);
    });
    expect(useMesh.getState().reconnectGrace).toBeNull();
    expect(useMesh.getState().currentLink).toBeNull();
    expect(useMesh.getState().links).toEqual([]);
    expect(useMesh.getState().externalMcps).toEqual([]);
  });

  it("connecting 态切网唤醒可触发重拨；nativeWoke 去重不重复 connect；registerHostResume 300ms 尾缘补调不吞真实切网", async () => {
    vi.useFakeTimers();
    const holder: { resume: ((info?: { nativeWoke?: boolean }) => void) | null } = {
      resume: null,
    };
    const connects: string[] = [];
    const { bridge } = createTestBridge({
      listHubs: async () => [HUB],
      connect: async (hubId) => {
        connects.push(hubId);
      },
      getHubState: async () => ({ state: "connecting" }),
      onHostResume: (handler) => {
        holder.resume = handler;
        return () => {
          holder.resume = null;
        };
      },
    });
    stopConn = startConnection(bridge);
    await act(async () => {
      await flushMicrotasks();
    });
    expect(useMesh.getState().connection.state).toBe("connecting");
    const before = connects.length;
    holder.resume?.({ nativeWoke: true });
    expect(connects.length).toBe(before);
    holder.resume?.();
    expect(connects.length).toBe(before + 1);

    // registerHostResume 前缘立发 + 窗口内新事件尾缘补调（混入非 nativeWoke 必须取消去重）
    const calls: Array<boolean> = [];
    const off = registerHostResume((info) => {
      calls.push(Boolean(info?.nativeWoke));
    });
    try {
      vi.advanceTimersByTime(500);
      window.dispatchEvent(new CustomEvent("mesh-host-resume", { detail: { nativeWoke: true } }));
      expect(calls).toEqual([true]);
      vi.advanceTimersByTime(120);
      window.dispatchEvent(new Event("mesh-host-resume"));
      expect(calls).toEqual([true]);
      vi.advanceTimersByTime(200);
      expect(calls).toEqual([true, false]);
      // 已执行完整非原生恢复后的 300ms 窗口内连发重复前台事件不再补调第二次 connect
      vi.advanceTimersByTime(50);
      window.dispatchEvent(new Event("mesh-host-resume"));
      vi.advanceTimersByTime(300);
      expect(calls).toEqual([true, false]);
    } finally {
      off();
    }
  });

  it("热切链 connGen 递增自动清错、递增 sessionLoadGen 并同步最新 lanUrls", async () => {
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB],
      getHubState: async () =>
        testConnectedState(HUB.hubId, HUB.name, { via: "relay", connGen: 1, latestSeq: 10 }),
    });
    stopConn = startConnection(bridge);
    await act(async () => {
      await flushMicrotasks();
    });
    useMesh.setState({ sessionLoadErrors: { s1: "disconnected" } });
    const prevGen = useMesh.getState().sessionLoadGen;
    act(() => {
      emit({
        kind: "state_changed",
        hubId: HUB.hubId,
        connection: {
          ...testConnectedState(HUB.hubId, HUB.name, { via: "lan", connGen: 2, latestSeq: 10 }),
          lanUrls: ["ws://192.168.10.2:39771/ws"],
        },
      });
    });
    const st = useMesh.getState();
    expect(st.sessionLoadErrors).toEqual({});
    expect(st.sessionLoadGen).toBe(prevGen + 1);
    expect(st.hubs.find((h) => h.hubId === HUB.hubId)?.lanUrls).toEqual([
      "ws://192.168.10.2:39771/ws",
    ]);
  });
});
