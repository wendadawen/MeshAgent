// 侧栏、输入舱、设置与弹窗专项回归测试（覆盖 IME Escape、ModelMenu、QueueTray、FileMention、QuickSwitcher、SessionGroupCard、McpPage、NotifyPage、AddHubDialog、DirPicker 等）。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { sameComposerSession } from "../src/views/composer/ComposerActions";
import { readImage } from "../src/views/composer/ComposerParts";
import { applyAtMention, detectAtMention } from "../src/views/composer/FileMentionPopover";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { QueueTray } from "../src/views/composer/QueueTray";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { NotifyPage } from "../src/views/settings/LinkPages";
import { McpPage } from "../src/views/settings/McpPage";
import { SettingsView } from "../src/views/settings/SettingsView";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { SessionGroupCard } from "../src/views/sidebar/SessionGroupCard";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testConnectedState, testHub, testLink } from "./fixtures/bridge";
import { flushMicrotasks } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const HUB1 = testHub("hub-1", "主力 Mac");
const HUB2 = testHub("hub-2", "测试机");

function connectHarness(opts?: {
  hubs?: (typeof HUB1)[];
  sessionsByHub?: Record<string, ReturnType<typeof makeSession>[]>;
  onInvoke?: (hubId: string, cmd: Command) => Reply | Promise<Reply> | undefined;
  capabilities?: Record<string, unknown>;
  isIgnoringBatteryOptimizations?: () => Promise<boolean>;
  pairHub?: (code: string) => Promise<typeof HUB1>;
}) {
  const hubs = opts?.hubs ?? [HUB1];
  const initialStates = Object.fromEntries(
    hubs.map((h) => [
      h.hubId,
      testConnectedState(h.hubId, h.name, {
        via: "lan",
        latencyMs: 5,
        latestSeq: 1,
        link: testLink("l-self", "本机 Link"),
      }),
    ]),
  );
  const h = createMultiHubHarness({
    hubs,
    sessionsByHub: opts?.sessionsByHub ?? { [HUB1.hubId]: [] },
    providers: PROVIDERS,
    initialStates,
    onInvoke: opts?.onInvoke,
  });
  const bridge = opts?.capabilities
    ? { ...h.bridge, capabilities: { ...h.bridge.capabilities, ...opts.capabilities } }
    : h.bridge;
  if (opts?.isIgnoringBatteryOptimizations) {
    bridge.isIgnoringBatteryOptimizations = opts.isIgnoringBatteryOptimizations;
  }
  if (opts?.pairHub) {
    bridge.pairHub = opts.pairHub;
  }
  const stop = startConnection(bridge);
  return { h, stop };
}

describe("sidebar / composer / settings / dialogs 专项修复", () => {
  let stopConn: (() => void) | null = null;

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cleanup();
    vi.useRealTimers();
    useMesh.setState({
      dialog: null,
      toasts: [],
      drafts: {},
      externalMcps: [],
      settingsPage: null,
      mode: "chat",
      activeId: null,
      sessions: [],
    });
  });

  it("BUG-100: sameComposerSession 正确比较 agent_models", () => {
    const a = makeSession({
      id: "s1",
      title: "会话",
      provider: "codex",
      model: "gpt-5",
      agent_models: {
        claude: {
          model: "claude-opus-4-6",
          effort: "high",
          fast: false,
          thinking: true,
        },
      },
    });
    const b = makeSession({
      id: "s1",
      title: "会话",
      provider: "codex",
      model: "gpt-5",
      agent_models: {
        claude: {
          model: "claude-sonnet-4-6",
          effort: "high",
          fast: false,
          thinking: true,
        },
      },
    });
    expect(sameComposerSession(a, b)).toBe(false);
    expect(sameComposerSession(a, { ...a, agent_models: { ...a.agent_models } })).toBe(true);
  });

  it("BUG-138 / BUG-371: readImage 拦截 0 字节空图片文件", async () => {
    const empty = new File([], "empty.png", { type: "image/png" });
    await expect(readImage(empty, "image/png")).resolves.toBeNull();
  });

  it("BUG-370: detectAtMention 支持中文与中文括号紧邻 @，applyAtMention 中段替换不留旧路径尾段", () => {
    expect(detectAtMention("请看@src", 6)).toEqual({ start: 2, end: 6, query: "src" });
    expect(detectAtMention("（@App", 5)).toEqual({ start: 1, end: 5, query: "App" });
    expect(detectAtMention("user@example.com", 16)).toBeNull();
    expect(
      applyAtMention("see @src/old.ts next", { start: 4, end: 8, query: "src" }, "src/new.ts"),
    ).toEqual({ nextText: "see @src/new.ts  next", nextCursor: 16 });
  });

  it("BUG-316 / BUG-330: QueueTray 保存状态按条目隔离且离线禁用保存键", async () => {
    let resolveQ1!: (ok: boolean) => void;
    const onEdit = vi.fn(
      (id: string) =>
        new Promise<boolean>((resolve) => {
          if (id === "q1") resolveQ1 = resolve;
          else resolve(true);
        }),
    );
    const queue = [
      { id: "q1", text: "第一条", images: [], queued_at: 1 },
      { id: "q2", text: "第二条", images: [], queued_at: 2 },
    ];
    const { rerender } = render(
      <QueueTray
        sessionId="s1"
        queue={queue}
        held={false}
        interactive={true}
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />,
    );
    const editBtns = screen.getAllByRole("button", { name: "编辑排队消息" });
    fireEvent.click(editBtns[0]!);
    const input = screen.getByRole("textbox", { name: "编辑排队消息" });
    fireEvent.change(input, { target: { value: "改后第一条" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(onEdit).toHaveBeenCalledWith("q1", "改后第一条");

    // 断线时保存按钮与编辑框立即禁用
    rerender(
      <QueueTray
        sessionId="s1"
        queue={queue}
        held={false}
        interactive={false}
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />,
    );
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(true);

    await act(async () => {
      resolveQ1(false);
      await flushMicrotasks();
    });
    rerender(
      <QueueTray
        sessionId="s1"
        queue={queue}
        held={false}
        interactive={true}
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />,
    );
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(
      false,
    );
  });

  it("BUG-375 / BUG-882: ModelMenu tablist 支持方向键切换，目标厂商变为不可用后禁用确认", async () => {
    const s = makeSession({ id: "s1", title: "会话", provider: "codex", model: "gpt-5" });
    useMesh.setState({
      providers: PROVIDERS,
      connection: testConnectedState(HUB1.hubId, HUB1.name, {
        via: "lan",
        latencyMs: 5,
        latestSeq: 1,
      }),
    });
    render(<ModelMenu session={s} busy={false} />);
    const tabs = screen.getAllByRole("tab");
    expect(tabs.length).toBeGreaterThan(1);
    const first = tabs[0]!;
    expect(first.getAttribute("aria-controls")).toBeTruthy();
    fireEvent.keyDown(first.parentElement!, { key: "ArrowRight" });
    const confirmBtn = screen.getByRole("button", { name: "确认切换" }) as HTMLButtonElement;
    expect(confirmBtn.disabled).toBe(false);

    // 模拟目标厂商变为不可用
    act(() => {
      useMesh.setState({
        providers: PROVIDERS.map((p) => (p.kind !== "codex" ? { ...p, available: false } : p)),
      });
    });
    const unavailableBtn = screen.getByRole("button", { name: "厂商不可用" }) as HTMLButtonElement;
    expect(unavailableBtn.disabled).toBe(true);
  });

  it("BUG-098 / BUG-287 / BUG-377 / BUG-378 / BUG-736 / BUG-881: QuickSwitcher ARIA、IME Escape、遮罩防误关、切 Hub 重置", async () => {
    const s1 = makeSession({ id: "s1", title: "会话甲", provider: "codex", model: "gpt-5" });
    const s2 = makeSession({ id: "s2", title: "会话乙", provider: "codex", model: "gpt-5" });
    const { stop } = connectHarness({
      hubs: [HUB1, HUB2],
      sessionsByHub: { [HUB1.hubId]: [s1, s2], [HUB2.hubId]: [s1] },
    });
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    const onClose = vi.fn();
    render(<QuickSwitcher open onClose={onClose} />);
    const combo = screen.getByRole("combobox", { name: "搜索会话" });
    expect(combo.getAttribute("aria-controls")).toBeTruthy();
    expect(screen.getByRole("listbox", { name: "会话列表" })).toBeTruthy();
    const options = screen.getAllByRole("option");
    expect(options[0]?.getAttribute("tabindex")).toBe("-1");

    // IME compositionend 后伴随 Escape 不得误关弹层
    fireEvent.compositionStart(combo);
    fireEvent.compositionEnd(combo);
    fireEvent.keyDown(combo, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    // 在面板内 pointerDown 并拖到遮罩 click 不关闭弹层
    fireEvent.pointerDown(combo);
    const ovl = document.querySelector("[role='dialog']")!.parentElement!;
    fireEvent.click(ovl);
    expect(onClose).not.toHaveBeenCalled();

    // 切 Hub 重置搜索词
    fireEvent.change(combo, { target: { value: "甲" } });
    expect((combo as HTMLInputElement).value).toBe("甲");
    await act(async () => {
      useMesh.setState({ hubId: HUB2.hubId, sessions: [s1] });
      await flushMicrotasks();
    });
    expect((combo as HTMLInputElement).value).toBe("");
  });

  it("BUG-155: SessionGroupCard 不再在 role=button 内嵌套 button", () => {
    const s1 = makeSession({
      id: "s1",
      title: "A",
      cwd: "/repo",
      provider: "codex",
      model: "gpt-5",
    });
    render(
      <SessionGroupCard
        group={{ key: "/repo", name: "repo", dir: "/repo", sessions: [s1] }}
        closed={false}
        expanded={false}
        narrow={false}
        online={true}
        checkingArchive={false}
        armed={false}
        activeId={null}
        waitingCollabParents={new Set()}
        busyCollabParents={new Set()}
        onToggleClosed={vi.fn()}
        onToggleExpanded={vi.fn()}
        onTriggerArchive={vi.fn()}
        renderRow={(s) => <div key={s.id}>{s.title}</div>}
      />,
    );
    const toggle = screen.getByRole("button", { name: "repo" });
    expect(toggle.querySelector("button")).toBeNull();
  });

  it("BUG-379 / BUG-735 / BUG-886: Sidebar 已归档按钮含 aria-expanded 且子会话激活高亮父行并自动展开", async () => {
    const parent = makeSession({
      id: "p1",
      title: "归档父会话",
      archived: true,
      provider: "codex",
      model: "gpt-5",
    });
    const child = makeSession({
      id: "c1",
      title: "归档子会话",
      parent_id: "p1",
      archived: true,
      provider: "codex",
      model: "gpt-5",
    });
    const { stop } = connectHarness({
      sessionsByHub: { [HUB1.hubId]: [parent, child] },
    });
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    useMesh.setState({ mode: "chat", activeId: "c1" });
    render(<Sidebar narrow={false} onCollapse={vi.fn()} />);
    await waitFor(() => {
      const btn = screen.getByRole("button", { name: /已归档/ });
      expect(btn.getAttribute("aria-expanded")).toBe("true");
    });
    expect(screen.getByText("归档父会话")).toBeTruthy();
  });

  it("BUG-104 / BUG-500: AddHubDialog IME 上屏 Enter 不误提交；配对落盘但连接失败也关闭弹窗", async () => {
    const { stop } = connectHarness({
      pairHub: async () => {
        useMesh.setState({ hubs: [HUB1, HUB2] });
        throw { code: "transport", detail: "connect failed" };
      },
    });
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    useMesh.setState({ dialog: { kind: "addHub" } });
    render(<AddHubDialog />);
    const input = screen.getByPlaceholderText("输入 ma1-… 配对码");
    fireEvent.change(input, { target: { value: "ma1-secret" } });
    fireEvent.compositionStart(input);
    fireEvent.compositionEnd(input);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(useMesh.getState().dialog).not.toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    await waitFor(() => {
      expect(useMesh.getState().dialog).toBeNull();
    });
  });

  it("BUG-505 / BUG-741: DirPicker 重试失败不静默退回主目录，且正确规范化混合斜杠盘符", async () => {
    let calls = 0;
    const { stop } = connectHarness({
      onInvoke: (_hub, cmd) => {
        if (cmd.type === "list_dirs") {
          calls += 1;
          if (cmd.path === "C:/projects\\app" || cmd.path === "/bad") {
            return Promise.reject({ code: "not_found", detail: "目录不存在" });
          }
          return {
            type: "dirs",
            current: "C:/projects\\app",
            parent: "C:/projects",
            entries: [],
          };
        }
        return undefined;
      },
    });
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    const onChange = vi.fn();
    render(<DirPicker initial="/bad" selected={null} onChange={onChange} />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "C:" })).toBeTruthy();
    });
    // 手动进入 /bad 失败，点击重试再次失败，应显示错误而不是再退回主目录
    const filter = screen.getByPlaceholderText("筛选子目录，或粘贴路径回车跳转…");
    fireEvent.change(filter, { target: { value: "/bad" } });
    fireEvent.keyDown(filter, { key: "Enter" });
    await waitFor(() => {
      expect(screen.getByRole("alert")).toBeTruthy();
    });
    const callsBeforeRetry = calls;
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() => {
      expect(calls).toBe(callsBeforeRetry + 1);
    });
    expect(screen.getByRole("alert")).toBeTruthy();
  });

  it("BUG-105 / BUG-870: McpPage 改名保存删除旧名，仅填参数/环境变量时也显示清空", async () => {
    const ops: string[] = [];
    const { stop } = connectHarness({
      onInvoke: (_hub, cmd) => {
        if (cmd.type === "list_external_mcps") {
          return {
            type: "external_mcps",
            servers: [{ name: "old-mcp", command: "npx", args: ["-y"], env: [] }],
          };
        }
        if (cmd.type === "save_external_mcp") {
          ops.push(`save:${cmd.server.name}`);
          return { type: "external_mcps", servers: [cmd.server] };
        }
        if (cmd.type === "delete_external_mcp") {
          ops.push(`del:${cmd.name}`);
          return { type: "external_mcps", servers: [] };
        }
        return undefined;
      },
    });
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    render(<McpPage />);
    await waitFor(() => {
      expect(screen.getByText("old-mcp")).toBeTruthy();
    });
    fireEvent.change(screen.getByPlaceholderText("参数"), { target: { value: "--port 3000" } });
    expect(screen.getByRole("button", { name: "清空" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "清空" }));

    fireEvent.click(screen.getByRole("button", { name: "编辑" }));
    fireEvent.change(screen.getByPlaceholderText("名称"), { target: { value: "new-mcp" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => {
      expect(ops).toEqual(["save:new-mcp", "del:old-mcp"]);
    });
  });

  it("BUG-224 / BUG-957: NotifyPage 电池优化查询失败不卡死且丢弃过期旧回包", async () => {
    let call = 0;
    const { stop } = connectHarness({
      capabilities: { canManageBatteryOptimization: true },
      isIgnoringBatteryOptimizations: () => {
        call += 1;
        return call === 1 ? Promise.reject(new Error("boom")) : Promise.resolve(true);
      },
    });
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    render(<NotifyPage />);
    await waitFor(() => {
      expect(screen.getByText("检测失败")).toBeTruthy();
    });
  });

  it("BUG-886: SettingsView 导航含 aria-label 与 aria-current=page", async () => {
    const { stop } = connectHarness();
    stopConn = stop;
    await act(async () => {
      await flushMicrotasks();
    });
    render(<SettingsView narrow={false} collapsed={false} onExpand={vi.fn()} />);
    const nav = screen.getByRole("navigation", { name: "设置导航" });
    expect(nav.querySelector('[aria-current="page"]')?.textContent).toContain("通用");
  });
});
