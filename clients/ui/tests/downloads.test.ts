// 覆盖分片传输的完整性与切换 Hub 时的原生暂存清理。

import { waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { SaveFileInput } from "../src/bridge/interface";
import type { Reply } from "../src/protocol";
import { downloadWorkspaceFile } from "../src/state/downloads";
import { useMesh } from "../src/state/store";

const bridge = vi.hoisted(() => ({ invoke: vi.fn(), saveNativeFile: vi.fn() }));

vi.mock("../src/state/connection", () => ({
  ...bridge,
  currentHubEpoch: () => 0,
  isHubEpoch: () => true,
}));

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
});
