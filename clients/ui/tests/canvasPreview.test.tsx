// 画布从文件预览入口进入，数据读取和 Worker 生命周期均随预览切换。
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { CanvasContent } from "../src/views/workspace/canvas/CanvasNodes";
import type { CanvasRequest, CanvasReply } from "../src/views/workspace/canvas/types";

const data = vi.hoisted(() => ({
  loadCanvasData: vi.fn(async () => '{"metric":42}'),
}));
vi.mock("../src/state/canvas", () => data);

let workers: MockWorker[] = [];
let onWorkerMessage: ((worker: MockWorker, request: CanvasRequest) => void) | null = null;
class MockWorker {
  onmessage: ((event: MessageEvent<CanvasReply>) => void) | null = null;
  onerror: ((event: ErrorEvent) => void) | null = null;
  onmessageerror: (() => void) | null = null;
  terminate = vi.fn();
  postMessage = vi.fn((request: CanvasRequest) => {
    if (onWorkerMessage) {
      onWorkerMessage(this, request);
      return;
    }
    if (request.type === "load") {
      this.reply({
        tree: {
          marker: "mesh-canvas-node",
          type: "Toggle",
          props: { checked: false, onChange: { event: "1" } },
        },
      });
    } else if (request.type === "event") {
      this.reply({
        tree: { marker: "mesh-canvas-node", type: "Text", props: { children: "已更新曲线" } },
      });
    }
  });
  constructor() {
    workers.push(this);
  }
  reply(payload: unknown) {
    queueMicrotask(() =>
      this.onmessage?.(
        new MessageEvent("message", {
          data: { type: "render", payload: JSON.stringify(payload) },
        }),
      ),
    );
  }
}

let stop: (() => void) | undefined;
afterEach(() => {
  cleanup();
  stop?.();
  stop = undefined;
  workers = [];
  onWorkerMessage = null;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  localStorage.clear();
});

it("文件默认渲染画布，交互更新并可切换源码", async () => {
  vi.stubGlobal("Worker", MockWorker);
  stop = startConnection(createMockBridge());
  await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
  const session = useMesh.getState().sessions.find((item) => item.cwd)!;
  const source = 'export default function Canvas() { return "preview"; }';
  const { findByRole, getByRole, getByText, queryByRole, findByText, getByTitle } = render(
    <FilePreviewPane
      sessionId={session.id}
      file={{
        path: "analysis.canvas.tsx",
        content: source,
        binary: false,
        truncated: false,
        size: source.length,
        mime_type: null,
        data_base64: null,
      }}
      onBack={() => {}}
      onRefresh={() => {}}
    />,
  );
  const control = await findByRole("switch");
  expect(data.loadCanvasData).toHaveBeenCalledWith(session.id, "analysis.canvas.tsx");
  expect(workers[0]?.postMessage).toHaveBeenCalledWith(
    expect.objectContaining({ type: "load", data: '{"metric":42}' }),
  );
  fireEvent.click(control);
  await findByText("已更新曲线");
  expect(workers[0]?.postMessage).toHaveBeenCalledWith({
    type: "event",
    id: "1",
    value: true,
  });
  // 画布源码没变，只替换配套数据；刷新仍要重新读取并创建新 Worker。
  data.loadCanvasData.mockResolvedValueOnce('{"metric":43}');
  fireEvent.click(getByTitle("更多操作"));
  fireEvent.click(getByText("刷新"));
  await waitFor(() =>
    expect(workers[1]?.postMessage).toHaveBeenCalledWith(
      expect.objectContaining({ type: "load", data: '{"metric":43}' }),
    ),
  );
  fireEvent.click(getByTitle("更多操作"));
  fireEvent.click(getByRole("menuitem", { name: "源码" }));
  expect(queryByRole("switch")).toBeNull();
  expect(workers[0]?.terminate).toHaveBeenCalled();
  fireEvent.click(getByTitle("更多操作"));
  expect(getByRole("menuitem", { name: "预览" })).toBeTruthy();
});

it("保留图表、筛选、本地点击与安全链接，移除并忽略宿主动作回传", async () => {
  const actualCanvas = await vi.importActual<Record<string, unknown>>("../src/state/canvas");
  expect(Object.keys(actualCanvas)).toEqual(["loadCanvasData"]);

  vi.stubGlobal("Worker", MockWorker);
  const bridge = createMockBridge();
  const openExternal = vi.spyOn(bridge, "openExternal").mockResolvedValue(undefined);
  stop = startConnection(bridge);
  await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
  const sessions = useMesh.getState().sessions;
  const session = sessions.find((item) => item.cwd)!;
  const other = sessions.find((item) => item.id !== session.id) ?? session;
  useMesh.setState({
    activeId: session.id,
    newChat: null,
    drafts: {},
    composerInsert: null,
    fileOpenRequest: null,
    toasts: [],
  });

  const makeTree = (status: string, filter: string) => ({
    marker: "mesh-canvas-node",
    type: "Stack",
    props: {
      children: [
        {
          marker: "mesh-canvas-node",
          type: "BarChart",
          props: {
            categories: ["Q1", "Q2"],
            series: [{ name: "耗时", data: [12, 18] }],
          },
        },
        {
          marker: "mesh-canvas-node",
          type: "Select",
          props: {
            placeholder: "按阶段筛选",
            value: filter,
            options: [
              { value: "A", label: "阶段 A" },
              { value: "B", label: "阶段 B" },
            ],
            onChange: { event: "1" },
          },
        },
        {
          marker: "mesh-canvas-node",
          type: "Button",
          props: { children: "局部刷新", onClick: { event: "2" } },
        },
        {
          marker: "mesh-canvas-node",
          type: "Link",
          props: { href: "https://example.com/report", children: "外部报告" },
        },
        {
          marker: "mesh-canvas-node",
          type: "Link",
          props: { href: "javascript:alert(1)", children: "非法链接" },
        },
        {
          marker: "mesh-canvas-node",
          type: "Text",
          props: { children: status },
        },
      ],
    },
  });

  onWorkerMessage = (worker, request) => {
    if (request.type === "load") {
      worker.reply({ tree: makeTree("初始:A", "A") });
    } else if (request.type === "event" && request.id === "2") {
      worker.reply({
        tree: makeTree("已点击:A", "A"),
        action: { type: "openAgent", agentId: other.id },
      });
    } else if (request.type === "event" && request.id === "1") {
      const next = String(request.value);
      worker.reply({
        tree: makeTree(`筛选:${next}`, next),
        action:
          next === "B"
            ? { type: "newComposerChat", userPrompt: "不应写入草稿" }
            : { type: "openFile", path: "README.md", selection: { startLineNumber: 1 } },
      });
    }
  };

  const source = 'export default function Report() { return "report"; }';
  const view = render(
    <FilePreviewPane
      sessionId={session.id}
      file={{
        path: "report.canvas.tsx",
        content: source,
        binary: false,
        truncated: false,
        size: source.length,
        mime_type: null,
        data_base64: null,
      }}
      onBack={() => {}}
      onRefresh={() => {}}
    />,
  );

  expect(await view.findByRole("img")).toBeTruthy();

  fireEvent.click(view.getByRole("button", { name: "局部刷新" }));
  await view.findByText("已点击:A");
  expect(workers[0]?.postMessage).toHaveBeenCalledWith({
    type: "event",
    id: "2",
    value: { eventType: "mouse" },
  });

  fireEvent.change(view.getByLabelText("按阶段筛选"), { target: { value: "B" } });
  await view.findByText("筛选:B");
  expect(workers[0]?.postMessage).toHaveBeenCalledWith({
    type: "event",
    id: "1",
    value: "B",
  });

  fireEvent.change(view.getByLabelText("按阶段筛选"), { target: { value: "A" } });
  await view.findByText("筛选:A");

  const afterEvents = useMesh.getState();
  expect(afterEvents.activeId).toBe(session.id);
  expect(afterEvents.newChat).toBeNull();
  expect(afterEvents.drafts).toEqual({});
  expect(afterEvents.composerInsert).toBeNull();
  expect(afterEvents.fileOpenRequest).toBeNull();
  expect(afterEvents.toasts).toEqual([]);

  fireEvent.click(view.getByRole("link", { name: "外部报告" }));
  expect(openExternal).toHaveBeenCalledTimes(1);
  expect(openExternal).toHaveBeenCalledWith("https://example.com/report");

  fireEvent.click(view.getByRole("link", { name: "非法链接" }));
  expect(openExternal).toHaveBeenCalledTimes(1);
  expect(useMesh.getState().fileOpenRequest).toBeNull();
});

it("Canvas 非受控折叠 Card 与 CollapsibleSection 仅挂载初始化 defaultOpen，重绘不覆盖用户切换", () => {
  const renderer = { onEvent: vi.fn(), onOpenLink: vi.fn() };
  const buildTree = (frameLabel: string) => ({
    marker: "mesh-canvas-node" as const,
    type: "Stack",
    props: {
      children: [
        { marker: "mesh-canvas-node" as const, type: "Text", props: { children: frameLabel } },
        {
          marker: "mesh-canvas-node" as const,
          type: "Card",
          props: {
            collapsible: true,
            defaultOpen: false,
            onOpenChange: { event: "9" },
            children: [
              {
                marker: "mesh-canvas-node" as const,
                type: "CardHeader",
                props: { title: "非受控卡片" },
              },
              {
                marker: "mesh-canvas-node" as const,
                type: "Text",
                props: { children: "卡片详情" },
              },
            ],
          },
        },
        {
          marker: "mesh-canvas-node" as const,
          type: "CollapsibleSection",
          props: {
            title: "默认折叠区",
            defaultOpen: false,
            children: {
              marker: "mesh-canvas-node" as const,
              type: "Text",
              props: { children: "折叠区内容" },
            },
          },
        },
        {
          marker: "mesh-canvas-node" as const,
          type: "CollapsibleSection",
          props: {
            title: "默认展开区",
            defaultOpen: true,
            children: {
              marker: "mesh-canvas-node" as const,
              type: "Text",
              props: { children: "展开区内容" },
            },
          },
        },
      ],
    },
  });

  const view = render(<CanvasContent value={buildTree("第一帧")} renderer={renderer} />);
  const detailsList = Array.from(view.container.querySelectorAll("details"));
  expect(detailsList).toHaveLength(3);
  const [cardDetails, closedSection, openSection] = detailsList as [
    HTMLDetailsElement,
    HTMLDetailsElement,
    HTMLDetailsElement,
  ];
  expect(cardDetails.open).toBe(false);
  expect(closedSection.open).toBe(false);
  expect(openSection.open).toBe(true);

  // 模拟用户手动展开两个默认折叠块、收起默认展开块
  cardDetails.open = true;
  fireEvent(cardDetails, new Event("toggle"));
  closedSection.open = true;
  fireEvent(closedSection, new Event("toggle"));
  openSection.open = false;
  fireEvent(openSection, new Event("toggle"));

  // 触发画布重绘后，用户的展开/折叠状态必须保留，且已挂载 onOpenChange 的非受控卡片正确派发事件
  view.rerender(<CanvasContent value={buildTree("第二帧")} renderer={renderer} />);
  expect(view.getByText("第二帧")).toBeTruthy();
  expect(cardDetails.open).toBe(true);
  expect(closedSection.open).toBe(true);
  expect(openSection.open).toBe(false);
  expect(renderer.onEvent).toHaveBeenCalledTimes(1);
  expect(renderer.onEvent).toHaveBeenCalledWith("9", true);
});

it("Canvas 受控折叠 Card 按 open 属性同步并在用户切换时派发 onOpenChange", () => {
  const renderer = { onEvent: vi.fn(), onOpenLink: vi.fn() };
  const buildCard = (open: boolean) => ({
    marker: "mesh-canvas-node" as const,
    type: "Card",
    props: {
      collapsible: true,
      open,
      defaultOpen: true,
      onOpenChange: { event: "7" },
      children: [
        { marker: "mesh-canvas-node" as const, type: "CardHeader", props: { title: "受控卡片" } },
        { marker: "mesh-canvas-node" as const, type: "Text", props: { children: "受控正文" } },
      ],
    },
  });

  const view = render(<CanvasContent value={buildCard(false)} renderer={renderer} />);
  const details = view.container.querySelector("details") as HTMLDetailsElement;
  expect(details.open).toBe(false);

  // 用户手动切换展开时触发 onOpenChange
  details.open = true;
  fireEvent(details, new Event("toggle"));
  expect(renderer.onEvent).toHaveBeenCalledExactlyOnceWith("7", true);

  // 外部受控 props 更新为 true / false 时严格同步 DOM
  view.rerender(<CanvasContent value={buildCard(true)} renderer={renderer} />);
  expect(details.open).toBe(true);

  view.rerender(<CanvasContent value={buildCard(false)} renderer={renderer} />);
  expect(details.open).toBe(false);
});
