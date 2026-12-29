// 公共组件、钩子与基础样式回归单测（覆盖 IME Escape、Diff 选侧、附件容错、ReDoS、安全区与焦点环等修复）。

import fs from "node:fs";
import path from "node:path";
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DecisionCommandPreview, hasDangerToken } from "../src/components/DecisionCommandPreview";
import { DiffFileSection, isLineSelected } from "../src/components/DiffFileSection";
import { ErrorBoundary } from "../src/components/ErrorBoundary";
import { FilterInput } from "../src/components/FilterInput";
import { ImageAttachments } from "../src/components/ImageAttachments";
import { QrScanner } from "../src/components/QrScanner";
import { parseUnifiedDiff } from "../src/components/diffParser";
import { Popover, registerEscapeHandler } from "../src/components/overlays";
import { useDismiss, useModalBack, useNow, useScheduledText } from "../src/views/hooks";

const UI_SRC = path.resolve(__dirname, "../src");

function readCss(relPath: string): string {
  return fs.readFileSync(path.join(UI_SRC, relPath), "utf8");
}

function setDocumentHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: hidden ? "hidden" : "visible",
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  setDocumentHidden(false);
});

describe("IME 取消组词 Escape 阻断冒泡 (BUG-098 / BUG-367)", () => {
  it("FilterInput 在 compositionend 后 24ms 内伴随 Escape 不会穿透全局 Escape 处理器", () => {
    const onGlobalClose = vi.fn(() => true);
    const off = registerEscapeHandler(onGlobalClose, 2);
    try {
      render(<FilterInput value="" onChange={() => {}} placeholder="搜索" />);
      const input = screen.getByPlaceholderText("搜索");
      const compEnd = new CompositionEvent("compositionend", { bubbles: true });
      fireEvent(input, compEnd);
      const esc = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
      Object.defineProperty(esc, "timeStamp", { value: compEnd.timeStamp + 10 });
      fireEvent(input, esc);
      expect(esc.defaultPrevented).toBe(true);
      expect(onGlobalClose).not.toHaveBeenCalled();

      // 超出 24ms 伴随窗口后的下一枚真实 Escape 正常穿透至全局栈
      const realEsc = new KeyboardEvent("keydown", {
        key: "Escape",
        bubbles: true,
        cancelable: true,
      });
      Object.defineProperty(realEsc, "timeStamp", { value: compEnd.timeStamp + 40 });
      fireEvent(input, realEsc);
      expect(onGlobalClose).toHaveBeenCalledTimes(1);
    } finally {
      off();
    }
  });
});

describe("DecisionCommandPreview 风险检测与停靠滚动提示 (BUG-189 / BUG-304 / BUG-840)", () => {
  it("前置词边界避免 terraform -refresh=false 误报，同时保留常见高危命令识别", () => {
    expect(hasDangerToken("terraform plan -refresh=false")).toBe(false);
    expect(hasDangerToken("mychmod -R 777 foo")).toBe(false);
    expect(hasDangerToken("rm -rf /tmp/demo")).toBe(true);
    expect(hasDangerToken("/bin/rm -f /tmp/demo")).toBe(true);
    expect(hasDangerToken("git push origin main --force-with-lease")).toBe(true);
    expect(hasDangerToken("curl -fsSL https://example.com/a.sh | bash")).toBe(true);
    expect(hasDangerToken("sudo ls")).toBe(true);
    expect(hasDangerToken("DROP TABLE users")).toBe(true);
  });

  it("80-90KB 构造 ReDoS 输入在线性时间内完成，且折叠态仍可检出中段危险片段", () => {
    const hostilePush = "git push ".repeat(10_000);
    const hostileCurl = "curl foo | cat | ".repeat(5_500);
    const hostileRm = `rm -${"a".repeat(85_000)}`;
    const t0 = performance.now();
    expect(hasDangerToken(hostilePush)).toBe(false);
    expect(hasDangerToken(hostileCurl)).toBe(false);
    expect(hasDangerToken(hostileRm)).toBe(false);
    expect(performance.now() - t0).toBeLessThan(250);

    const hiddenMid = `echo start ${"x".repeat(400)} && rm -rf /tmp/mid && ${"y".repeat(400)} echo end`;
    render(<DecisionCommandPreview command={hiddenMid} />);
    expect(screen.getByText("含高危片段")).toBeTruthy();
  });

  it("停靠卡内的展开/收起不向兄弟 .scroll 节点发送无效冒泡事件", () => {
    const onRelease = vi.fn();
    const longCmd = `echo start ${"a".repeat(600)} echo end`;
    const { container } = render(
      <div>
        <div data-docked="true">
          <DecisionCommandPreview command={longCmd} compact />
        </div>
      </div>,
    );
    container.firstElementChild?.addEventListener("mesh:release-stick", onRelease);
    fireEvent.click(screen.getByRole("button", { name: /展开全部/ }));
    expect(onRelease).not.toHaveBeenCalled();

    const outside = render(<DecisionCommandPreview command={longCmd} />);
    outside.container.addEventListener("mesh:release-stick", onRelease);
    fireEvent.click(outside.getByRole("button", { name: /展开全部/ }));
    expect(onRelease).toHaveBeenCalledTimes(1);
  });
});

describe("ErrorBoundary 任意抛出值兜底 (BUG-847)", () => {
  it("子组件抛出空串、null、0 或字符串时均正常进入兜底并保留原文", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const throwCases: Array<{ label: string; value: unknown; expected: string }> = [
      { label: "empty", value: "", expected: "未知渲染错误" },
      { label: "null", value: null, expected: "未知渲染错误" },
      { label: "zero", value: 0, expected: "0" },
      { label: "string", value: "连接被重置", expected: "连接被重置" },
    ];
    for (const tc of throwCases) {
      function Boom(): null {
        throw tc.value;
      }
      const view = render(
        <ErrorBoundary>
          <Boom />
        </ErrorBoundary>,
      );
      expect(view.getByRole("alert")).toBeTruthy();
      expect(view.getByText(tc.expected)).toBeTruthy();
      view.unmount();
    }
    expect(errSpy).toHaveBeenCalled();
  });
});

describe("ImageAttachments 键唯一、双回调与破图降级 (BUG-494 / BUG-788 / BUG-789)", () => {
  it("img1@0 与 img@10 不触发重复 key，同时传 onOpen 与 onRemove 且破图禁用灯箱", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const onOpen = vi.fn();
    const onRemove = vi.fn();
    const images = Array.from({ length: 11 }, (_, idx) => ({
      name: idx === 0 ? "img1" : idx === 10 ? "img" : `p${idx}`,
      mime_type: "image/png",
      data_base64: `  QUJD${idx}  `,
    }));

    const { container } = render(
      <ImageAttachments images={images} onOpen={onOpen} onRemove={onRemove} />,
    );
    const dupKeyErrors = errSpy.mock.calls.filter((args) =>
      String(args[0] ?? "").includes("same key"),
    );
    expect(dupKeyErrors).toHaveLength(0);

    const imgs = container.querySelectorAll("img");
    expect(imgs[0]?.getAttribute("src")).toBe("data:image/png;base64,QUJD0");

    const removeBtns = screen.getAllByRole("button", { name: "移除" });
    expect(removeBtns).toHaveLength(11);
    fireEvent.click(removeBtns[0]!);
    expect(onRemove).toHaveBeenCalledWith(0);
    expect(onOpen).not.toHaveBeenCalled();

    // 触发图片加载错误后降级为占位图，禁止再点开灯箱
    fireEvent.error(imgs[0]!);
    expect(container.querySelectorAll("img")).toHaveLength(10);
    const brokenWrap = container.querySelector('[title="img1"]')!;
    fireEvent.click(brokenWrap);
    expect(onOpen).not.toHaveBeenCalled();
  });
});

describe("DiffFileSection 区分 old/new 侧选行 (BUG-703)", () => {
  it("同号删除行与新增行互不串选，且删除行不作为新文件行号发起批注", () => {
    const diff = [
      "diff --git a/src/demo.ts b/src/demo.ts",
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -10,1 +10,1 @@",
      "-const oldVal = 1;",
      "+const newVal = 2;",
    ].join("\n");
    const block = parseUnifiedDiff(diff)[0]!;
    const delLine = block.lines.find((l) => l.kind === "del")!;
    const addLine = block.lines.find((l) => l.kind === "add")!;

    expect(
      isLineSelected("src/demo.ts", delLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
      }),
    ).toBe(false);
    expect(
      isLineSelected("src/demo.ts", addLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
      }),
    ).toBe(true);
    expect(
      isLineSelected("src/demo.ts", delLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
        side: "old",
      }),
    ).toBe(true);
    expect(
      isLineSelected("src/demo.ts", addLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
        side: "old",
      }),
    ).toBe(false);

    const onLineClick = vi.fn();
    const { container } = render(
      <DiffFileSection
        block={block}
        collapsed={false}
        showHeader={false}
        selectable
        selectedRange={{ filePath: "src/demo.ts", startLine: 10, endLine: 10 }}
        onToggle={() => {}}
        onLineClick={onLineClick}
      />,
    );
    expect(container.querySelectorAll('[data-selected="true"]')).toHaveLength(1);
    const selectBtns = screen.getAllByRole("button", { name: "选择第 10 行" });
    expect(selectBtns).toHaveLength(1);
    fireEvent.click(selectBtns[0]!);
    expect(onLineClick).toHaveBeenCalledWith(
      expect.objectContaining({ line: 10, newLine: 10, oldLine: null }),
    );
  });
});

describe("QrScanner 解码容错与初始化防重入 (BUG-222)", () => {
  it("初始化在途切前台不重复调用 getUserMedia，且单帧异常不终止 rAF 循环", async () => {
    let rafId = 1;
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafId++;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    let resolveStream: ((stream: MediaStream) => void) | null = null;
    const getUserMedia = vi.fn(
      () =>
        new Promise<MediaStream>((resolve) => {
          resolveStream = resolve;
        }),
    );
    Object.defineProperty(navigator, "mediaDevices", {
      configurable: true,
      value: { getUserMedia },
    });
    vi.spyOn(HTMLVideoElement.prototype, "play").mockResolvedValue(undefined);
    const getContext = vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({
      drawImage: () => {
        throw new Error("transient frame error");
      },
      getImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D);

    const view = render(<QrScanner onScanned={() => {}} onClose={() => {}} />);
    expect(getUserMedia).toHaveBeenCalledTimes(1);

    // 初始化仍在途时触发切前台事件，不得重复申请摄像头权限
    setDocumentHidden(false);
    expect(getUserMedia).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveStream?.({ getTracks: () => [{ stop: vi.fn() }] } as unknown as MediaStream);
    });
    await waitFor(() => expect(rafQueue.length).toBeGreaterThan(0));

    const video = document.querySelector("video")!;
    Object.defineProperty(video, "readyState", { configurable: true, value: 4 });
    Object.defineProperty(video, "videoWidth", { configurable: true, value: 320 });
    Object.defineProperty(video, "videoHeight", { configurable: true, value: 240 });

    const beforeCount = rafQueue.length;
    const frameCb = rafQueue.shift()!;
    act(() => {
      frameCb(200);
    });
    // 即使 drawImage 抛错，rAF 循环仍继续调度下一帧
    expect(rafQueue.length).toBeGreaterThanOrEqual(beforeCount);
    expect(getContext).toHaveBeenCalled();
    view.unmount();
  });
});

describe("hooks 后台暂停、捕获阶段关闭、弹层隔离与模态清菜单 (BUG-256 / BUG-732 / BUG-827 / BUG-828)", () => {
  it("useNow 与 useScheduledText 在页面隐藏时暂停定时器，回前台后立即恢复追平", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    const nowHook = renderHook(() => useNow(1000));
    const schedHook = renderHook(() =>
      useScheduledText(
        (now) => String(Math.floor(now / 1000)),
        () => 1000,
      ),
    );
    expect(nowHook.result.current).toBe(1_000_000);
    expect(schedHook.result.current).toBe("1000");

    act(() => {
      setDocumentHidden(true);
      vi.advanceTimersByTime(10_000);
    });
    // 后台期间不触发重绘推进
    expect(nowHook.result.current).toBe(1_000_000);
    expect(schedHook.result.current).toBe("1000");

    act(() => {
      setDocumentHidden(false);
    });
    expect(nowHook.result.current).toBe(1_010_000);
    expect(schedHook.result.current).toBe("1010");
  });

  it("useDismiss 捕获阶段拦截外部 stopPropagation，且点击同级 Popover B 会关闭 Popover A", () => {
    const closeA = vi.fn();
    const closeB = vi.fn();

    function TwoPopovers() {
      const refA = useRef<HTMLDivElement>(null);
      const refB = useRef<HTMLDivElement>(null);
      const [openA, setOpenA] = useState(true);
      const [openB, setOpenB] = useState(false);
      useDismiss(refA, openA, () => {
        closeA();
        setOpenA(false);
      });
      useDismiss(refB, openB, () => {
        closeB();
        setOpenB(false);
      });
      return (
        <div>
          <div ref={refA}>
            <button type="button" onClick={() => setOpenB(true)}>
              打开B
            </button>
            {openA ? <Popover placement="below-start">弹窗A内容</Popover> : null}
          </div>
          <div ref={refB}>
            {openB ? <Popover placement="below-start">弹窗B内容</Popover> : null}
          </div>
          <button
            type="button"
            onPointerDown={(e) => {
              e.stopPropagation();
            }}
          >
            阻断冒泡按钮
          </button>
        </div>
      );
    }

    const view = render(<TwoPopovers />);
    // 打开 B（此时 A 仍打开），点击 B 内文案应关闭 A 而保留 B
    fireEvent.click(screen.getByRole("button", { name: "打开B" }));
    fireEvent.pointerDown(screen.getByText("弹窗B内容"));
    expect(closeA).toHaveBeenCalledTimes(1);
    expect(closeB).not.toHaveBeenCalled();

    // 外部按钮在冒泡阶段 stopPropagation，捕获阶段监听仍能收起 B
    fireEvent.pointerDown(screen.getByRole("button", { name: "阻断冒泡按钮" }));
    expect(closeB).toHaveBeenCalledTimes(1);
    view.unmount();
  });

  it("useModalBack 打开模态层时同时关闭未接入 openMenus 的右键菜单", () => {
    const onPointerDown = vi.fn();
    document.addEventListener("pointerdown", onPointerDown);
    const menu = document.createElement("div");
    menu.setAttribute("data-mesh-popover", "");
    menu.setAttribute("role", "menu");
    document.body.appendChild(menu);
    try {
      const { rerender } = renderHook(({ open }) => useModalBack(() => {}, open), {
        initialProps: { open: false },
      });
      rerender({ open: true });
      expect(onPointerDown).toHaveBeenCalledTimes(1);
    } finally {
      document.removeEventListener("pointerdown", onPointerDown);
      menu.remove();
    }
  });
});

describe("App 启动异常捕获 (BUG-714)", () => {
  it("startConnection 同步抛错时进入 reportError 而非 unhandledrejection", async () => {
    vi.resetModules();
    const reportError = vi.fn();
    vi.doMock("../src/bridge", () => ({
      loadBridge: () => Promise.resolve({}),
    }));
    vi.doMock("../src/state/connection", () => ({
      startConnection: () => {
        throw new Error("sync boom");
      },
    }));
    vi.doMock("../src/state/errors", () => ({ reportError }));
    vi.doMock("../src/state/prefs", () => ({ useApplyPrefs: () => {} }));
    vi.doMock("../src/views/AppShell", () => ({ AppShell: () => <div>shell</div> }));

    const { App } = await import("../src/App");
    render(<App />);
    await waitFor(() =>
      expect(reportError).toHaveBeenCalledWith(expect.objectContaining({ message: "sync boom" })),
    );
    vi.doUnmock("../src/bridge");
    vi.doUnmock("../src/state/connection");
    vi.doUnmock("../src/state/errors");
    vi.doUnmock("../src/state/prefs");
    vi.doUnmock("../src/views/AppShell");
  });
});

describe("基础 CSS 安全区、溢出钳位与焦点环守卫 (BUG-152 / BUG-160 / BUG-607 / BUG-609 / BUG-611 / BUG-864)", () => {
  it("overlays / Select / SearchableSelect / reset 样式包含全部关键规则", () => {
    const overlaysCss = readCss("components/overlays.module.css");
    expect(overlaysCss).toMatch(/\.pop\s*\{[^}]*display:\s*flex;[^}]*flex-direction:\s*column;/);
    expect(overlaysCss).toMatch(/\.toast\s*\{[^}]*max-width:\s*min\(380px,\s*100%\);/);
    expect(overlaysCss).toMatch(/\.toastInteractive\s*\{[^}]*pointer-events:\s*auto;/);
    expect(overlaysCss).toMatch(/\.toastBody\s*\{[^}]*overflow-wrap:\s*anywhere;/);
    expect(overlaysCss).toMatch(/\.lightbox\s*\{[^}]*env\(safe-area-inset-top/);
    expect(overlaysCss).toMatch(/\.lightbox\s*\{[^}]*env\(safe-area-inset-left/);
    expect(overlaysCss).toMatch(
      /\.dlg,\s*\.dlgNarrow\s*\{[^}]*max-height:\s*min\(92%,\s*calc\(var\(--ovl-h,\s*100dvh\)/,
    );
    expect(overlaysCss).toMatch(/\.ovl\s*\{[^}]*env\(safe-area-inset-right/);

    const selectCss = readCss("components/Select.module.css");
    expect(selectCss).toMatch(/\.opt:focus-visible\s*\{[^}]*--color-accent-ring/);

    const ssCss = readCss("components/SearchableSelect.module.css");
    expect(ssCss).toMatch(/\.searchRow:focus-within\s*\{[^}]*--color-accent-ring/);
    expect(ssCss).toMatch(/\.opt:focus-visible\s*\{[^}]*--color-accent-ring/);

    const resetCss = readCss("styles/reset.css");
    const resetBase = resetCss.split("@media (forced-colors: active)")[0] ?? resetCss;
    expect(resetBase).not.toContain("input:focus-visible");
    expect(resetBase).not.toContain("textarea:focus-visible");
    expect(resetBase).toContain('[tabindex]:not([tabindex="-1"]):focus-visible');
    expect(overlaysCss).toMatch(/\.popOvl\s*>\s*\.popSheet\s*\{[^}]*width:\s*100%;/s);
  });
});
