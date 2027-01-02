// 设置页：一项设置一行，改动即时保存；需要填写的内容在弹窗里完成。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ExternalMcpServer } from "../src/protocol";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { McpPage } from "../src/views/settings/McpPage";
import { testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState } from "./fixtures/domain";

beforeEach(() => {
  resetMeshState({
    hubId: "h1",
    hubName: "办公机",
    hubs: [testHub("h1", "办公机")],
    connection: testConnectedState("h1", "办公机"),
    idleMinutes: 30,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const click = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
const fill = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });

describe("外部 MCP", () => {
  const docs: ExternalMcpServer = {
    name: "docs",
    command: "npx",
    args: ["-y", "a b"],
    env: [["HTTP_PROXY", "http://127.0.0.1:7890"]],
  };

  it("没有 MCP 时只有「添加」；填错在弹窗里说明，填对后保存并关闭", async () => {
    const save = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    useMesh.setState({ externalMcps: [] });
    render(<McpPage />);
    expect(screen.queryByRole("textbox")).toBeNull();
    click("添加");
    expect(screen.getByRole("button", { name: "保存" })).toHaveProperty("disabled", true);

    fill("名称", "mesh_team");
    fill("命令", "npx");
    click("保存");
    expect(screen.getByRole("alert").textContent).toContain("留给内置 MCP");
    fill("名称", "fs");
    fill("环境变量", "坏的一行");
    click("保存");
    expect(screen.getByRole("alert").textContent).toContain("KEY=VALUE");
    expect(save).not.toHaveBeenCalled();

    fill("参数", '-y "a b"');
    fill("环境变量", "PATH=/opt/bin");
    click("保存");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(save).toHaveBeenCalledWith({
      name: "fs",
      command: "npx",
      args: ["-y", "a b"],
      env: [["PATH", "/opt/bin"]],
    });
  });

  it("点一行即编辑：改名先存新再删旧，不能与别的重名，删除需确认", async () => {
    const save = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    const remove = vi.spyOn(hubActions, "deleteExternalMcp").mockResolvedValue(true);
    useMesh.setState({ externalMcps: [docs, { ...docs, name: "other" }] });
    render(<McpPage />);
    const open = () => fireEvent.click(screen.getByRole("button", { name: /^docs/ }));
    open();
    expect(screen.getByLabelText("环境变量")).toHaveProperty(
      "value",
      "HTTP_PROXY=http://127.0.0.1:7890",
    );
    fill("名称", "Other");
    click("保存");
    expect(screen.getByRole("alert").textContent).toContain("同名");
    fill("名称", "docs2");
    click("保存");
    await waitFor(() => expect(remove).toHaveBeenCalledWith("docs"));
    expect(save).toHaveBeenCalledWith({ ...docs, name: "docs2" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    remove.mockClear();
    open();
    click("删除");
    expect(remove).not.toHaveBeenCalled();
    click("确认删除");
    await waitFor(() => expect(remove).toHaveBeenCalledWith("docs"));
  });

  it("填写途中断线重连不丢内容；保存失败保留弹窗", async () => {
    const gate = deferred<boolean>();
    vi.spyOn(hubActions, "saveExternalMcp").mockReturnValue(gate.promise);
    useMesh.setState({ externalMcps: [docs] });
    render(<McpPage />);
    fireEvent.click(screen.getByRole("button", { name: /^docs/ }));
    fill("命令", "uvx");
    act(() =>
      useMesh.setState({ connection: { state: "reconnecting", attempt: 1 }, externalMcps: [] }),
    );
    expect(screen.getByRole("button", { name: "保存" })).toHaveProperty("disabled", true);
    act(() => useMesh.setState({ connection: testConnectedState("h1", "办公机") }));
    expect(screen.getByLabelText("命令")).toHaveProperty("value", "uvx");

    click("保存");
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.getByRole("button", { name: "保存中…" })).toHaveProperty("disabled", true);
    await act(async () => gate.resolve(false));
    expect(screen.getByLabelText("命令")).toHaveProperty("value", "uvx");
    expect(dialog.getByRole("button", { name: "保存" })).toHaveProperty("disabled", false);
  });
});
