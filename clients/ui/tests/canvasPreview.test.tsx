// 画布从文件预览入口进入，数据读取和 Worker 生命周期均随预览切换。
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import type { CanvasRequest, CanvasReply } from "../src/views/workspace/canvas/types";

const data = vi.hoisted(() => ({
  loadCanvasData: vi.fn(async () => '{"metric":42}'),
  handleCanvasAction: vi.fn(),
}));
vi.mock("../src/state/canvas", () => data);

let workers: MockWorker[] = [];
class MockWorker {
  onmessage: ((event: MessageEvent<CanvasReply>) => void) | null = null;
  onerror: ((event: ErrorEvent) => void) | null = null;
  onmessageerror: (() => void) | null = null;
  terminate = vi.fn();
  postMessage = vi.fn((request: CanvasRequest) => {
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
          data: { type: "render", payload: JSON.stringify(payload), interaction: false },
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
  vi.unstubAllGlobals();
  localStorage.clear();
});

it("文件默认渲染画布，交互更新并可切换源码", async () => {
  vi.stubGlobal("Worker", MockWorker);
  stop = startConnection(createMockBridge());
  await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
  const session = useMesh.getState().sessions.find((item) => item.cwd)!;
  const source = 'export default function Canvas() { return "preview"; }';
  const { findByRole, getByText, queryByRole, findByText } = render(
    <FilePreviewPane
      sessionId={session.id}
      file={{
        path: "analysis.canvas.tsx",
        content: source,
        binary: false,
        truncated: false,
        size: source.length,
        total_lines: 1,
        mime_type: null,
        data_base64: null,
      }}
      onBack={() => {}}
      onRefresh={() => {}}
      onQuote={() => {}}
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
    userAction: false,
  });
  fireEvent.click(getByText("源码"));
  expect(queryByRole("switch")).toBeNull();
  expect(workers[0]?.terminate).toHaveBeenCalled();
  expect(getByText("预览")).toBeTruthy();
});
