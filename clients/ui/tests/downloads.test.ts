// 覆盖分片传输的完整性与切换 Hub 时的原生暂存清理。

import { waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { SaveFileInput } from "../src/bridge/interface";
import type { Reply } from "../src/protocol";
import { downloadWorkspaceFile } from "../src/state/downloads";
import { appendCappedToast } from "../src/state/sessionIndex";
import { toast, useMesh } from "../src/state/store";

const bridge = vi.hoisted(() => ({ invoke: vi.fn(), saveNativeFile: vi.fn() }));

vi.mock("../src/state/connection", () => ({
  ...bridge,
  currentHubEpoch: () => 0,
  isHubEpoch: () => true,
}));

it("提示满额时先淘汰普通消息，保留错误和操作入口", () => {
  const nextToasts = appendCappedToast(
    [
      { id: 1, text: "错误", icon: "alert", tone: "error", detail: "详情" },
      { id: 2, text: "普通", icon: "check", tone: "info", detail: "" },
      {
        id: 3,
        text: "动作",
        icon: "alert",
        tone: "info",
        detail: "",
        action: { label: "看", onClick: () => {} },
      },
    ],
    {
      id: 4,
      text: "新动作",
      icon: "alert",
      tone: "info",
      detail: "",
      action: { label: "看", onClick: () => {} },
    },
  );
  expect(nextToasts.map((t) => t.id)).toEqual([1, 3, 4]);
});

function chunk(offset: number, data_base64: string): Reply {
  return {
    type: "file_chunk",
    file_name: "result.bin",
    mime_type: "application/octet-stream",
    size: 4,
    revision: "revision-1",
    offset,
    data_base64,
  };
}

describe("完整文件下载", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    useMesh.setState({ toasts: [], hubId: "hub-a" });
  });

  it("合并独立编码的分片并按原始字节偏移继续读取", async () => {
    const written: string[] = [];
    bridge.invoke.mockResolvedValueOnce(chunk(0, "AAEC")).mockResolvedValueOnce(chunk(3, "/w=="));
    bridge.saveNativeFile.mockImplementation(async ({ chunks }: SaveFileInput) => {
      for await (const data of chunks) written.push(atob(data));
      return "result.bin";
    });

    await downloadWorkspaceFile("session", "result.bin", "result.bin");

    expect(bridge.invoke).toHaveBeenNthCalledWith(2, {
      type: "workspace_read_file_chunk",
      session_id: "session",
      path: "result.bin",
      offset: 3,
      revision: "revision-1",
    });
    expect(written.join("")).toBe("\x00\x01\x02\xff");
    expect(useMesh.getState().toasts.some((item) => item.text.includes("已保存"))).toBe(true);
  });

  it("切 Hub 或手动取消时中止在途读取与未完成的本机写入", async () => {
    const aborted = vi.fn();
    const finished = vi.fn();
    const writer = async ({ chunks }: SaveFileInput) => {
      try {
        for await (const _ of chunks) {
          // 消费第一片后，下一片仍在等待 Hub。
        }
        finished();
        return "result.bin";
      } catch (err) {
        aborted();
        throw err;
      }
    };
    bridge.saveNativeFile.mockImplementation(writer);
    for (const cancel of [
      () => {
        useMesh
          .getState()
          .toasts.find((item) => item.action)
          ?.action?.onClick();
      },
      () => {
        useMesh.setState({ hubId: "hub-b" });
      },
    ]) {
      bridge.invoke
        .mockReset()
        .mockResolvedValueOnce(chunk(0, "AAEC"))
        .mockImplementationOnce(() => new Promise(() => undefined));
      const pending = downloadWorkspaceFile("session", "result.bin", "result.bin");
      await waitFor(() => expect(bridge.invoke).toHaveBeenCalledTimes(2));
      cancel();
      await pending;
      expect(useMesh.getState().toasts.some((item) => item.action)).toBe(false);
    }
    expect(aborted).toHaveBeenCalledTimes(2);
    expect(finished).not.toHaveBeenCalled();
  });

  it("保存未 settle 前去重防并发双写，透传 signal 且活跃下载 Toast 不被驱逐", async () => {
    let releaseSave!: () => void;
    let seenSignal: AbortSignal | undefined;
    bridge.invoke.mockResolvedValue(chunk(0, "AAEC/w=="));
    bridge.saveNativeFile.mockImplementation(
      ({ signal }: SaveFileInput) =>
        new Promise<string>((_, reject) => {
          seenSignal = signal;
          releaseSave = () => reject(new Error("aborted"));
        }),
    );

    const p1 = downloadWorkspaceFile("session", "big.bin", "big.bin");
    await waitFor(() => expect(bridge.saveNativeFile).toHaveBeenCalledTimes(1));
    expect(seenSignal).toBeInstanceOf(AbortSignal);
    const dlToast = useMesh.getState().toasts.find((item) => item.action?.label === "取消下载");
    expect(dlToast?.pinned).toBe(true);

    // 即使已塞满其他动作/错误 Toast，活跃下载的取消入口仍不被驱逐。
    toast("错误1", "alert", "详情", "error");
    toast("通知1", "alert", "", "info", { label: "看", onClick: () => undefined });
    toast("通知2", "alert", "", "info", { label: "看", onClick: () => undefined });
    expect(useMesh.getState().toasts.some((item) => item.id === dlToast?.id)).toBe(true);
    const capped = appendCappedToast(
      [dlToast!, ...useMesh.getState().toasts.filter((t) => t.id !== dlToast!.id)],
      { id: 999, text: "新", icon: "check", tone: "info", detail: "" },
    );
    expect(capped.some((item) => item.id === dlToast!.id)).toBe(true);

    // 用户取消但旧 saveNativeFile 尚未 settle：再次下载被去重，不并发双写。
    dlToast!.action!.onClick();
    expect(seenSignal?.aborted).toBe(true);
    await downloadWorkspaceFile("session", "big.bin", "big.bin");
    expect(bridge.saveNativeFile).toHaveBeenCalledTimes(1);

    releaseSave();
    await p1;

    // 旧保存真正 settle 后允许重新下载。
    bridge.saveNativeFile.mockResolvedValueOnce("big.bin");
    await downloadWorkspaceFile("session", "big.bin", "big.bin");
    expect(bridge.saveNativeFile).toHaveBeenCalledTimes(2);
  });
});
