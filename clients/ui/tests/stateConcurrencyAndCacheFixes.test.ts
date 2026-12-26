// 状态层并发与回滚回归测试：覆盖 downloads / collabRefresh / rpc / triage / sessionOps / sessionRead / modelSwitch / actions。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge as Bridge, HubEntry as Entry } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import type { Command, Reply as ProtocolReply } from "../src/protocol";
import { selectSession, switchSessionAgent } from "../src/state/actions";
import { clearCollabRefreshes, refreshCollabIfDirty } from "../src/state/collabRefresh";
import { downloadWorkspaceFile } from "../src/state/downloads";
import { clearAllPendingModels, setModel } from "../src/state/modelSwitch";
import {
  bumpHubEpoch,
  expectReply,
  invokeWithQuietWait,
  setBridge,
  updateHubNetwork,
} from "../src/state/rpc";
import { reorderPinned, updateQueued } from "../src/state/sessionOps";
import { markSessionRead } from "../src/state/sessionRead";
import { useMesh } from "../src/state/store";
import {
  computeTriageQueue,
  getPingPongTarget,
  recordMruSession,
  resetMruSessions,
} from "../src/state/triage";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

const HUB_A: Entry = {
  hubId: "hub-a",
  name: "Hub A",
  lanUrls: ["ws://127.0.0.1:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

function makeFileChunk(offset: number, data_base64: string): ProtocolReply {
  return {
    type: "file_chunk",
    file_name: "report.bin",
    mime_type: "application/octet-stream",
    size: 4,
    revision: "rev-1",
    offset,
    data_base64,
  };
}

describe("downloads / collabRefresh / rpc 并发守卫", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub-a",
      hubName: "Hub A",
      hubs: [HUB_A],
      connection: testConnectedState("hub-a", "Hub A"),
    });
    clearCollabRefreshes();
    clearAllPendingModels();
    resetMruSessions();
  });

  afterEach(() => {
    clearCollabRefreshes();
    clearAllPendingModels();
    setBridge(null);
    vi.restoreAllMocks();
  });

  it("BUG-148/968/969/970: 同 Hub 递增 epoch 立即中止在途下载、抑制跨代际 Toast、去重键不含 epoch 且落盘后校验取消态", async () => {
    const chunkGate = deferred<ProtocolReply>();
    const saveGate = deferred<string>();
    const saveFile = vi
      .fn()
      .mockImplementation(async (input: { chunks: AsyncIterable<string> }) => {
        for await (const _ of input.chunks) {
          // 消费全部字节后模拟原生落盘等待
        }
        return saveGate.promise;
      });
    const invoke = vi
      .fn()
      .mockResolvedValueOnce(makeFileChunk(0, "AAEC/w=="))
      .mockImplementation(() => chunkGate.promise);
    const bridge: Bridge = {
      ...createMockBridge(),
      invoke,
      saveFile,
    };
    setBridge(bridge);

    // 1. 落盘等待期间手动取消，不弹“已保存到「下载」”成功 Toast（BUG-970）。
    const p1 = downloadWorkspaceFile("s1", "report.bin", "report.bin");
    await vi.waitFor(() => expect(saveFile).toHaveBeenCalledTimes(1));
    useMesh
      .getState()
      .toasts.find((t) => t.action)
      ?.action?.onClick();
    saveGate.resolve("report.bin");
    await p1;
    expect(useMesh.getState().toasts.some((t) => t.text.includes("已保存到「下载」"))).toBe(false);

    // 2. 同 Hub 重连递增 epoch：立即中止等待分片、去重防并发双发、不弹跨代际失败/取消 Toast（BUG-148/968/969）。
    useMesh.setState({ toasts: [] });
    invoke.mockReset().mockImplementation(() => chunkGate.promise);
    const p2 = downloadWorkspaceFile("s2", "slow.bin", "slow.bin");
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(1));
    // 同一 (hubId, sessionId, path) 即使递增 epoch 后在 p2 未收敛前仍去重不双发。
    bumpHubEpoch();
    const p2Dup = downloadWorkspaceFile("s2", "slow.bin", "slow.bin");
    await p2;
    await p2Dup;
    expect(invoke).toHaveBeenCalledTimes(1);
    chunkGate.reject({ code: "timeout", detail: "超时" });
    expect(useMesh.getState().toasts.some((t) => t.text === "下载失败")).toBe(false);
    expect(useMesh.getState().toasts.some((t) => t.text === "已取消下载")).toBe(false);
    expect(useMesh.getState().toasts.some((t) => t.action)).toBe(false);
  });

  it("BUG-013: collab 补取在途发生同 Hub 闪断 reconnecting 时恢复 collabDirty 脏标记", async () => {
    const gate = deferred<ProtocolReply>();
    const bridge: Bridge = {
      ...createMockBridge(),
      invoke: vi.fn().mockImplementation(() => gate.promise),
    };
    setBridge(bridge);
    useMesh.setState({ collabDirty: { p1: true } });

    const p = refreshCollabIfDirty("p1");
    expect(useMesh.getState().collabDirty.p1).toBeUndefined();
    useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } });
    gate.resolve({ type: "collab_snapshot", collab: [] });
    await p;
    expect(useMesh.getState().collabDirty.p1).toBe(true);
  });

  it("BUG-220/245: updateHubNetwork 按 Hub 单调序号丢弃乱序旧回包且保留同步后的新主机名", async () => {
    const slow = deferred<Entry>();
    const fast = deferred<Entry>();
    let calls = 0;
    const bridge: Bridge = {
      ...createMockBridge(),
      updateHubNetwork: vi.fn().mockImplementation(() => {
        calls += 1;
        return calls === 1 ? slow.promise : fast.promise;
      }),
    };
    setBridge(bridge);

    const pOld = updateHubNetwork("hub-a", { networkMode: "lan_only" });
    const pNew = updateHubNetwork("hub-a", { networkMode: "relay_only" });
    // 并发期间 Hub 同步了新名称。
    useMesh.setState({ hubs: [{ ...HUB_A, name: "新主机名" }] });

    fast.resolve({
      ...HUB_A,
      name: "旧主机名",
      networkMode: "relay_only",
      relayUrl: "wss://relay.example.com",
    });
    await pNew;
    expect(useMesh.getState().hubs[0]).toMatchObject({
      name: "新主机名",
      networkMode: "relay_only",
      relayUrl: "wss://relay.example.com",
    });

    slow.resolve({ ...HUB_A, name: "更旧主机名", networkMode: "lan_only", relayUrl: null });
    await pOld;
    expect(useMesh.getState().hubs[0]).toMatchObject({
      name: "新主机名",
      networkMode: "relay_only",
      relayUrl: "wss://relay.example.com",
    });
  });

  it("BUG-710: expectReply(null) 抛出协议错误载荷而非裸 TypeError", () => {
    const bad = null as unknown as ProtocolReply;
    try {
      expectReply(bad, "ok");
      expect.unreachable("应抛出协议错误");
    } catch (err) {
      expect(err).not.toBeInstanceOf(TypeError);
      expect(err).toMatchObject({ code: "unknown" });
    }
  });

  it("BUG-907: invokeWithQuietWait 遇在途已恢复新 connGen 时立即补发一次，不白等 150ms", async () => {
    useMesh.setState({
      connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 1 },
    });
    const invokeFn = vi
      .fn<(cmd: Command) => Promise<ProtocolReply>>()
      .mockImplementationOnce(async () => {
        useMesh.setState({
          connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 2 },
        });
        throw { code: "disconnected", detail: "瞬断" };
      })
      .mockResolvedValueOnce({ type: "ok" });

    const start = Date.now();
    const reply = await invokeWithQuietWait(
      { type: "mark_session_read", session_id: "s1" },
      true,
      invokeFn,
    );
    expect(reply).toEqual({ type: "ok" });
    expect(invokeFn).toHaveBeenCalledTimes(2);
    expect(Date.now() - start).toBeLessThan(120);
  });
});

describe("triage / sessionOps / sessionRead / modelSwitch / actions 回归", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub-a",
      hubName: "Hub A",
      hubs: [HUB_A],
      connection: testConnectedState("hub-a", "Hub A"),
    });
    clearAllPendingModels();
    resetMruSessions();
  });

  afterEach(() => {
    clearAllPendingModels();
    setBridge(null);
    vi.restoreAllMocks();
  });

  it("BUG-212/985/986/987: 查看唯一待审批子会话时不把父会话计入；孤儿待审批子会话入队；父子同级按子会话最新时间排序", () => {
    const p1 = testSession({ id: "p1", title: "父1", updated_at: 100 });
    const c1 = testSession({
      id: "c1",
      parent_id: "p1",
      title: "子1",
      status: "waiting_approval",
      updated_at: 500,
    });
    const p2 = testSession({ id: "p2", title: "父2", status: "waiting_approval", updated_at: 200 });
    const orphanChild = testSession({
      id: "c-orphan",
      parent_id: "p-archived",
      title: "孤儿子",
      status: "waiting_approval",
      updated_at: 600,
    });
    const archivedParent = testSession({ id: "p-archived", archived: true, updated_at: 50 });

    // 正在查看唯一待审批子会话 c1：p1 不得出现在队列中，避免跳回父会话死循环。
    const qViewingC1 = computeTriageQueue([p1, c1], "c1");
    expect(qViewingC1).toHaveLength(0);

    // 未查看 c1 时：p1 按 c1 最新时间 500 排在 p2(200) 之前，孤儿待审批子会话按 600 排最前。
    const qAll = computeTriageQueue([p1, c1, p2, archivedParent, orphanChild], null);
    expect(qAll.map((i) => i.session.id)).toEqual(["c-orphan", "p1", "p2"]);
  });

  it("BUG-149/988: mruIds 按 Hub 隔离并在切 Hub 时自动清空，杜绝跨 Hub 同名 sessionId 串台", () => {
    const s1 = testSession({ id: "s1", updated_at: 100 });
    const s2 = testSession({ id: "s2", updated_at: 200 });
    const s3 = testSession({ id: "s3", updated_at: 300 });
    recordMruSession("s1");
    recordMruSession("s2");
    expect(getPingPongTarget([s1, s2, s3], "s2")).toBe("s1");

    // 切换 Hub 后旧 MRU 清空，回退到最近更新的主会话 s3 而非旧 Hub 的 s1。
    useMesh.setState({ hubId: "hub-b" });
    expect(getPingPongTarget([s1, s2, s3], "s2")).toBe("s3");
  });

  it("BUG-971/972/977: reorderPinned 异常回包触发回滚且不复活已取消置顶会话；updateQueued 防并发双发", async () => {
    const p1 = testSession({ id: "p1", pinned_at: 3000, updated_at: 100 });
    const p2 = testSession({ id: "p2", pinned_at: 2000, updated_at: 100 });
    useMesh.setState({ sessions: [p1, p2] });

    const gate = deferred<ProtocolReply>();
    const invoke = vi.fn().mockImplementation(() => gate.promise);
    setBridge({ ...createMockBridge(), invoke });

    const req = reorderPinned(["p2", "p1"]);
    // 在途期间用户取消置顶 p1。
    useMesh.setState((s) => ({
      sessions: s.sessions.map((x) => (x.id === "p1" ? { ...x, pinned_at: null } : x)),
    }));
    // 返回非 sessions 异常回包：应触发回滚，p2 恢复 2000，p1 保持 null 不被复活。
    gate.resolve({ type: "ok" });
    await req;
    expect(useMesh.getState().sessions.find((x) => x.id === "p1")?.pinned_at).toBeNull();
    expect(useMesh.getState().sessions.find((x) => x.id === "p2")?.pinned_at).toBe(2000);

    // updateQueued 并发防重入
    const qGate = deferred<ProtocolReply>();
    invoke.mockReset().mockImplementation(() => qGate.promise);
    const u1 = updateQueued("p1", "q1", "edit-1");
    const u2 = updateQueued("p1", "q1", "edit-2");
    expect(invoke).toHaveBeenCalledTimes(1);
    qGate.resolve({ type: "ok" });
    expect(await u1).toBe(true);
    expect(await u2).toBe(false);
  });

  it("BUG-147/976: markSessionRead 晚失败不覆盖更新权威已读态或已归档会话", async () => {
    const s1 = testSession({ id: "s1", unread: true, archived: false, updated_at: 100 });
    useMesh.setState({ sessions: [s1] });
    const failGate = deferred<ProtocolReply>();
    const p1 = markSessionRead("s1", {
      allowHidden: true,
      invokeFn: () => failGate.promise,
    });
    // 在途收到更新权威状态（已归档且已读）
    useMesh.setState({
      sessions: [{ ...s1, unread: false, archived: true, updated_at: 120 }],
    });
    failGate.reject({ code: "timeout", detail: "超时" });
    await p1;
    expect(useMesh.getState().sessions[0]).toMatchObject({ unread: false, archived: true });
  });

  it("BUG-973/974/975: 早发 switchSessionAgent 不误杀后发 setModel，且过期快照不覆写 modelPrefs", async () => {
    const initial = testSession({
      id: "s1",
      provider: "agy",
      model: "gemini-2.5-pro",
      updated_at: 1000,
    });
    useMesh.setState({ sessions: [initial], modelPrefs: { by_provider: {} } });
    const switchGate = deferred<ProtocolReply>();
    const modelGate = deferred<ProtocolReply>();
    setBridge({
      ...createMockBridge(),
      invoke: vi.fn().mockImplementation((_hubId: string, cmd: Command) => {
        if (cmd.type === "switch_session_agent") return switchGate.promise;
        if (cmd.type === "set_session_model") return modelGate.promise;
        return Promise.resolve({ type: "ok" });
      }),
    });

    // 先发 switchSessionAgent，后发 setModel
    const pSwitch = switchSessionAgent({
      sessionId: "s1",
      provider: "claude",
      model: "sonnet",
      effort: "high",
      fast: false,
      thinking: false,
    });
    const pModel = setModel("s1", "gemini-2.5-flash", null, false, false, null);

    // 早发 switchSessionAgent 先返回：不得误杀后发 setModel，也不覆写 modelPrefs。
    switchGate.resolve({
      type: "session",
      ...initial,
      provider: "claude",
      model: "sonnet",
      updated_at: 1100,
    });
    expect(await pSwitch).toBe(false);
    expect(useMesh.getState().modelPrefs.by_provider.claude).toBeUndefined();

    // 后发 setModel 返回：应正常提交并写入 modelPrefs。
    modelGate.resolve({
      type: "session",
      ...initial,
      provider: "agy",
      model: "gemini-2.5-flash",
      updated_at: 1200,
    });
    await pModel;
    expect(useMesh.getState().sessions[0]?.model).toBe("gemini-2.5-flash");
    expect(useMesh.getState().modelPrefs.by_provider.agy?.model).toBe("gemini-2.5-flash");

    // 晚到旧时间戳 setModel 快照被拒收时不得覆写 modelPrefs（BUG-975）。
    const staleModel = setModel("s1", "gemini-2.5-pro", null, false, false, null);
    modelGate.resolve({
      type: "session",
      ...initial,
      provider: "agy",
      model: "gemini-2.5-pro",
      updated_at: 500,
    });
    await staleModel;
    expect(useMesh.getState().modelPrefs.by_provider.agy?.model).toBe("gemini-2.5-flash");
  });

  it("BUG-325: selectSession 跨会话切换清空属于其他会话的未消费脉冲请求", () => {
    useMesh.setState({
      activeId: "s1",
      sessions: [testSession({ id: "s1" }), testSession({ id: "s2" })],
      fileOpenRequest: { sessionId: "s1", path: "a.ts", tick: 1 },
      gitCommitRequest: { sessionId: "s1", sha: "abc", tick: 1 },
      composerInsert: { sessionId: "s1", text: "@a.ts", tick: 1 },
    });
    selectSession("s2");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    expect(useMesh.getState().gitCommitRequest).toBeNull();
    expect(useMesh.getState().composerInsert).toBeNull();
  });
});
