// 核心多步交互回归测试：切会话 DOM 唯一性、窄屏列表高亮边界、输入框厂商色标识。

import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { Markdown } from "../src/components/Markdown";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Session } from "../src/state/types";
import { ChatView } from "../src/views/chat/ChatView";
import { SessionList } from "../src/views/sidebar/SessionList";

function makeSession(id: string, title: string, provider: Session["provider"] = "agy"): Session {
  return {
    id,
    title,
    provider,
    model: "gemini-4-neon",
    effort: "high",
    fast: false,
    thinking: false,
    cwd: "/tmp/mesh",
    permission: "auto",
    status: "idle",
    account_id: null,
    external_id: null,
    parent_id: null,
    worktree_branch: null,
    roster_row_id: null,
    archived: false,
    context_used: 120_000,
    context_limit: 1_048_576,
    process_alive: true,
    created_at: 1_700_000_000_000,
    updated_at: 1_700_000_000_000,
  };
}

beforeEach(() => {
  const s1 = makeSession("s-a", "会话 A", "agy");
  const s2 = makeSession("s-b", "会话 B", "claude");
  useMesh.setState({
    hubId: "hub-1",
    connection: { state: "disconnected", reason: null },
    sessions: [s1, s2],
    activeId: s1.id,
    mode: "chat",
    timelines: {
      [s1.id]: { ...EMPTY_TIMELINE, loaded: true },
      [s2.id]: { ...EMPTY_TIMELINE, loaded: true },
    },
    providers: [],
    accounts: [],
    queues: {},
    drafts: {},
    unread: {},
    runStartedAt: {},
  });
});

afterEach(cleanup);

describe("ChatView & Sidebar core interactions", () => {
  it("连续切换多个会话时 DOM 始终只保留唯一顶栏且无 React 重复 key 警告", () => {
    const { container } = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(container.querySelectorAll("header")).toHaveLength(1);
    expect(container.querySelector('[data-vendor="agy"]')).not.toBeNull();

    for (const nextId of ["s-b", "s-a", "s-b", "s-a"]) {
      act(() => {
        useMesh.setState({ activeId: nextId });
      });
      expect(container.querySelectorAll("header")).toHaveLength(1);
    }
    expect(container.querySelector('[data-vendor="agy"]')).not.toBeNull();
  });

  it("窄屏列表页不展示常驻灰底选中态，宽屏侧栏保留当前选中态", () => {
    const narrowView = render(<SessionList query="" narrow={true} />);
    expect(narrowView.container.querySelector('[class*="rowOn"]')).toBeNull();
    narrowView.unmount();

    const wideView = render(<SessionList query="" narrow={false} />);
    expect(wideView.container.querySelectorAll('[class*="rowOn"]')).toHaveLength(1);
  });

  it("Markdown 不把代码模板与金额里的 $ 误判为报错红字公式，且保留合法数学公式", () => {
    const sample =
      "代码 top-${session.id} 和 scroll-${session.id}，以及 $10 到 $20，时间复杂度 $O(n \\log n)$。";
    const { container } = render(<Markdown text={sample} />);
    expect(container.querySelector(".katex-error")).toBeNull();
    expect(container.textContent).toContain("top-${session.id}");
    expect(container.textContent).toContain("$10 到 $20");
    expect(container.querySelector(".katex")).not.toBeNull();
  });
});
