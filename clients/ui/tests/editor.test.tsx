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

it("文件工具栏与预览顶栏一键用 VS Code 打开项目与文件，不再展示 Cursor 菜单，远端 Hub 隐藏入口", async () => {
  const bridge = createMockBridge();
  const open = vi.fn(async () => undefined);
  bridge.openWorkspaceEditor = open;
  stop = startConnection(bridge);
  await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
  const session = useMesh.getState().sessions.find((item) => item.cwd)!;
  const hubId = useMesh.getState().hubId;
  const view = render(<FilesTab session={session} />);

  fireEvent.click(view.getByTitle("在 VS Code 中打开"));
  expect(open).toHaveBeenCalledWith(hubId, session.id, undefined);
  expect(view.queryByText("Cursor")).toBeNull();

  fireEvent.click(await view.findByText("README.md"));
  await waitFor(() => expect(view.getByTitle("全屏阅读")).toBeTruthy());
  // 文件预览顶栏已做减法，外部编辑器入口收纳在「更多操作」菜单中。
  fireEvent.click(view.getByTitle("更多操作"));
  fireEvent.click(view.getByRole("menuitem", { name: /在 VS Code 中打开/ }));
  expect(open).toHaveBeenCalledWith(hubId, session.id, "README.md");
  expect(view.queryByText("Cursor")).toBeNull();

  act(() => {
    stop?.();
    stop = undefined;
    useMesh.setState((s) => ({
      hubs: s.hubs.map((hub) => ({ ...hub, lanUrls: ["ws://192.168.1.5:39771/ws"] })),
    }));
  });
  fireEvent.click(view.getByTitle("更多操作"));
  expect(view.queryByRole("menuitem", { name: /在 VS Code 中打开/ })).toBeNull();
});
