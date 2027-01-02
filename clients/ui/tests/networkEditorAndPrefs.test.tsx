// 网络模式切换、外部编辑器入口、主题防灰闪、模型可见性与上下文压缩红线综合回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { ContextChart } from "../src/components/ContextChart";
import type { ContextSample, ProviderInfo } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import {
  filterVisibleModels,
  normalizeModelPrefs,
  resolveNewChatChoice,
} from "../src/state/modelPrefs";
import { useApplyPrefs, usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { ConnBanner } from "../src/views/UpdateBanner";
import { NetworkPage } from "../src/views/settings/HubPages";
import { FilePreviewHeader } from "../src/views/workspace/FilePreviewHeader";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { testModel as makeModel } from "./fixtures/domain";

describe("网络模式与断网切回", () => {
  afterEach(cleanup);

  it("仅中继无地址不会偷偷直连；断网时可在本机切回自动并保留草稿", async () => {
    const bridge = createMockBridge();
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      useMesh.setState({ drafts: { s: { text: "未提交", images: [] } } });
      render(
        <>
          <NetworkPage />
          <ConnBanner />
        </>,
      );
      fireEvent.click(screen.getByRole("radio", { name: "仅中继" }));
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("disconnected"));
      expect((await bridge.listHubs())[0]?.networkMode).toBe("relay_only");
      fireEvent.click(screen.getByRole("button", { name: "切回自动" }));
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      expect((await bridge.listHubs())[0]?.networkMode).toBe("auto");
      expect(useMesh.getState().drafts.s?.text).toBe("未提交");
    } finally {
      stop();
    }
  });

  it("点击连接诊断后展示通俗结论、同网段发现状态与逐路由延迟明细", async () => {
    const bridge = createMockBridge();
    bridge.diagnoseHubNetwork = vi.fn(async (hubId: string) => ({
      hubId,
      networkMode: "auto" as const,
      activeVia: "relay" as const,
      udpDiscovered: [],
      routes: [
        {
          via: "lan" as const,
          target: "192.168.0.101:39771",
          status: "timeout" as const,
          detail: "连接超时（不在同一网段、Wi-Fi 隔离或防火墙拦截）",
        },
        {
          via: "relay" as const,
          target: "wss://relay.example.com/ws",
          status: "ok" as const,
          latencyMs: 42,
        },
      ],
      summary:
        "局域网暂无法直连（可能不在同一网段或 Wi-Fi 开启了设备隔离），当前可通过中继稳定连接",
    }));
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      render(<NetworkPage />);
      fireEvent.click(screen.getByRole("button", { name: "检测" }));
      await screen.findByText(/Wi-Fi 开启了设备隔离/);
      expect(screen.getByText("未收到广播回应")).toBeTruthy();
      expect(screen.getByText("192.168.0.101:39771")).toBeTruthy();
      expect(screen.getByText("正常 · 42 ms")).toBeTruthy();
      expect(screen.getByRole("button", { name: "重新检测" })).toBeTruthy();
    } finally {
      stop();
    }
  });

  it("离线时可在本机修改中继地址并立即按新中继重连，口令不会被悄悄丢掉", async () => {
    const bridge = createMockBridge();
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      const hubId = useMesh.getState().hubId;
      if (!hubId) throw new Error("缺少 hubId");
      await bridge.invoke(hubId, {
        type: "update_hub_settings",
        name: null,
        idle_minutes: null,
        relay_url: "wss://relay.example.com?token=secret",
      });
      render(<NetworkPage />);
      fireEvent.click(screen.getByRole("radio", { name: "仅中继" }));
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("disconnected"));

      fireEvent.click(screen.getByRole("button", { name: /^中继地址/ }));
      const input = screen.getByRole("textbox", { name: "中继地址" });
      const save = screen.getByRole("button", { name: "保存" });
      fireEvent.change(input, { target: { value: "wss://relay.example.com?token=secret" } });
      fireEvent.click(save);
      expect(screen.getByRole("alert").textContent).toContain("连上 Hub 后才能保存 token");
      fireEvent.change(input, { target: { value: "wss://relay.example.com" } });
      fireEvent.click(save);

      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      expect((await bridge.listHubs())[0]?.relayUrl).toBe("wss://relay.example.com");
    } finally {
      stop();
    }
  });
});

describe("外部编辑器入口", () => {
  let stop: (() => void) | undefined;

  afterEach(() => {
    cleanup();
    stop?.();
    stop = undefined;
  });

  it("文件工具栏与预览顶栏一键用 VS Code 打开项目与文件，不再展示 Cursor 菜单，远端 Hub 隐藏入口", async () => {
    const bridge = createMockBridge();
    const open = vi.fn(async () => undefined);
    bridge.openWorkspaceEditor = open;
    stop = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    const session = useMesh.getState().sessions.find((item) => item.cwd)!;
    const hubId = useMesh.getState().hubId;
    const view = render(<FilesTab session={session} />);

    fireEvent.click(view.getByTitle("目录操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "在 VS Code 中打开" }));
    expect(open).toHaveBeenCalledWith(hubId, session.id, undefined);
    expect(view.queryByText("Cursor")).toBeNull();

    fireEvent.click(await view.findByText("README.md"));
    await waitFor(() => expect(view.getByTitle("更多操作")).toBeTruthy());
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: /在 VS Code 中打开/ }));
    expect(open).toHaveBeenCalledWith(hubId, session.id, "README.md");
    expect(view.queryByText("Cursor")).toBeNull();

    act(() => {
      stop?.();
      stop = undefined;
      useMesh.setState((s) => ({
        localHub: { ...s.localHub, nodeId: "other" },
      }));
    });
    fireEvent.click(view.getByTitle("更多操作"));
    expect(view.queryByRole("menuitem", { name: /在 VS Code 中打开/ })).toBeNull();
  });

  it("同机 Hub 预览外部文件（含无项目目录会话）也可通过更多菜单在 VS Code 中打开", async () => {
    const bridge = createMockBridge();
    const open = vi.fn(async () => undefined);
    bridge.openWorkspaceEditor = open;
    stop = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    const session = useMesh.getState().sessions[0]!;
    const hubId = useMesh.getState().hubId;
    act(() => {
      useMesh.setState((s) => ({
        sessions: s.sessions.map((item) =>
          item.id === session.id ? { ...item, cwd: null } : item,
        ),
      }));
    });

    const view = render(
      <FilePreviewHeader
        sessionId={session.id}
        filePath="/tmp/external-notes.md"
        binary={false}
        truncated={false}
        size={0}
        isExternal
        canDiff={false}
        hasRichPreview={false}
        isJson={false}
        prettyJson={false}
        viewMode="source"
        searchOpen={false}
        isFullscreen={false}
        canCopyAll
        onCopyAll={() => undefined}
        onBack={() => {}}
        onExitFullscreen={() => {}}
        onEnterFullscreen={() => {}}
        onSetViewMode={() => {}}
        onTogglePrettyJson={() => {}}
        onToggleSearch={() => {}}
        onRefresh={() => {}}
        onDownload={() => {}}
      />,
    );

    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: /在 VS Code 中打开/ }));
    expect(open).toHaveBeenCalledWith(hubId, session.id, "/tmp/external-notes.md");
  });
});

function PrefsProbe() {
  useApplyPrefs();
  return null;
}

describe("useApplyPrefs theme switching guard", () => {
  let rafQueue: Array<{ id: number; cb: FrameRequestCallback }> = [];
  let nextRafId = 1;
  let mediaListeners: Array<() => void> = [];
  let systemDark = false;

  const flushRaf = () => {
    const batch = rafQueue;
    rafQueue = [];
    for (const item of batch) item.cb(performance.now());
  };

  beforeEach(() => {
    rafQueue = [];
    nextRafId = 1;
    mediaListeners = [];
    systemDark = false;
    delete document.documentElement.dataset.theme;
    document.documentElement.classList.remove("theme-switching");
    usePrefs.setState({ theme: "light" });

    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      const id = nextRafId++;
      rafQueue.push({ id, cb });
      return id;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => {
      rafQueue = rafQueue.filter((item) => item.id !== id);
    });
    vi.stubGlobal("matchMedia", () => ({
      get matches() {
        return systemDark;
      },
      addEventListener: (_type: string, fn: () => void) => {
        mediaListeners.push(fn);
      },
      removeEventListener: (_type: string, fn: () => void) => {
        mediaListeners = mediaListeners.filter((item) => item !== fn);
      },
    }));
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    delete document.documentElement.dataset.theme;
    document.documentElement.classList.remove("theme-switching");
  });

  it("adds theme-switching on theme change and removes it after two animation frames", () => {
    render(<PrefsProbe />);
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.classList.contains("theme-switching")).toBe(false);

    act(() => {
      usePrefs.setState({ theme: "dark" });
    });

    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(document.documentElement.classList.contains("theme-switching")).toBe(true);

    act(() => {
      flushRaf();
    });
    expect(document.documentElement.classList.contains("theme-switching")).toBe(true);

    act(() => {
      flushRaf();
    });
    expect(document.documentElement.classList.contains("theme-switching")).toBe(false);
  });

  it("suppresses transitions on system preference changes and cleans up on unmount", () => {
    usePrefs.setState({ theme: "system" });
    const { unmount } = render(<PrefsProbe />);
    expect(document.documentElement.dataset.theme).toBe("light");

    act(() => {
      systemDark = true;
      for (const fn of mediaListeners) fn();
    });

    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(document.documentElement.classList.contains("theme-switching")).toBe(true);

    unmount();
    expect(document.documentElement.classList.contains("theme-switching")).toBe(false);
    expect(rafQueue).toHaveLength(0);
  });
});

describe("B0-2 黑名单可见性与置顶", () => {
  const models = [
    makeModel("old-1", "Old 1"),
    makeModel("mid-2", "Mid 2"),
    makeModel("new-flagship", "New Flagship"),
    makeModel("fav-3", "Fav 3"),
  ];

  it("hidden_models 黑名单让新发旗舰默认可见，且保留当前会话模型与置顶顺序", () => {
    const visibleWithCurrent = filterVisibleModels(models, "old-1", {
      hiddenIds: ["old-1"],
      pinnedIds: ["fav-3", "new-flagship"],
    });
    expect(visibleWithCurrent.map((m) => m.id)).toEqual([
      "fav-3",
      "new-flagship",
      "old-1",
      "mid-2",
    ]);

    const visibleWithoutCurrent = filterVisibleModels(models, undefined, {
      hiddenIds: ["old-1"],
      pinnedIds: ["fav-3"],
    });
    expect(visibleWithoutCurrent.map((m) => m.id)).toEqual(["fav-3", "mid-2", "new-flagship"]);
  });

  it("resolveNewChatChoice 直接感知 modelPrefs 中的黑名单与置顶", () => {
    const provider: ProviderInfo = {
      kind: "claude",
      label: "Claude Code",
      protocol: "Stream",
      available: true,
      version: "1.0",
      models,
      default_model: "old-1",
      auto_compact: {
        mode: "configurable",
        supports_off: true,
        supports_percent: true,
        presets: [],
      },
      native_steer: false,
      native_compact: true,
    };
    const prefs = normalizeModelPrefs({
      by_provider: {},
      hidden_models: { claude: ["old-1", "mid-2"] },
      pinned_models: { claude: ["fav-3"] },
    });
    const resolved = resolveNewChatChoice([provider], prefs, null);
    expect(resolved?.model.id).toBe("fav-3");
  });
});

describe("B0-2 ContextChart 自动压缩红线", () => {
  afterEach(cleanup);

  const sample = (seq: number, used: number, limit: number): ContextSample => ({
    seq,
    ts: 1_700_000_000_000 + seq * 60_000,
    used,
    limit,
    measured: true,
  });

  it("仅在阈值已知且小于上限时绘制虚线压缩参考线", () => {
    const line = (root: HTMLElement) => root.querySelector('line[class*="thresholdLine"]');
    const view = render(
      <ContextChart
        points={[sample(1, 200_000, 1_000_000), sample(2, 600_000, 1_000_000)]}
        peak={600_000}
        compactions={0}
        limit={1_000_000}
        autoCompactThreshold={850_000}
      />,
    );
    expect(line(view.container)).not.toBeNull();
    expect(view.container.querySelector("svg text")).toBeNull();
    expect(screen.getByText("900k")).toBeTruthy();
    view.unmount();

    const nearPeak = render(
      <ContextChart
        points={[
          sample(1, 300_000, 1_048_576),
          sample(2, 554_000, 1_048_576),
          sample(3, 464_000, 1_048_576),
        ]}
        peak={554_000}
        compactions={0}
        limit={1_048_576}
        autoCompactThreshold={512_000}
      />,
    );
    expect(nearPeak.container.querySelector("svg text")).toBeNull();
    expect(line(nearPeak.container)).not.toBeNull();
    expect(screen.getByText("560k")).toBeTruthy();
    nearPeak.unmount();

    const full = render(
      <ContextChart
        points={[sample(1, 200_000, 1_000_000)]}
        peak={200_000}
        compactions={0}
        limit={1_000_000}
        autoCompactThreshold={1_000_000}
      />,
    );
    expect(line(full.container)).toBeNull();
  });
});
