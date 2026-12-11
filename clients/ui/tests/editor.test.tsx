import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { FilesTab } from "../src/views/workspace/FilesTab";

let stop: (() => void) | undefined;
afterEach(() => {
  cleanup();
  stop?.();
  stop = undefined;
});

it("文件工具栏能用本机编辑器打开项目与选中文件，远端 Hub 不展示入口", async () => {
  const bridge = createMockBridge();
  const open = vi.fn(async () => undefined);
  bridge.openWorkspaceEditor = open;
  stop = startConnection(bridge);
  await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
  const session = useMesh.getState().sessions.find((item) => item.cwd)!;
  const hubId = useMesh.getState().hubId;
  const view = render(<FilesTab session={session} />);
  fireEvent.click(view.getByTitle("在编辑器中打开"));
  fireEvent.click(view.getByText("Visual Studio Code"));
  expect(open).toHaveBeenCalledWith(hubId, session.id, "vscode", undefined);
  fireEvent.click(await view.findByText("README.md"));
  await waitFor(() => expect(view.getByTitle("全屏阅读")).toBeTruthy());
  fireEvent.click(view.getByTitle("在编辑器中打开"));
  fireEvent.click(view.getByText("Cursor"));
  expect(open).toHaveBeenCalledWith(hubId, session.id, "cursor", "README.md");
  act(() =>
    useMesh.setState((s) => ({
      hubs: s.hubs.map((hub) => ({ ...hub, lanUrls: ["ws://192.168.1.5:39771/ws"] })),
    })),
  );
  expect(view.queryByTitle("在编辑器中打开")).toBeNull();
});
