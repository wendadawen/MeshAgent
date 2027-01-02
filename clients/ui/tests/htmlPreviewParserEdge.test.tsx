// HTML 预览词法器与双缓冲边界回归：覆盖 HTML5 标签边界、<script> 完整状态机、
// 外来内容集成点与 breakout、CodeOutlinePopover StrictMode 聚焦、HtmlDoubleBuffer 竞态与超大行号收敛。

import { StrictMode } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { OutlineSymbol } from "../src/lib/codeOutline";
import { CodeOutlinePopover } from "../src/views/workspace/CodeOutlinePopover";
import { FilePreviewHeader } from "../src/views/workspace/FilePreviewHeader";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import {
  MAX_VIRTUAL_SCROLL_PX,
  VirtualCodeLines,
  computeLineWindow,
  computeRoughLineScrollTop,
} from "../src/views/workspace/VirtualCodeLines";
import { skipScriptData } from "../src/views/workspace/htmlPreviewLexer";
import { parseOpenTag, stripMetaRefresh } from "../src/views/workspace/htmlPreviewTokenizer";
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

describe("HTML 预览 HTML5 词法器边界与线性扫描", () => {
  it("parseOpenTag 按 HTML5 §13.2.5.8 保留非字母符号，阻断 <script.a>/<style!>/<title$> 等吞噬 refresh", () => {
    expect(parseOpenTag("<script.a>", 0)?.name).toBe("script.a");
    expect(parseOpenTag("<style!>", 0)?.name).toBe("style!");
    expect(parseOpenTag("<title$>", 0)?.name).toBe("title$");
    expect(parseOpenTag("<xmp!>", 0)?.name).toBe("xmp!");
    expect(parseOpenTag("<iframe.x>", 0)?.name).toBe("iframe.x");

    for (const fake of ["script.a", "style!", "title$", "xmp!", "iframe.x"]) {
      const payload = `<${fake}><meta http-equiv="refresh" content="0;url=https://bad-${fake.replace(/[^a-z]/g, "")}.example/">`;
      expect(stripMetaRefresh(payload)).not.toContain(".example/");
    }
  });

  it("<script> 完整实现 data/escaped/double-escaped 状态机并线性处理 100KB+ 与急闭注释载荷", () => {
    const bypass =
      '<script><!--<script></script><title></script><meta http-equiv="refresh" content="0;url=https://escaped-bypass.example/"><p>ok</p>';
    const out = stripMetaRefresh(bypass);
    expect(out).not.toContain("escaped-bypass.example");
    expect(out).toContain("<p>ok</p>");

    const nestedDash =
      '<script><!--<script>--></script><meta http-equiv="refresh" content="0;url=https://dash-exit.example/">';
    expect(stripMetaRefresh(nestedDash)).not.toContain("dash-exit.example");

    const bigPayload =
      `<script><!--${"x".repeat(120_000)}<script></script><title></script>` +
      '<meta http-equiv="refresh" content="0;url=https://big-payload.example/"><span>done</span>';
    const bigOut = stripMetaRefresh(bigPayload);
    expect(bigOut).not.toContain("big-payload.example");
    expect(bigOut).toContain("<span>done</span>");

    for (const abrupt of ["<!-->", "<!--->"]) {
      const payload =
        `<script>${abrupt}<script></script>` +
        '<meta http-equiv="refresh" content="0;url=https://abrupt-script.example/">';
      expect(stripMetaRefresh(payload)).not.toContain("abrupt-script.example");
    }

    const doubleNested =
      '<script><!--<script>--><meta http-equiv="refresh" content="0;url=https://inside-escaped.example/"></script>' +
      '<meta http-equiv="refresh" content="0;url=https://after-escaped.example/">';
    const nestedOut = stripMetaRefresh(doubleNested);
    expect(nestedOut).toContain("inside-escaped.example");
    expect(nestedOut).not.toContain("after-escaped.example");

    const dashes = `<script><!--${"-".repeat(120_000)}</script>`;
    const lts = `<script><!--${"<".repeat(120_000)}</script>`;
    const t0 = performance.now();
    expect(skipScriptData(dashes, 8)).toBe(dashes.length);
    expect(skipScriptData(lts, 8)).toBe(lts.length);
    expect(performance.now() - t0).toBeLessThan(1000);
  });

  it("<svg>/<math> 外来内容完整处理自闭合、集成点、breakout 标签、大小写敏感 CDATA 与 HTML special 屏障", () => {
    const cases = [
      '<svg><title/></svg><meta http-equiv="refresh" content="0;url=https://svg-title.example/">',
      '<svg><script/></svg><meta http-equiv="refresh" content="0;url=https://svg-script.example/">',
      '<svg><style/></svg><meta http-equiv="refresh" content="0;url=https://svg-style.example/">',
      '<math><style/></math><meta http-equiv="refresh" content="0;url=https://math-style.example/">',
      '<svg><title></svg><meta http-equiv="refresh" content="0;url=https://svg-unclosed.example/">',
      '<svg><svg><title/></svg></svg><meta http-equiv="refresh" content="0;url=https://svg-nested.example/">',
      '<svg><foreignObject><meta http-equiv="refresh" content="0;url=https://svg-fo.example/"></foreignObject></svg>',
      '<svg><foreignObject><script>var x="</svg><style>";</script><meta http-equiv="refresh" content="0;url=https://fo-script.example/"></foreignObject></svg>',
      '<svg><desc><meta http-equiv="refresh" content="0;url=https://svg-desc.example/"></desc></svg>',
      '<svg><title><meta http-equiv="refresh" content="0;url=https://svg-title-int.example/"></title></svg>',
      '<math><mtext><meta http-equiv="refresh" content="0;url=https://math-mtext.example/"></mtext></math>',
      '<math><annotation-xml encoding="text/html"><meta http-equiv="refresh" content="0;url=https://math-ann-html.example/"></annotation-xml></math>',
      '<math><annotation-xml encoding="APPLICATION/XHTML+XML"><script>var s="</math><xmp>";</script><meta http-equiv="refresh" content="0;url=https://math-ann-xhtml.example/"></annotation-xml></math>',
      '<svg><div></div><meta http-equiv="refresh" content="0;url=https://breakout-div.example/">',
      '<svg><font color="red"><meta http-equiv="refresh" content="0;url=https://breakout-font.example/">',
      '<svg><p><style>a{}</style><meta http-equiv="refresh" content="0;url=https://breakout-p.example/">',
      '<svg><![CDATA[></svg><style>]]></svg><meta http-equiv="refresh" content="0;url=https://svg-cdata.example/">',
      '<math><![CDATA[></math><xmp>]]></math><meta http-equiv="refresh" content="0;url=https://math-cdata.example/">',
      '<math><annotation-xml encoding="text/plain" encoding="text/html"><style><meta http-equiv="refresh" content="0;url=https://dup-enc.example/"></style></annotation-xml></math>',
      '<math><annotation-xml encoding=" text/html "><style><meta http-equiv="refresh" content="0;url=https://pad-enc.example/"></style></annotation-xml></math>',
      '<svg><foreignObject></svg><meta http-equiv="refresh" content="0;url=https://cross-pop.example/">',
      '<svg><svg><foreignObject><svg></foreignObject><meta http-equiv="refresh" content="0;url=https://nested-pop.example/"></svg></svg>',
    ];
    for (const html of cases) {
      expect(stripMetaRefresh(html)).not.toContain(".example/");
    }

    const keepLit =
      "<svg><foreignObject><script>var keep = \"<meta http-equiv='refresh' content='0'>\";</script></foreignObject></svg>" +
      '<meta http-equiv="refresh" content="0;url=https://outer-after-fo.example/">';
    const keepOut = stripMetaRefresh(keepLit);
    expect(keepOut).toContain("var keep = ");
    expect(keepOut).not.toContain("outer-after-fo.example");

    expect(
      stripMetaRefresh(
        '<meta http-equiv="&tab;refresh" content="0;url=https://lower-tab.example/">',
      ),
    ).toContain("lower-tab.example");
    expect(
      stripMetaRefresh(
        '<meta http-equiv="&Tab;refresh" content="0;url=https://upper-tab.example/">',
      ),
    ).not.toContain("upper-tab.example");

    const brBreakout =
      '<svg></br><style><meta http-equiv="refresh" content="0;url=https://br-in-style.example/"></style>' +
      '<meta http-equiv="refresh" content="0;url=https://br-after.example/">';
    const brOut = stripMetaRefresh(brBreakout);
    expect(brOut).toContain("br-in-style.example");
    expect(brOut).not.toContain("br-after.example");

    const pBreakout =
      '<math></p><xmp><meta http-equiv="refresh" content="0;url=https://p-in-xmp.example/"></xmp>' +
      '<meta http-equiv="refresh" content="0;url=https://p-after.example/">';
    const pOut = stripMetaRefresh(pBreakout);
    expect(pOut).toContain("p-in-xmp.example");
    expect(pOut).not.toContain("p-after.example");

    const blockedSpecial =
      '<svg><foreignObject><div></svg><style><meta http-equiv="refresh" content="0;url=https://blocked-in-style.example/"></style>' +
      '<meta http-equiv="refresh" content="0;url=https://blocked-after.example/">';
    const outSpecial = stripMetaRefresh(blockedSpecial);
    expect(outSpecial).toContain("blocked-in-style.example");
    expect(outSpecial).not.toContain("blocked-after.example");
  });

  it("RAWTEXT 与 <script> 闭合标签跳过属性值引号内的 '>'", () => {
    const scriptQuotedClose =
      '<script></script foo="><style>"><meta http-equiv="refresh" content="0;url=https://script-q.example/">';
    expect(stripMetaRefresh(scriptQuotedClose)).not.toContain("script-q.example");

    const styleQuotedClose =
      '<style></style foo="><xmp>"><meta http-equiv="refresh" content="0;url=https://style-q.example/">';
    expect(stripMetaRefresh(styleQuotedClose)).not.toContain("style-q.example");

    const titleQuotedClose =
      "<title></title data-x='><textarea>'><meta http-equiv='refresh' content='0;url=https://title-q.example/'>";
    expect(stripMetaRefresh(titleQuotedClose)).not.toContain("title-q.example");
  });
});

describe("预览大纲、双缓冲竞态与超大行号收敛", () => {
  it("CodeOutlinePopover 在 StrictMode 双执行下仍能完成初始聚焦，且打开态更新不抢焦", async () => {
    const syms = makeSymbols(10);
    const anchorRef = { current: document.createElement("div") };
    const view = render(
      <StrictMode>
        <CodeOutlinePopover
          symbols={syms}
          activeLine={20}
          open
          onClose={vi.fn()}
          onSelect={vi.fn()}
          anchorRef={anchorRef}
        />
      </StrictMode>,
    );
    const input = screen.getByRole("combobox", { name: "筛选符号" });
    await waitFor(() => expect(document.activeElement).toBe(input));

    fireEvent.keyDown(input, { key: "ArrowDown" });
    const list = screen.getByRole("listbox", { name: "符号大纲" });
    expect(input.getAttribute("aria-activedescendant")).toBe(`${list.id}-opt-2`);

    view.rerender(
      <StrictMode>
        <CodeOutlinePopover
          symbols={[...syms]}
          activeLine={50}
          open
          onClose={vi.fn()}
          onSelect={vi.fn()}
          anchorRef={anchorRef}
        />
      </StrictMode>,
    );
    expect(input.getAttribute("aria-activedescendant")).toBe(`${list.id}-opt-2`);
  });

  it("FilePreviewHeader 同文件刷新后 showOutline 变 false 时立即复位且不再弹回", async () => {
    resetMeshState({
      hubId: "hub-1",
      hubs: [testHub("hub-1", "Hub")],
      connection: testConnectedState("hub-1", "Hub"),
    });
    const baseProps = {
      sessionId: "s1",
      filePath: "src/a.ts",
      binary: false,
      truncated: false,
      size: 0,
      isExternal: false,
      canDiff: false,
      hasRichPreview: false,
      isJson: false,
      prettyJson: false,
      viewMode: "source" as const,
      searchOpen: false,
      isFullscreen: false,
      onSelectOutline: vi.fn(),
      canCopyAll: true,
      onCopyAll: vi.fn(),
      onBack: vi.fn(),
      onExitFullscreen: vi.fn(),
      onEnterFullscreen: vi.fn(),
      onSetViewMode: vi.fn(),
      onTogglePrettyJson: vi.fn(),
      onToggleSearch: vi.fn(),
      onRefresh: vi.fn(),
      onDownload: vi.fn(),
    };
    const view = render(<FilePreviewHeader {...baseProps} outlineSymbols={makeSymbols(3)} />);
    fireEvent.click(screen.getByRole("button", { name: "更多操作" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "符号大纲" }));
    expect(await screen.findByRole("listbox", { name: "符号大纲" })).toBeTruthy();

    view.rerender(<FilePreviewHeader {...baseProps} outlineSymbols={[]} />);
    expect(screen.queryByRole("listbox", { name: "符号大纲" })).toBeNull();
    view.rerender(<FilePreviewHeader {...baseProps} outlineSymbols={makeSymbols(3)} />);
    expect(screen.queryByRole("listbox", { name: "符号大纲" })).toBeNull();
  });

  it("HtmlDoubleBuffer 丢弃已替换旧槽位的迟到 load，并在 standby 二次 load 时保留旧帧", async () => {
    let seq = 0;
    const released: string[] = [];
    vi.spyOn(URL, "createObjectURL").mockImplementation(() => `blob:slot-${++seq}`);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation((u) => {
      released.push(u);
    });

    // 1. 报错释放槽位后的迟到 load 不得调用 postMessage
    const staleView = render(
      <HtmlDoubleBuffer
        title="stale.html"
        html="<h1>V1</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const staleFrame = staleView.container.querySelector("iframe") as HTMLIFrameElement;
    const postStale = vi.fn();
    Object.defineProperty(staleFrame, "contentWindow", {
      value: { postMessage: postStale },
      configurable: true,
    });
    act(() => {
      staleFrame.dispatchEvent(new Event("error", { bubbles: false }));
    });
    expect(staleView.container.querySelector("iframe")).toBeNull();
    fireEvent.load(staleFrame);
    expect(postStale).not.toHaveBeenCalled();
    staleView.unmount();

    // 2. standby 帧二次 load 取消挂起切屏并保留旧帧
    const view = render(
      <HtmlDoubleBuffer
        title="buf.html"
        html="<h1>V1</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const frame1 = view.container.querySelector(
      'iframe[data-buffer-role="active"]',
    ) as HTMLIFrameElement;
    let frame1Port: MessagePort | null = null;
    Object.defineProperty(frame1, "contentWindow", {
      value: {
        postMessage: vi.fn((msg: unknown, _o?: string, t?: Transferable[]) => {
          if (
            msg &&
            typeof msg === "object" &&
            "type" in msg &&
            msg.type === "mesh-preview-init-port"
          ) {
            frame1Port = (t?.[0] as MessagePort | undefined) ?? null;
          }
        }),
      },
      configurable: true,
    });
    fireEvent.load(frame1);
    await act(async () => {
      frame1Port!.postMessage({ type: "mesh-preview-scroll", x: 0, y: 120 });
      await new Promise<void>((resolve) => {
        const ch = new MessageChannel();
        ch.port1.onmessage = () => {
          ch.port1.close();
          ch.port2.close();
          resolve();
        };
        ch.port2.postMessage(null);
      });
    });

    view.rerender(
      <HtmlDoubleBuffer
        title="buf.html"
        html="<h1>V2</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const standby = view.container.querySelector(
      'iframe[data-buffer-role="standby"]',
    ) as HTMLIFrameElement;
    Object.defineProperty(standby, "contentWindow", {
      value: { postMessage: vi.fn() },
      configurable: true,
    });
    fireEvent.load(standby);
    fireEvent.load(standby);
    expect(
      view.container.querySelector('iframe[data-buffer-role="active"]')?.getAttribute("src"),
    ).toBe("blob:slot-2");
    expect(view.container.querySelector('iframe[data-buffer-role="standby"]')).toBeNull();
    expect(released).toContain("blob:slot-3");
    expect(released).not.toContain("blob:slot-2");
  });

  it("VirtualCodeLines 在 20M–200M 行 × 64px 极端压缩下收敛且无振荡", () => {
    for (const total of [20_000_000, 200_000_000]) {
      const top = computeRoughLineScrollTop(total, total, 64, 600);
      expect(Number.isFinite(top)).toBe(true);
      expect(top).toBeLessThanOrEqual(MAX_VIRTUAL_SCROLL_PX - 600);
      const win = computeLineWindow(total, top, 600, 64);
      expect(win.end).toBe(total - 1);
      expect(win.bottomPx).toBe(0);
    }

    const lines = Array.from({ length: 250 }, (_, i) => `line ${i + 1}`);
    const view = render(
      <VirtualCodeLines
        filePath="big.log"
        lines={lines}
        sourceLength={2000}
        lang={null}
        targetLine={220}
        endLine={220}
        jumpTick={1}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    expect(view.container.querySelector("[data-code-line]")).toBeTruthy();
  });
});
