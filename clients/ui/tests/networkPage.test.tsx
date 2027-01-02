import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { NetworkPage } from "../src/views/settings/HubPages";
import { testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState } from "./fixtures/domain";

const disconnected = { state: "disconnected", reason: null } as const;
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetMeshState();
});
describe("HubPages hasRelayToken 非法 URL 截断 # 片段", () => {
  it("忽略 # 后的伪 token 参数，仍识别 ?TOKEN= 等真实参数", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: { state: "disconnected", reason: null },
    });
    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com");

    fireEvent.change(input, { target: { value: "bad-url#?token=secret" } });
    expect(screen.queryByRole("note")).toBeNull();

    fireEvent.change(input, { target: { value: "ws://[::1?TOKEN=secret#frag" } });
    expect(screen.getByRole("note").textContent).toContain("?token=");
  });
});

describe("NetworkPage 离线 ?token= 警示与在途保存不覆盖新草稿", () => {
  it("NetworkPage 离线保存带 ?token= 的地址后重连仍保留提示，直至在线保存成功才清除", async () => {
    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example/ws" }],
      });
      return false;
    });
    const updateSpy = vi.spyOn(hubActions, "updateHubSettings").mockResolvedValue(true);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: disconnected,
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    expect(screen.getByRole("note").textContent).toContain("?token=");
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example/ws"));
    expect(screen.getByRole("note").textContent).toContain("需连线后保存");

    // 恢复在线后警示必须保留，提醒用户重新保存口令至 Hub。
    act(() => {
      useMesh.setState({
        connection: testConnectedState("h1", "Hub 1"),
        relayUrl: "wss://relay.example/ws",
      });
    });
    expect(screen.getByRole("note").textContent).toContain("需连线后保存");

    // 在线重新保存成功后才清除警示。
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() =>
      expect(updateSpy).toHaveBeenCalledWith({ relayUrl: "wss://relay.example/ws?token=secret" }),
    );
    await waitFor(() => expect(screen.queryByRole("note")).toBeNull());
  });

  it("离线输入大写 ?TOKEN=secret 同样警示，向已有同地址追加 ?token= 保存后清空明文口令并保留提示", async () => {
    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example.com" }],
      });
      return false;
    });
    useMesh.setState({
      hubId: "h1",
      hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example.com" }],
      connection: { state: "disconnected", reason: null },
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://relay.example.com?TOKEN=secret" } });
    expect(screen.getByRole("note").textContent).toContain("?token=");

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example.com"));
    expect(screen.getByRole("note").textContent).toContain("需连线后保存");
  });
  it("保存请求在途期间继续输入的新草稿不会被旧保存回包覆盖", async () => {
    const gate = deferred<boolean>();
    vi.spyOn(hubActions, "updateHubSettings").mockReturnValue(gate.promise);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: testConnectedState("h1", "Hub 1"),
      relayUrl: "wss://old.example/ws",
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://first.example/ws" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    fireEvent.change(input, { target: { value: "wss://newer.example/ws" } });

    await act(async () => {
      useMesh.setState({ relayUrl: "wss://first.example/ws" });
      gate.resolve(true);
      await Promise.resolve();
    });
    expect(input.value).toBe("wss://newer.example/ws");
  });
});
