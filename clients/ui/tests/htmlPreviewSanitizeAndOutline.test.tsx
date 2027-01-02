// HTML 预览净化、大纲无障碍语义、双缓冲端口封锁与文件树深层目录回归测试。
// VirtualCodeLines 压缩锚定与 NaN 守卫、二次 load 封锁回退、大纲焦点/combobox/单选语义、
// SVG 实体与属性剥离、FileTree 深层导航。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { OutlineSymbol } from "../src/lib/codeOutline";
import type { FileEntry } from "../src/state/types";
import { CodeOutlinePopover } from "../src/views/workspace/CodeOutlinePopover";
import { FilePreviewHeader } from "../src/views/workspace/FilePreviewHeader";
import { FileTree } from "../src/views/workspace/FileTree";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import {
  MAX_VIRTUAL_SCROLL_PX,
  computeAdjustedLineScrollTop,
  computeLineWindow,
  computeRoughLineScrollTop,
} from "../src/views/workspace/VirtualCodeLines";
import {
  replaceLoneSurrogates,
  stripMetaRefresh,
} from "../src/views/workspace/htmlPreviewTokenizer";
import { sanitizeSvgToDataUrl } from "../src/views/workspace/svgPreviewSanitize";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function makeSymbols(count: number): OutlineSymbol[] {
  return Array.from({ length: count }, (_, idx) => ({
    name: `sym_${idx + 1}`,
    kind: "fn",
    line: (idx + 1) * 10,
    depth: 0,
  }));
}

describe("HTML 预览净化、大纲语义与文件树回归", () => {
  it("stripMetaRefresh 免疫 U+0130 偏移、引号内伪标签、全部 RAWTEXT/RCDATA、未闭合标签与孤立代理项", () => {
    // 1. U+0130 (İ) 后紧接 RAWTEXT + refresh 不发生索引错位
    const turkish =
      'İİİ<script>var a=\'<meta http-equiv="refresh" content="0">\';</script>' +
      '<meta http-equiv="refresh" content="0;url=https://after-turkish.example/">' +
      "<p>safe</p>";
    const turkishOut = stripMetaRefresh(turkish);
    expect(turkishOut).not.toContain("after-turkish.example");
    expect(turkishOut).toContain("<p>safe</p>");
    expect(turkishOut).toContain('var a=\'<meta http-equiv="refresh" content="0">\';');

    // 2. 普通起始标签引号属性内的 <!-- 与 <script> 不破坏词法状态
    const quotedTrick =
      '<div title="<!--"></div>' +
      '<div title="<script>"></div>' +
      '<meta http-equiv="refresh" content="0;url=https://quoted-trick.example/">';
    expect(stripMetaRefresh(quotedTrick)).not.toContain("quoted-trick.example");

    // 3. RAWTEXT/RCDATA 闭合匹配（含 title / xmp / noembed / noframes / noscript / iframe）
    for (const tag of ["title", "xmp", "noembed", "noframes", "noscript", "iframe"]) {
      const sample =
        `<${tag}><meta http-equiv="refresh" content="0;url=https://inside-${tag}.example/"></${tag.toUpperCase()}>` +
        `<meta http-equiv="refresh" content="0;url=https://outside-${tag}.example/">`;
      const out = stripMetaRefresh(sample);
      expect(out).toContain(`inside-${tag}.example`);
      expect(out).not.toContain(`outside-${tag}.example`);
    }

    // 4. 未闭合起始标签立即收敛退出不挂死
    const unclosed = `<div attr="${"x".repeat(500)}`;
    expect(stripMetaRefresh(unclosed)).toBe(unclosed);

    // 5. 孤立代理项替换为 U+FFFD，保留合法代理对
    expect(replaceLoneSurrogates("a\uD800b\uDC00c😀")).toBe("a\uFFFDb\uFFFDc😀");
    expect(
      injectPreviewBridge("<!doctype html><html><head>\uD800</head><body>ok</body></html>"),
    ).toContain("\uFFFD");
  });

  it("VirtualCodeLines 压缩模式 topPx 锚定与 NaN/Infinity 守卫", () => {
    const total = 5_000_000;
    const rowH = 19;
    const viewH = 600;
    const maxScroll = MAX_VIRTUAL_SCROLL_PX - viewH;

    const topWin = computeLineWindow(total, 0, viewH, rowH);
    expect(topWin.topPx).toBe(0);

    const midScroll = Math.round(maxScroll * 0.5);
    const midWin = computeLineWindow(total, midScroll, viewH, rowH);
    const midRenderedH = (midWin.end - midWin.start + 1) * rowH;
    expect(midWin.topPx + midRenderedH + midWin.bottomPx).toBe(MAX_VIRTUAL_SCROLL_PX);
    expect(midWin.topPx).toBeLessThanOrEqual(midScroll);

    const botWin = computeLineWindow(total, maxScroll, viewH, rowH);
    expect(botWin.end).toBe(total - 1);
    expect(botWin.bottomPx).toBe(0);

    expect(computeRoughLineScrollTop(Number.NaN, 10, rowH, viewH)).toBe(0);
    expect(computeRoughLineScrollTop(total, Number.POSITIVE_INFINITY, rowH, viewH)).toBe(0);
    expect(computeAdjustedLineScrollTop(Number.NaN, 100, 20, rowH, viewH)).toBe(100);
    expect(computeAdjustedLineScrollTop(total, 100, Number.NaN, rowH, viewH)).toBe(100);
  });

  it("HtmlDoubleBuffer 二次 load 吊销端口后永久封锁 window.postMessage 双向回退", async () => {
    vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:revoke-test");
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
    document.documentElement.dataset.theme = "light";
    try {
      const view = render(
        <HtmlDoubleBuffer
          title="reload.html"
          html="<h1>demo</h1>"
          onOpenExternal={vi.fn()}
          onCopyLink={vi.fn()}
        />,
      );
      const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
      const postMessage = vi.fn();
      const frameWin = { postMessage } as unknown as Window;
      Object.defineProperty(frame, "contentWindow", { value: frameWin, configurable: true });

      // 首次 load 成功签发端口
      fireEvent.load(frame);
      expect(postMessage).toHaveBeenCalledTimes(1);
      postMessage.mockClear();

      // 二次 load 吊销端口且不得再发 window.postMessage 主题回退
      fireEvent.load(frame);
      expect(postMessage).not.toHaveBeenCalled();

      // 变更主题也不得通过 window.postMessage("*", ...) 回退广播
      act(() => {
        document.documentElement.dataset.theme = "dark";
      });
      expect(postMessage).not.toHaveBeenCalled();

      // 入站 window.message 同样永久拒收
      await act(async () => {
        window.dispatchEvent(
          new MessageEvent("message", {
            source: frameWin,
            data: { type: "mesh-preview-external-link", href: "https://evil.example" },
          }),
        );
        window.dispatchEvent(
          new MessageEvent("message", {
            source: frameWin,
            data: { type: "mesh-preview-local-link", href: "secret.env" },
          }),
        );
      });
      expect(view.queryByText(/外部链接/)).toBeNull();
      expect(view.queryByText(/本地链接/)).toBeNull();
    } finally {
      delete document.documentElement.dataset.theme;
    }
  });

  it("CodeOutlinePopover 保证单选语义、combobox 关联与打开态不抢焦，FilePreviewHeader 关闭大纲焦点回归触发按钮", async () => {
    const syms = makeSymbols(10);
    const anchorRef = { current: document.createElement("div") };
    const view = render(
      <CodeOutlinePopover
        symbols={syms}
        activeLine={30}
        open
        onClose={vi.fn()}
        onSelect={vi.fn()}
        anchorRef={anchorRef}
      />,
    );
    const input = screen.getByRole("combobox", { name: "筛选符号" });
    const listbox = screen.getByRole("listbox", { name: "符号大纲" });
    expect(input.getAttribute("aria-controls")).toBe(listbox.id);
    expect(input.getAttribute("aria-activedescendant")).toBe(`${listbox.id}-opt-2`);

    fireEvent.keyDown(input, { key: "ArrowDown" });
    const selected = screen
      .getAllByRole("option")
      .filter((el) => el.getAttribute("aria-selected") === "true");
    expect(selected).toHaveLength(1);
    expect(input.getAttribute("aria-activedescendant")).toBe(`${listbox.id}-opt-3`);

    // 打开期间 activeLine / symbols 引用变化不得重置 cursor 到 0 或 2
    view.rerender(
      <CodeOutlinePopover
        symbols={[...syms]}
        activeLine={10}
        open
        onClose={vi.fn()}
        onSelect={vi.fn()}
        anchorRef={anchorRef}
      />,
    );
    expect(input.getAttribute("aria-activedescendant")).toBe(`${listbox.id}-opt-3`);
    view.unmount();

    resetMeshState({
      hubId: "hub-1",
      hubs: [testHub("hub-1", "Hub")],
      connection: testConnectedState("hub-1", "Hub"),
    });
    render(
      <FilePreviewHeader
        sessionId="s1"
        filePath="src/a.ts"
        binary={false}
        truncated={false}
        isExternal={false}
        canDiff={false}
        hasRichPreview={false}
        isJson={false}
        prettyJson={false}
        viewMode="source"
        searchOpen={false}
        isFullscreen={false}
        outlineSymbols={makeSymbols(3)}
        onSelectOutline={vi.fn()}
        canCopyAll
        onCopyAll={() => undefined}
        onBack={vi.fn()}
        onExitFullscreen={vi.fn()}
        onEnterFullscreen={vi.fn()}
        onSetViewMode={vi.fn()}
        onTogglePrettyJson={vi.fn()}
        onToggleSearch={vi.fn()}
        onRefresh={vi.fn()}
        onDownload={vi.fn()}
      />,
    );
    const moreBtn = screen.getByRole("button", { name: "更多操作" });
    fireEvent.click(moreBtn);
    fireEvent.click(screen.getByRole("menuitem", { name: "符号大纲" }));
    const opts = await screen.findAllByRole("option");
    await waitFor(() => expect(document.activeElement).toBe(opts[0]));
    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(document.activeElement).toBe(moreBtn));
  });

  it("svgPreviewSanitize 拒绝 <!ENTITY 并剥离 xml:base 与 ping", () => {
    const withEntity =
      '<!DOCTYPE svg [<!ENTITY xxe "boom">]><svg xmlns="http://www.w3.org/2000/svg"><text>&xxe;</text></svg>';
    expect(sanitizeSvgToDataUrl(withEntity)).toBeNull();

    const withBaseAndPing =
      '<svg xmlns="http://www.w3.org/2000/svg" xml:base="https://evil.example/">' +
      '<a href="https://docs.example.com/ok" ping="https://track.example/p"><rect width="1" height="1"/></a>' +
      "</svg>";
    const out = sanitizeSvgToDataUrl(withBaseAndPing);
    expect(out?.startsWith("data:image/svg+xml;base64,")).toBe(true);
    const decoded = atob(out!.slice("data:image/svg+xml;base64,".length));
    expect(decoded).not.toContain("xml:base");
    expect(decoded).not.toContain("evil.example");
    expect(decoded).not.toContain("ping=");
    expect(decoded).not.toContain("track.example");
  });

  it("FileTree 拆分真实结构 depth 与视觉 data-depth，深层目录 aria-level 与方向键导航准确", () => {
    const tree: Record<string, FileEntry[]> = {};
    const expanded: Record<string, boolean> = {};
    let parent = "";
    for (let i = 0; i <= 10; i += 1) {
      const dirPath = parent ? `${parent}/d${i}` : `d${i}`;
      tree[parent] = [
        { name: `d${i}`, path: dirPath, is_dir: true, size: 0 },
        {
          name: `s${i}.ts`,
          path: parent ? `${parent}/s${i}.ts` : `s${i}.ts`,
          is_dir: false,
          size: 12,
        },
      ];
      expanded[dirPath] = true;
      parent = dirPath;
    }
    tree[parent] = [{ name: "leaf.ts", path: `${parent}/leaf.ts`, is_dir: false, size: 8 }];

    render(
      <FileTree
        tree={tree}
        expanded={expanded}
        loadingDir={{}}
        filter={{ dirtyOnly: false, showHidden: true }}
        onToggle={vi.fn()}
        onOpen={vi.fn()}
        onInsert={vi.fn()}
      />,
    );
    const leaf = screen.getByRole("treeitem", { name: /leaf\.ts/ });
    expect(leaf.getAttribute("aria-level")).toBe("12");
    expect(leaf.getAttribute("data-depth")).toBe("8");

    const d10 = screen.getByRole("treeitem", { name: /d10/ });
    expect(d10.getAttribute("aria-level")).toBe("11");
    expect(d10.getAttribute("data-depth")).toBe("8");

    leaf.focus();
    fireEvent.keyDown(leaf, { key: "ArrowLeft" });
    expect(document.activeElement).toBe(d10);
    fireEvent.keyDown(d10, { key: "ArrowRight" });
    expect(document.activeElement).toBe(leaf);
  });
});
