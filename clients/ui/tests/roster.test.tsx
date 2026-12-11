// 编组控件、实际保存参数和移动端返回顺序的回归测试。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ProviderInfo, SessionRoster } from "../src/protocol";
import { dispatchBack, registerBackHandler } from "../src/state/back";
import { useMesh } from "../src/state/store";
import { RosterEditor } from "../src/views/dialogs/RosterDialogs";

const providers: ProviderInfo[] = [
  {
    kind: "cursor",
    label: "Cursor",
    protocol: "ACP",
    available: true,
    version: "1",
    default_model: "current",
    auto_compact: { mode: "cloud_managed" },
    models: [
      {
        id: "current",
        label: "当前模型",
        efforts: ["low", "high"],
        default_effort: "high",
        supports_fast: true,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: ["200k", "1m"],
        default_context_tier: "200k",
      },
      {
        id: "small",
        label: "小模型",
        efforts: [],
        default_effort: null,
        supports_fast: false,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: [],
        default_context_tier: null,
      },
    ],
  },
];

describe("子会话编组", () => {
  afterEach(cleanup);

  it("保留过期模型的真实值，切换模型与上下文档位同步更新编组", () => {
    useMesh.setState({
      providers,
      enabledModels: {},
      currentLink: { id: "admin", name: "管理端", level: "admin", paired_at: 0, last_seen_at: 0 },
    });
    const initial: SessionRoster = {
      silent_wake_minutes: 5,
      rows: [
        {
          id: "row-1",
          provider: "cursor",
          model: "retired-model",
          effort: "medium",
          fast: true,
          thinking: false,
          context_tier: undefined,
          permission: null,
          count: 1,
        },
      ],
    };
    let saved = initial;
    function Editor() {
      const [value, setValue] = useState(initial);
      return (
        <RosterEditor
          value={value}
          parentPermission="auto"
          onChange={(next) => {
            saved = next;
            setValue(next);
          }}
        />
      );
    }
    const view = render(<Editor />);
    expect(view.getByTitle("模型").textContent).toContain("retired-model");
    expect(saved.rows[0]?.model).toBe("retired-model");
    expect(view.container.querySelector("select")).toBeNull();
    fireEvent.click(view.getByTitle("模型"));
    fireEvent.click(view.getByRole("option", { name: "当前模型" }));
    expect(saved.rows[0]).toMatchObject({ model: "current", effort: "high", context_tier: "200k" });
    fireEvent.click(view.getByTitle("上下文窗口"));
    fireEvent.click(view.getByRole("option", { name: /1M/i }));
    expect(saved.rows[0]?.context_tier).toBe("1m");
    fireEvent.click(view.getByTitle("模型"));
    fireEvent.click(view.getByRole("option", { name: "小模型" }));
    expect(saved.rows[0]).toMatchObject({
      model: "small",
      effort: null,
      context_tier: undefined,
      fast: false,
    });
    expect(view.queryByTitle("上下文窗口")).toBeNull();
  });

  it("系统返回先关闭编组下拉菜单，再关闭底层弹窗", () => {
    useMesh.setState({ providers, enabledModels: {} });
    const onClose = vi.fn(() => true);
    const unregister = registerBackHandler(onClose);
    try {
      const view = render(
        <RosterEditor
          value={{
            silent_wake_minutes: 5,
            rows: [
              {
                id: "r",
                provider: "cursor",
                model: "current",
                effort: "high",
                fast: false,
                thinking: false,
                permission: null,
                count: 1,
              },
            ],
          }}
          parentPermission="ask"
          onChange={() => undefined}
        />,
      );
      fireEvent.click(view.getByTitle("模型"));
      expect(view.getByRole("listbox")).toBeTruthy();
      act(() => expect(dispatchBack()).toBe(true));
      expect(view.queryByRole("listbox")).toBeNull();
      expect(onClose).not.toHaveBeenCalled();
      act(() => expect(dispatchBack()).toBe(true));
      expect(onClose).toHaveBeenCalledTimes(1);
    } finally {
      unregister();
    }
  });
});
