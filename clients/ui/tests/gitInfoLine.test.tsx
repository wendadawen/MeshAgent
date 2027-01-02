// Git 三个子页的分支信息行。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

const BRANCH = "fix/updater-resume-and-collab-rail";
const line = (box: HTMLElement) => box.querySelector("[data-git-info]")?.textContent;
const current = { name: BRANCH, current: true, remote: false, ahead: 3, behind: 1 };

describe("GitTab 分支信息行", () => {
  beforeEach(() => {
    resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    useMesh.setState({ sessions: [] });
  });

  it("改动页：分支名、上下游与总增删，两边都有改动时分成两组", async () => {
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: BRANCH,
      dirty_files: [
        { path: "both.ts", status: "M", staged: true, additions: 100, deletions: 20 },
        { path: "both.ts", status: "M", staged: false, additions: 20, deletions: 10 },
        { path: "logo.png", status: "?", staged: false },
      ],
      branches: [{ ...current, upstream: `origin/${BRANCH}` }],
      commits: [],
    });
    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    await screen.findByTitle("logo.png");
    expect(line(container)).toBe(`${BRANCH}↑3↓1+120−30`);
    expect(
      screen.getByTitle(`3 个提交未推送到 origin/${BRANCH}，origin/${BRANCH} 上有 1 个提交未拉取`),
    ).toBeTruthy();
    const name = screen.getByRole("button", { name: BRANCH });
    fireEvent.click(name);
    expect(name.getAttribute("aria-expanded")).toBe("true");

    const rows = () => screen.getAllByTitle("both.ts").map((row) => row.textContent);
    expect(rows()).toEqual(["Mboth.ts+100−20", "Mboth.ts+20−10"]);
    expect(screen.getByTitle("logo.png").textContent).toBe("?logo.png");
    fireEvent.click(screen.getByRole("button", { name: /^已暂存/ }));
    expect(rows()).toEqual(["Mboth.ts+20−10"]);
    expect(screen.getByRole("button", { name: /^未暂存\s*2$/ })).toBeTruthy();
  });

  it("只有已暂存时不分组，在信息行写明；没有上游显示未推送，分离 HEAD 显示短哈希", async () => {
    const staged = [{ path: "a.ts", status: "A", staged: true, additions: 1, deletions: 0 }];
    const graph = vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: BRANCH,
      dirty_files: staged,
      branches: [{ ...current, ahead: 0, behind: 0 }],
      commits: [],
    });
    const first = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    await screen.findByTitle("a.ts");
    expect(line(first.container)).toBe(`${BRANCH}未推送已暂存+1`);
    expect(screen.queryByRole("button", { name: /^已暂存/ })).toBeNull();
    first.unmount();

    graph.mockResolvedValue({
      branch: null,
      detached_sha: "a1b2c3d",
      dirty_files: staged,
      branches: [],
      commits: [],
    });
    const second = render(<GitTab session={testSession({ id: "s2", cwd: "/repo2" })} />);
    await screen.findByTitle("a.ts");
    expect(line(second.container)).toBe("a1b2c3d已暂存+1");
  });
});
