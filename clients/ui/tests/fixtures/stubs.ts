// 测试 DOM 与第三方视图桩：集中提供 matchMedia、PDF TextLayer 与多厂商额度样本。

import { waitFor } from "@testing-library/react";
import { expect, vi } from "vitest";
import { createMockBridge } from "../../src/bridge/mock";
import type { ProviderQuota } from "../../src/protocol";
import { startConnection } from "../../src/state/connection";
import { useCodeReader } from "../../src/state/codeReader";
import { useMesh, type MeshState } from "../../src/state/store";
import { resetMeshState } from "./domain";

/** 重置仓库并挂载 mock 桥，等待首个 Hub 连上且会话就绪。 */
export async function bootMockBridge(opts?: {
  mesh?: Partial<MeshState>;
  minSessions?: number;
  wrapBridge?: (bridge: ReturnType<typeof createMockBridge>) => void;
}) {
  useCodeReader.setState({ scopes: {} });
  if (opts?.mesh) useMesh.setState(opts.mesh);
  else resetMeshState();
  const bridge = createMockBridge();
  opts?.wrapBridge?.(bridge);
  const stop = startConnection(bridge);
  await waitFor(() => {
    expect(useMesh.getState().connection.state).toBe("connected");
    expect(useMesh.getState().sessions.length).toBeGreaterThanOrEqual(opts?.minSessions ?? 1);
  });
  return { bridge, stop, sessions: useMesh.getState().sessions };
}

export function stubMatchMedia(matches = false): void {
  vi.stubGlobal("matchMedia", () => ({
    matches,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }));
}

/** 构造 pdfjs-dist `TextLayer` 替身实现，将文本项逐条渲染为 `<span>`。 */
export function createPdfTextLayerMock() {
  return function (
    this: { render: () => Promise<void>; cancel: () => void },
    opts: { container: HTMLElement; textContentSource: { items: { str: string }[] } },
  ) {
    this.render = async () => {
      for (const item of opts.textContentSource.items) {
        const span = document.createElement("span");
        span.textContent = item.str;
        opts.container.appendChild(span);
      }
    };
    this.cancel = () => undefined;
  };
}

/** 生成用于顶栏与上下文额度测试的标准多厂商额度样本。 */
export function sampleQuotas(resetsAt: number, includeLoggedOutClaude = false): ProviderQuota[] {
  const bucket = (label: string, remaining_percent: number, scope?: string) => ({
    label,
    ...(scope ? { scope } : {}),
    source: "official" as const,
    remaining_percent,
    resets_at: resetsAt,
  });
  return [
    {
      provider: "codex",
      logged_in: true,
      plan_label: "Plus",
      buckets: [bucket("5 小时", 78), bucket("7 天", 36)],
    },
    ...(includeLoggedOutClaude
      ? [{ provider: "claude" as const, logged_in: false, plan_label: null, buckets: [] }]
      : []),
    {
      provider: "agy",
      logged_in: true,
      plan_label: "Antigravity",
      buckets: [
        bucket("Gemini · 5 小时", 84, "gemini"),
        bucket("Claude / GPT · 5 小时", 0, "claude_gpt"),
      ],
    },
  ];
}
