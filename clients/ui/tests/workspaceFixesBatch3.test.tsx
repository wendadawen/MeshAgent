// Batch 3 工作区 Git / Files / Tasks 缺陷回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo, SessionProcessEntry } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { FileTree } from "../src/views/workspace/FileTree";
import { PathBreadcrumbs } from "../src/views/workspace/PathBreadcrumbs";
import { TaskLog } from "../src/views/workspace/TaskLog";
import {
  bgTimingText,
  processDepths,
  validListeningPorts,
} from "../src/views/workspace/taskHelpers";

describe("Batch 3: Git / Files / Tasks", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("BUG-874/682/289: FileTree 与 PathBreadcrumbs 中和 BiDi 控制符、提供 aria-expanded 并按行位置锚定键盘右键", () => {
    const onCtx = vi.fn();
    const { container, getByRole } = render(
      <FileTree
        tree={{
          "": [
            { name: "src", path: "src", is_dir: true, size: 0 },
            {
              name: "invoice_\u202Efdp.exe",
              path: "invoice_\u202Efdp.exe",
              is_dir: false,
              size: 10,
            },
          ],
        }}
        expanded={{ src: false }}
        loadingDir={{}}
        filter={{ dirtyOnly: false, showHidden: true }}
        onToggle={vi.fn()}
        onOpen={vi.fn()}
        onInsert={vi.fn()}
        onContextMenu={onCtx}
      />,
    );
    const dirBtn = getByRole("treeitem", { name: "src" });
    expect(dirBtn.getAttribute("aria-expanded")).toBe("false");
    expect(container.textContent).toContain("[U+202E]");
    expect(container.textContent).not.toContain("\u202E");

    // 模拟键盘右键 (0,0) 锚定到元素矩形而非视口左上角
    vi.spyOn(dirBtn, "getBoundingClientRect").mockReturnValue({
      left: 100,
      top: 50,
      right: 300,
      bottom: 80,
      width: 200,
      height: 30,
      x: 100,
      y: 50,
      toJSON: () => ({}),
    });
    fireEvent.contextMenu(dirBtn, { clientX: 0, clientY: 0 });
    expect(onCtx).toHaveBeenCalledWith(expect.objectContaining({ path: "src" }), 124, 80);

    const crumb = render(
      <PathBreadcrumbs path={"docs/invoice_\u202Efdp.exe"} onSelectDir={vi.fn()} />,
    );
    expect(crumb.container.textContent).toContain("[U+202E]");
    expect(crumb.container.textContent).not.toContain("\u202E");
  });

  it("BUG-878: bgTimingText 对 1-999ms 显示剩余 1s 且拦截非有限时间戳", () => {
    const timerTask: BgTaskInfo = {
      id: "t1",
      name: "timer",
      kind: "timer",
      status: "running",
      command: "",
      pid: null,
      started_at: 1000,
      finished_at: null,
      fire_at: 1500,
      exit_code: null,
    };
    expect(bgTimingText(timerTask, 1000)).toBe("剩余 1s");
    expect(bgTimingText({ ...timerTask, started_at: Number.NaN, fire_at: null }, 1000)).toBe("—");
  });

  it("BUG-684/685: validListeningPorts 去重并过滤非法端口；processDepths 跨隐藏父节点保留深度且防环污染", () => {
    expect(validListeningPorts([0, -1, 70000, 3000, 3000, 8080, 1.5])).toEqual([3000, 8080]);

    const proc = (pid: number, ppid: number, isRoot = false): SessionProcessEntry => ({
      pid,
      ppid,
      command: "node app.js",
      cpu_percent_tenths: 0,
      memory_bytes: 0,
      elapsed: "1s",
      is_root: isRoot,
      listening_ports: [],
    });
    const full = [proc(1, 0, true), proc(2, 1), proc(3, 2)];
    const visible = [proc(1, 0, true), proc(3, 2)];
    const depths = processDepths(full, visible);
    expect(depths.get(1)).toBe(0);
    expect(depths.get(3)).toBe(2);

    const cyclic = [proc(10, 11), proc(11, 10)];
    const cyclicDepths = processDepths(cyclic);
    expect(cyclicDepths.get(10)).toBe(0);
    expect(cyclicDepths.get(11)).toBe(0);
  });

  it("BUG-687: TaskLog 读取失败时显示错误提示而非假报暂无输出", async () => {
    const stop = startConnection(createMockBridge());
    await waitFor(() => expect(useMesh.getState().sessions.length).toBeGreaterThan(0));
    const sid = useMesh.getState().sessions[0]!.id;
    vi.spyOn(workspace, "readBgTaskLog").mockRejectedValueOnce(new Error("boom"));
    try {
      const task: BgTaskInfo & { owner: string } = {
        id: "cmd-1",
        owner: sid,
        name: "build",
        kind: "command",
        status: "completed",
        command: "npm build",
        pid: null,
        started_at: 0,
        finished_at: 1000,
        fire_at: null,
        exit_code: 0,
      };
      const { findByText } = render(<TaskLog task={task} active />);
      expect(await findByText(/日志读取失败/)).toBeTruthy();
    } finally {
      stop();
    }
  });
});
