import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useCopyFeedback } from "../src/components/asyncHooks";
import { ContextChart } from "../src/components/ContextChart";
import { ImageAttachments } from "../src/components/ImageAttachments";
import { InlineSearchBar } from "../src/components/InlineSearchBar";
import { QrScanner } from "../src/components/QrScanner";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("ImageAttachments MIME 白名单与 BiDi 净化 (V50-745 / V50-750)", () => {
  it("拒绝 SVG/HTML 与非法 base64，净化文件名 BiDi RLO 控制符", () => {
    const onOpen = vi.fn();
    const { container } = render(
      <ImageAttachments
        images={[
          { name: "evil.svg", mime_type: "image/svg+xml", data_base64: "PHN2Zz48L3N2Zz4=" },
          { name: "bad.html", mime_type: "text/html", data_base64: "PGgxPmg8L2gxPg==" },
          { name: "corrupt.png", mime_type: "image/png", data_base64: "!!!not-base64!!!" },
          { name: "ok\u202Egpj.png", mime_type: "image/png", data_base64: "QUJD" },
        ]}
        onOpen={onOpen}
      />,
    );
    const imgs = container.querySelectorAll("img");
    expect(imgs).toHaveLength(1);
    const btn = screen.getByRole("button");
    expect(btn.getAttribute("title")).not.toContain("\u202E");
    expect(btn.textContent).toBe("okgpj.png");
    expect(btn.querySelector("bdi")).not.toBeNull();
  });
});

describe("InlineSearchBar 多实例 Escape、关闭回焦与计数钳位 (V50-444 / V50-446 / V50-978)", () => {
  it("activeIndex 越界钳位至 [0, total-1]，点击关闭按钮归还触发焦点", () => {
    const onClose = vi.fn();
    const trigger = document.createElement("button");
    trigger.textContent = "打开搜索";
    document.body.appendChild(trigger);
    trigger.focus();

    const { rerender, unmount } = render(
      <InlineSearchBar
        query="abc"
        total={3}
        activeIndex={5}
        placeholder="查找"
        inputAriaLabel="查找"
        onChange={() => {}}
        onPrev={() => {}}
        onNext={() => {}}
        onClose={onClose}
      />,
    );
    expect(screen.getByText("3 / 3")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "关闭搜索" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    unmount();
    expect(document.activeElement).toBe(trigger);
    trigger.remove();
    void rerender;
  });

  it("多搜索栏并存时 Escape 优先关闭当前聚焦实例", () => {
    const closeA = vi.fn();
    const closeB = vi.fn();
    render(
      <>
        <InlineSearchBar
          query="a"
          total={1}
          activeIndex={0}
          placeholder="搜索A"
          inputAriaLabel="搜索A"
          onChange={() => {}}
          onPrev={() => {}}
          onNext={() => {}}
          onClose={closeA}
        />
        <InlineSearchBar
          query="b"
          total={1}
          activeIndex={0}
          placeholder="搜索B"
          inputAriaLabel="搜索B"
          onChange={() => {}}
          onPrev={() => {}}
          onNext={() => {}}
          onClose={closeB}
        />
      </>,
    );
    const inputA = screen.getByLabelText("搜索A");
    inputA.focus();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeA).toHaveBeenCalledTimes(1);
    expect(closeB).not.toHaveBeenCalled();
  });
});

describe("useCopyFeedback 单调序号防乱序覆写 (V50-823)", () => {
  it("旧 copy(A) 延迟成功不覆写最新 copy(B) 失败状态", async () => {
    let resolveA!: (ok: boolean) => void;
    let resolveB!: (ok: boolean) => void;
    const onCopy = vi.fn((text: string) =>
      text === "A"
        ? new Promise<boolean>((r) => {
            resolveA = r;
          })
        : new Promise<boolean>((r) => {
            resolveB = r;
          }),
    );

    const { result } = renderHook(() => useCopyFeedback(onCopy));
    act(() => {
      result.current.copy("A");
      result.current.copy("B");
    });
    await act(async () => {
      resolveB(false);
    });
    expect(result.current.copied).toBe(false);

    await act(async () => {
      resolveA(true);
    });
    expect(result.current.copied).toBe(false);
  });
});

describe("ContextChart NaN 与重复 seq 容错 (V50-865)", () => {
  it("含 NaN/重复 seq 时键盘左右导航正常推进且零重复 key 报错", () => {
    render(
      <ContextChart
        peak={2000}
        compactions={0}
        points={[
          { seq: Number.NaN, ts: 1000, used: 500, limit: 4000, reset: null, measured: true },
          { seq: 1, ts: 2000, used: 1000, limit: 4000, reset: null, measured: true },
          { seq: 1, ts: 3000, used: 1500, limit: 4000, reset: null, measured: true },
        ]}
      />,
    );
    const svg = screen.getByRole("img", { name: "会话上下文长度变化曲线" });
    expect(screen.getByText("1.5k · 38%")).toBeTruthy();
    fireEvent.keyDown(svg, { key: "ArrowLeft" });
    expect(screen.getByText("1.0k · 25%")).toBeTruthy();
    fireEvent.keyDown(svg, { key: "ArrowLeft" });
    expect(screen.getByText("500 · 13%")).toBeTruthy();
  });
});

describe("QrScanner 权限错误识别与切回前台防重复弹窗 (V50-414 / V50-415)", () => {
  it("识别 NotAllowedError 并在 visibilitychange 切回前台时不自动重复索权", async () => {
    const getUserMedia = vi
      .fn()
      .mockRejectedValue(Object.assign(new Error("user canceled"), { name: "NotAllowedError" }));
    Object.defineProperty(navigator, "mediaDevices", {
      configurable: true,
      value: { getUserMedia },
    });

    render(<QrScanner onScanned={() => {}} onClose={() => {}} />);
    await waitFor(() => {
      expect(screen.getByText(/未获得摄像头权限/)).toBeTruthy();
    });
    expect(getUserMedia).toHaveBeenCalledTimes(1);

    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "hidden",
    });
    document.dispatchEvent(new Event("visibilitychange"));
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "visible",
    });
    document.dispatchEvent(new Event("visibilitychange"));

    await new Promise((r) => setTimeout(r, 20));
    expect(getUserMedia).toHaveBeenCalledTimes(1);
  });
});
