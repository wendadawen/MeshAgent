import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ErrorBoundary, formatBoundaryError } from "../src/components/ErrorBoundary";
import { ERROR_MESSAGES } from "../src/protocol";
import { createEmptyHubState, useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("ErrorBoundary 安全格式化与状态恢复 (V50-695 / V50-696 / V50-697 / V50-702)", () => {
  it("无原型循环对象不抛二次 TypeError 且不回退 [object Object]", () => {
    const nullProto = Object.create(null) as Record<string, unknown>;
    nullProto.tag = "broken";
    nullProto.self = nullProto;

    const text = formatBoundaryError(nullProto);
    expect(text).toContain("broken");
    expect(text).toContain("[循环引用]");
    expect(text).not.toBe("[object Object]");

    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    function ThrowNullProto(): null {
      throw nullProto;
    }
    const view = render(
      <ErrorBoundary>
        <ThrowNullProto />
      </ErrorBoundary>,
    );
    expect(view.getByRole("alert")).toBeTruthy();
    expect(view.getByText(/\[循环引用\]/)).toBeTruthy();
    expect(errSpy).toHaveBeenCalled();
  });

  it("普通循环对象与抛错 getter 均安全降级而不崩断渲染链", () => {
    const circular: Record<string, unknown> = { label: "loop" };
    circular.self = circular;
    const circularText = formatBoundaryError(circular);
    expect(circularText).toContain("loop");
    expect(circularText).toContain("[循环引用]");
    expect(circularText).not.toBe("[object Object]");

    const throwingGetter = {};
    Object.defineProperty(throwingGetter, "message", {
      get() {
        throw new Error("getter exploded");
      },
    });
    expect(formatBoundaryError(throwingGetter)).toBe("未知渲染错误");

    const errWithBadGetter = new Error("unused");
    Object.defineProperty(errWithBadGetter, "message", {
      get() {
        throw new Error("boom");
      },
    });
    expect(formatBoundaryError(errWithBadGetter)).toBe("Error");
  });

  it("协议 ErrorPayload 展示本地化错误标题与详情而非裸 JSON", () => {
    const payload = { code: "not_found", detail: "sess-123" };
    const text = formatBoundaryError(payload);
    expect(text).toBe(`${ERROR_MESSAGES.not_found}：sess-123`);
    expect(text).not.toContain('"code"');
  });

  it("ErrorBoundary onReset 可清空损坏会话并恢复渲染", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    useMesh.setState({
      ...createEmptyHubState(),
      sessions: [{ id: "bad", title: "坏会话" } as Session],
      activeId: "bad",
    });

    function Guarded() {
      const sessions = useMesh((s) => s.sessions);
      if (sessions.some((s) => s.id === "bad")) {
        throw new Error("corrupt session");
      }
      return <div>已恢复</div>;
    }

    const view = render(
      <ErrorBoundary
        onReset={() => {
          useMesh.setState({ ...createEmptyHubState(), activeId: null });
        }}
      >
        <Guarded />
      </ErrorBoundary>,
    );
    expect(view.getByText("corrupt session")).toBeTruthy();
    fireEvent.click(view.getByRole("button", { name: "重试恢复" }));
    expect(view.getByText("已恢复")).toBeTruthy();
    expect(errSpy).toHaveBeenCalled();
  });
});
