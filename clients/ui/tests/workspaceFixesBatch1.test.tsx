// Batch 1 工作区预览与审阅缺陷回归测试：HTML 沙箱/BiDi/代理对、CSV/路径解析、虚拟代码行、JSON/SVG/PDF 预览态与批注重置。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { FileContent } from "../src/state/types";
import { fileExt, fileName, parseDelimited } from "../src/views/workspace/filePreviewHelpers";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import {
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
} from "../src/views/workspace/HtmlDoubleBuffer";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { computeLineWindow, VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";
import { ReviewBatchDock, ReviewSelectionBar } from "../src/views/workspace/ReviewQuoteBar";
import {
  addReviewAnnotation,
  clearReviewAnnotations,
  useReviewAnnotations,
} from "../src/state/reviewAnnotations";

function makeFile(path: string, content: string, overrides?: Partial<FileContent>): FileContent {
  return {
    path,
    content,
    binary: false,
    truncated: false,
    size: content.length,
    mime_type: null,
    data_base64: null,
    ...overrides,
  };
}

describe("Batch 1: filePreviewHelpers / HtmlDoubleBuffer / VirtualCodeLines", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("BUG-129/817/818: fileExt 与 fileName 支持 Windows 反斜杠并忽略隐藏点文件首位点号", () => {
    expect(fileName("C:\\Users\\dev\\docs\\README.md")).toBe("README.md");
    expect(fileExt("C:\\Users\\dev\\docs\\README.md")).toBe("md");
    expect(fileExt(".json")).toBe("");
    expect(fileExt(".csv")).toBe("");
    expect(fileExt("/repo/.eslintrc.json")).toBe("json");
    expect(fileExt("C:\\repo\\.hidden\\Makefile")).toBe("makefile");
  });

  it("BUG-031/601: parseDelimited 忽略非引号字段中段双引号并支持旧 CR 换行", () => {
    const midQuote = parseDelimited('item,price\nMonitor 27",300\nKeyboard,100', ",");
    expect(midQuote).toEqual([
      ["item", "price"],
      ['Monitor 27"', "300"],
      ["Keyboard", "100"],
    ]);
    const crOnly = parseDelimited("a,b\r1,2\r3,4", ",");
    expect(crOnly).toEqual([
      ["a", "b"],
      ["1", "2"],
      ["3", "4"],
    ]);
  });

  it("BUG-872/590/591: HTML 预览拒绝 BiDi 控制符，桥接注入 CSP 且在 window 捕获点击", () => {
    expect(sanitizeLocalPreviewHref("invoice_\u202Efdp.exe")).toBeNull();
    expect(sanitizeLocalPreviewHref("docs/readme.md")).toBe("docs/readme.md");
    expect(sanitizeExternalPreviewUrl("https://example.com/\u202Epath")).toBe(
      "https://example.com/path",
    );
    const injected = injectPreviewBridge(
      "<!doctype html><html><head></head><body>hi</body></html>",
    );
    expect(injected).toContain("base-uri 'none'");
    expect(injected).toContain('window.addEventListener("click",interceptNav,true)');
    expect(injected).toContain('window.addEventListener("auxclick"');
    expect(injected).toContain("mesh-preview-init-port");
  });

  it("BUG-841/842: computeLineWindow 拦截 NaN 且大文件骤缩时不返回 start > end", () => {
    const shrunk = computeLineWindow(300, 99999, 400, 20);
    expect(shrunk.start).toBeLessThanOrEqual(shrunk.end);
    expect(shrunk.end).toBe(299);

    const nanWin = computeLineWindow(500, Number.NaN, Number.NaN, Number.NaN);
    expect(Number.isFinite(nanWin.start)).toBe(true);
    expect(Number.isFinite(nanWin.end)).toBe(true);
    expect(nanWin.start).toBe(0);
    expect(nanWin.end).toBeGreaterThanOrEqual(0);
  });

  it("BUG-402/822/843: VirtualCodeLines 忽略负 targetLine 并在切会话时清空行选区", () => {
    const { rerender, container } = render(
      <VirtualCodeLines
        sessionId="s1"
        filePath="a.ts"
        lines={["l1", "l2", "l3", "l4"]}
        sourceLength={12}
        lang="ts"
        targetLine={-5}
        endLine={3}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey="0:0"
      />,
    );
    expect(container.querySelectorAll('[class*="codeLineHit"]').length).toBe(0);
    fireEvent.click(container.querySelector('button[aria-label="选择第 2 行"]')!);
    expect(container.querySelector('[aria-label="选行引用与批注"]')).not.toBeNull();

    rerender(
      <VirtualCodeLines
        sessionId="s2"
        filePath="a.ts"
        lines={["l1", "l2", "l3", "l4"]}
        sourceLength={12}
        lang="ts"
        targetLine={-5}
        endLine={3}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey="0:0"
      />,
    );
    expect(container.querySelector('[aria-label="选行引用与批注"]')).toBeNull();
  });

  it("BUG-267: ReviewSelectionBar 切换选区时重置未提交批注草稿", () => {
    const { rerender, getByText, queryByPlaceholderText } = render(
      <ReviewSelectionBar
        sessionId="s1"
        selection={{ path: "a.ts", startLine: 1, endLine: 2 }}
        onClear={vi.fn()}
      />,
    );
    fireEvent.click(getByText("添加批注"));
    const input = queryByPlaceholderText(/输入行内审查批注/) as HTMLInputElement;
    fireEvent.change(input, { target: { value: "旧文件草稿" } });
    expect(input.value).toBe("旧文件草稿");

    rerender(
      <ReviewSelectionBar
        sessionId="s1"
        selection={{ path: "b.ts", startLine: 5, endLine: 6 }}
        onClear={vi.fn()}
      />,
    );
    expect(queryByPlaceholderText(/输入行内审查批注/)).toBeNull();
  });

  it("BUG-738: 归档会话禁用 ReviewBatchDock 汇总回流按钮且不清空批注", async () => {
    const stop = startConnection(createMockBridge());
    await waitFor(() => expect(useMesh.getState().sessions.length).toBeGreaterThan(0));
    const base = useMesh.getState().sessions[0]!;
    const hubId = useMesh.getState().hubId;
    useMesh.setState({
      sessions: [{ ...base, id: "s-arch", archived: true }],
    });
    try {
      clearReviewAnnotations("s-arch", hubId);
      addReviewAnnotation({
        sessionId: "s-arch",
        hubId,
        path: "a.ts",
        startLine: 1,
        endLine: 1,
        note: "重要批注",
      });
      const { getByRole } = render(<ReviewBatchDock sessionId="s-arch" />);
      const btn = getByRole("button", { name: "一键汇总回流输入框" }) as HTMLButtonElement;
      expect(btn.disabled).toBe(true);
      clearReviewAnnotations("s-arch", hubId);
    } finally {
      stop();
    }
  });

  it("BUG-819/820/595/599: FilePreviewPane 正确处理损坏 JSON、空 CSV、坏 PDF 与二进制 SVG", async () => {
    const stop = startConnection(createMockBridge());
    await waitFor(() => expect(useMesh.getState().sessions.length).toBeGreaterThan(0));
    const sid = useMesh.getState().sessions[0]!.id;
    try {
      const badJson = render(
        <FilePreviewPane
          sessionId={sid}
          file={makeFile("broken.json", "{bad")}
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );
      const fmtBtn = badJson.getByRole("button", { name: "格式化" }) as HTMLButtonElement;
      expect(fmtBtn.disabled).toBe(true);
      badJson.unmount();

      const emptyCsv = render(
        <FilePreviewPane
          sessionId={sid}
          file={makeFile("empty.csv", "")}
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );
      expect(emptyCsv.queryByRole("button", { name: "源码" })).toBeNull();
      emptyCsv.unmount();

      const badPdf = render(
        <FilePreviewPane
          sessionId={sid}
          file={makeFile("bad.pdf", "", {
            binary: true,
            mime_type: "application/pdf",
            data_base64: "!!!invalid!!!",
          })}
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );
      await waitFor(() => expect(badPdf.getByText(/PDF 文件数据无效/)).toBeTruthy());
      badPdf.unmount();

      const binSvg = render(
        <FilePreviewPane
          sessionId={sid}
          file={makeFile("icon.svg", "", {
            binary: true,
            mime_type: "image/svg+xml",
            data_base64: btoa("<svg xmlns='http://www.w3.org/2000/svg'></svg>"),
          })}
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );
      expect(binSvg.queryByRole("button", { name: "源码" })).toBeNull();
      binSvg.unmount();
    } finally {
      stop();
    }
  });

  it("BUG-030/821: FilePreviewPane 经 jumpTick 跳转时关闭已打开搜索条", async () => {
    const stop = startConnection(createMockBridge());
    await waitFor(() => expect(useMesh.getState().sessions.length).toBeGreaterThan(0));
    const sid = useMesh.getState().sessions[0]!.id;
    try {
      const file = makeFile("demo.html", "<div>alpha</div>\n<div>beta</div>\n");
      const view = render(
        <FilePreviewPane
          sessionId={sid}
          file={file}
          jumpTick={0}
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );
      fireEvent.click(view.getByTitle("文件内搜索"));
      expect(view.getByLabelText("在文件内查找")).toBeTruthy();

      await act(async () => {
        view.rerender(
          <FilePreviewPane
            sessionId={sid}
            file={file}
            highlightLine={2}
            jumpTick={1}
            onBack={vi.fn()}
            onRefresh={vi.fn()}
          />,
        );
      });
      expect(view.queryByLabelText("在文件内查找")).toBeNull();
    } finally {
      stop();
    }
  });
});

// 保留类型引用检查（避免未用导出警告）。
export type { useReviewAnnotations };
