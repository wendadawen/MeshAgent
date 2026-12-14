// refreshProcesses 只采纳最后一次请求的进程列表，慢回包不能覆盖新快照。

import { afterEach, describe, expect, it, vi } from "vitest";
import type { Reply, SessionProcessInfo } from "../src/protocol";
import * as connection from "../src/state/connection";
import { refreshProcesses } from "../src/state/hubActions";
import { useMesh } from "../src/state/store";

function proc(id: string): SessionProcessInfo {
  return {
    session_id: id,
    session_title: id,
    provider: "codex",
    model: "gpt",
    status: "idle",
    pid: 1,
    memory_bytes: 10,
    last_active_at: 1,
    started_at: 1,
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("refreshProcesses", () => {
  it("慢回包不覆盖后发出的进程列表", async () => {
    let releaseSlow: (reply: Reply) => void = () => undefined;
    const slow = new Promise<Reply>((resolve) => {
      releaseSlow = resolve;
    });
    const fresh: Reply = { type: "processes", processes: [proc("new")] };
    const stale: Reply = { type: "processes", processes: [proc("old")] };
    vi.spyOn(connection, "invoke")
      .mockImplementationOnce(() => slow)
      .mockImplementationOnce(async () => fresh);

    useMesh.setState({ processes: [proc("initial")] });
    const first = refreshProcesses();
    const second = refreshProcesses();
    await second;
    expect(useMesh.getState().processes.map((item) => item.session_id)).toEqual(["new"]);

    releaseSlow(stale);
    await first;
    expect(useMesh.getState().processes.map((item) => item.session_id)).toEqual(["new"]);
  });
});
