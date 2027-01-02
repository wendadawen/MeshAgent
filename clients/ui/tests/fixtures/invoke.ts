// 替换通信桥的指令出口：经过真实的状态层，只拦住发往 Hub 的最后一步。
import { vi } from "vitest";
import type { Command, Reply } from "../../src/protocol";
import { capabilities, getBridge, setBridge } from "../../src/state/rpc";
import { useMesh } from "../../src/state/store";
import { createTestBridge } from "./bridge";

export const invokeMock = vi.fn<(command: Command) => Promise<Reply>>();

/** 装上指令替身并清空上次记录；未选 Hub 时补一台，保留已有通信桥的其余能力。 */
export function stubInvoke() {
  invokeMock.mockReset();
  const base = getBridge() ?? undefined;
  setBridge({
    ...createTestBridge({ base }).bridge,
    capabilities: base?.capabilities ?? capabilities(),
    invoke: (_hubId, command) => invokeMock(command),
  });
  if (!useMesh.getState().hubId) useMesh.setState({ hubId: "hub-test" });
  return invokeMock;
}
