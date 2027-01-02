// 通用组件修复专项单测：Markdown 链接绕过防护、MermaidBlock 串行与配置、Dialog 防穿透、SearchableSelect 返回键、QrScanner 清理、DecisionCards 提交锁与 EditableText。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ApprovalCard, QuestionCard } from "../src/components/DecisionCards";
import { EditableText } from "../src/components/EditableText";
import { Markdown, resolveSafeHref } from "../src/components/Markdown";
import { fixMermaidDarkContrast, svgElementToDataUrl } from "../src/components/mermaidContrast";
import { MermaidBlock } from "../src/components/MermaidBlock";
import { Dialog, suppressNextClick } from "../src/components/overlays";
import { QrScanner } from "../src/components/QrScanner";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { dispatchBack, registerBackHandler } from "../src/state/back";
import { deferred } from "./fixtures/domain";

const SVG_OK = '<svg xmlns="http://www.w3.org/2000/svg"><text>ok</text></svg>';

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn<(id: string, text: string, container?: Element) => Promise<{ svg: string }>>(
    async () => ({ svg: '<svg xmlns="http://www.w3.org/2000/svg"><text>ok</text></svg>' }),
  ),
}));

vi.mock("mermaid", () => ({
  default: mermaidMock,
}));

afterEach(() => {
  cleanup();
  mermaidMock.initialize.mockReset();
  mermaidMock.render.mockReset();
  mermaidMock.render.mockImplementation(async () => ({ svg: SVG_OK }));
  vi.restoreAllMocks();
});

describe("P0-4: Markdown 本地链接保护防绕过与协议白名单", () => {
  it("阻断 file://mesh-local/ 空格与控制字符绕过及未知协议，仅放行白名单与合法本地路径", () => {
    expect(
      resolveSafeHref("file://mesh-local/ data:text/html,<script>alert(1)</script>"),
    ).toBeNull();
    expect(resolveSafeHref("file://mesh-local/\x00javascript:alert(1)")).toBeNull();
    expect(resolveSafeHref("file://mesh-local/javascript:123")).toBeNull();
    expect(resolveSafeHref("file://mesh-local/https://evil.com")).toBeNull();
    expect(resolveSafeHref("FILE://mesh-local/\tjavascript:alert(1)")).toBeNull();
    expect(resolveSafeHref("custom://open/x")).toBeNull();
    expect(resolveSafeHref("//evil.com/phish")).toBeNull();
    expect(resolveSafeHref("file://evil.example/share/a.txt")).toBeNull();

    expect(resolveSafeHref("file://mesh-local/src/app.ts:42")).toBeNull();
    expect(resolveSafeHref("file://mesh-local/app.ts:42")).toBe("app.ts:42");
    expect(resolveSafeHref("file://mesh-local/C:/proj/app.ts:12")).toBe("C:/proj/app.ts:12");
    expect(resolveSafeHref("file:///Users/me/demo.rs#L10")).toBe("file:///Users/me/demo.rs#L10");
    expect(resolveSafeHref("https://example.com/doc")).toBe("https://example.com/doc");
    expect(resolveSafeHref("mailto:ops@example.com")).toBe("mailto:ops@example.com");
    expect(resolveSafeHref("tel:+8610000")).toBe("tel:+8610000");
    expect(resolveSafeHref("./notes/guide.md")).toBe("./notes/guide.md");
  });

  it("HTML 注入的 file://mesh-local/ data: 链接不写入 DOM href 且点击被拦截", () => {
    const opened: string[] = [];
    const md = [
      '<a href="file://mesh-local/ data:text/html,&lt;script&gt;alert(1)&lt;/script&gt;">伪造本地链接</a>',
      '<a href="custom://evil/run">未知协议</a>',
      "[正常文件](app.rs:18)",
    ].join("\n\n");
    render(<Markdown text={md} onOpenLink={(url) => opened.push(url)} />);

    const spoof = screen.getByText("伪造本地链接");
    expect(spoof.getAttribute("href")).toBeNull();
    fireEvent.click(spoof);

    const unknown = screen.getByText("未知协议");
    expect(unknown.getAttribute("href")).toBeNull();
    fireEvent.click(unknown);

    const valid = screen.getByText("正常文件");
    expect(valid.getAttribute("href")).toBe("app.rs:18");
    fireEvent.click(valid);
    expect(opened).toEqual(["app.rs:18"]);
  });
});

describe("P1-D4: MermaidBlock 配置键、串行队列与离屏错误容器清理", () => {
  it("使用 suppressErrorRendering、串行执行多图渲染并生成唯一递增 ID", async () => {
    vi.resetModules();
    const { MermaidBlock } = await import("../src/components/MermaidBlock");
    vi.spyOn(Date, "now").mockReturnValue(1_700_000_000_000);
    const firstGate = deferred<{ svg: string }>();
    const secondGate = deferred<{ svg: string }>();
    const startedIds: string[] = [];
    let activeCount = 0;
    let maxActive = 0;

    mermaidMock.render.mockImplementation((id) => {
      startedIds.push(id);
      activeCount += 1;
      maxActive = Math.max(maxActive, activeCount);
      const gate = startedIds.length === 1 ? firstGate : secondGate;
      return gate.promise.finally(() => {
        activeCount -= 1;
      });
    });

    render(
      <>
        <MermaidBlock code="graph TD; A-->B;" />
        <MermaidBlock code="graph LR; C-->D;" />
      </>,
    );

    try {
      await waitFor(() => expect(startedIds).toHaveLength(1));
      expect(mermaidMock.initialize).toHaveBeenCalledWith({
        startOnLoad: false,
        securityLevel: "strict",
        suppressErrorRendering: true,
        theme: "neutral",
        htmlLabels: false,
        flowchart: { htmlLabels: false },
        class: { htmlLabels: false },
        secure: [
          "secure",
          "securityLevel",
          "startOnLoad",
          "maxTextSize",
          "maxEdges",
          "htmlLabels",
          "suppressErrorRendering",
          "themeCSS",
          "flowchart",
          "class",
        ],
      });
      expect(mermaidMock.initialize.mock.calls[0]?.[0]).not.toHaveProperty("suppressErrors");
      // 第二个图必须排队等待第一个图完成
      expect(startedIds).toHaveLength(1);

      await act(async () => {
        firstGate.resolve({
          svg: '<svg xmlns="http://www.w3.org/2000/svg"><text>first</text></svg>',
        });
        await Promise.resolve();
      });
      await waitFor(() => expect(startedIds).toHaveLength(2));

      await act(async () => {
        secondGate.resolve({
          svg: '<svg xmlns="http://www.w3.org/2000/svg"><text>second</text></svg>',
        });
        await Promise.resolve();
      });

      expect(maxActive).toBe(1);
      expect(startedIds[0]).not.toBe(startedIds[1]);
    } finally {
      firstGate.resolve({ svg: SVG_OK });
      secondGate.resolve({ svg: SVG_OK });
    }
  });

  it("语法失败时移除离屏临时容器并回落源码，不向 document.body 泄漏节点", async () => {
    mermaidMock.render.mockImplementation(async (id, _code, container) => {
      if (container) {
        const leak = document.createElement("svg");
        leak.id = `d${id}`;
        container.appendChild(leak);
      }
      throw new Error("syntax error");
    });

    const beforeBodyChildren = document.body.children.length;
    const { container: mountRoot } = render(<MermaidBlock code="graph ???" />);
    await screen.findByText("语法待完善 · 已显示源码");
    expect(document.body.children.length).toBe(beforeBodyChildren + 1);
    expect(document.body.firstElementChild).toBe(mountRoot);
    expect(document.querySelector("svg[id^='dmmd']")).toBeNull();
  });

  it("SVG 清洗保留内部 url(#id)、改写 svg.flowchart，拦截 Nesting/转义/兄弟组合器与内联 <a> 劫持", async () => {
    const css = [
      `svg.flowchart .edge { marker-end: url("#arrow"); marker-start: url('#dot'); mask: url( #m ); background: url("https://evil.example/x.png"); }`,
      `#mmd-safe { :root:has(&) { display: none; } }`,
      `.esc { background: \\75 rl("https://evil.example/esc.png"); }`,
      `.imgset { background: image-set("https://evil.example/a.png" 1x); }`,
      `#mmd-safe + div { display: none; }`,
      `svg.flowchart ~ body { display: none; }`,
      `.unclosed { color: red`,
    ].join("\n");
    const svgMarkup = [
      `<svg id="mmd-safe" xmlns="http://www.w3.org/2000/svg">`,
      `<style><![CDATA[${css}]]></style>`,
      `<path marker-end='url("#arrow")' fill="url(https://evil.example/p)" />`,
      `<a href="https://docs.example.com/guide" target="_top"><text>外链节点</text></a>`,
      `</svg>`,
    ].join("");
    mermaidMock.render.mockResolvedValue({ svg: svgMarkup });

    const onOpenLink = vi.fn();
    const onPreviewImage = vi.fn();
    const { container } = render(
      <MermaidBlock
        code="graph TD; A-->B;"
        onOpenLink={onOpenLink}
        onPreviewImage={onPreviewImage}
      />,
    );
    const linkText = await screen.findByText("外链节点");
    const styleText = container.querySelector("svg style")?.textContent ?? "";
    expect(styleText).toContain("#mmd-safe.flowchart .edge");
    expect(styleText).toContain('url("#arrow")');
    expect(styleText).toContain("url('#dot')");
    expect(styleText).toContain("url( #m )");
    expect(styleText).not.toContain("evil.example");
    expect(styleText).not.toContain(":root:has");
    expect(styleText).not.toContain("image-set");
    expect(styleText).not.toContain("+ div");
    expect(styleText).not.toContain("~ body");
    expect(styleText).not.toContain(".unclosed");

    const pathEl = container.querySelector("#mmd-safe path");
    expect(pathEl?.getAttribute("marker-end")).toBe('url("#arrow")');
    expect(pathEl?.getAttribute("fill")).toBeNull();

    const anchor = linkText.closest("a")!;
    expect(anchor.getAttribute("target")).toBeNull();
    const clickEv = new MouseEvent("click", { bubbles: true, cancelable: true });
    anchor.dispatchEvent(clickEv);
    expect(clickEv.defaultPrevented).toBe(true);
    expect(onOpenLink).toHaveBeenCalledWith("https://docs.example.com/guide");
    expect(onPreviewImage).not.toHaveBeenCalled();
  });

  it("暗色离屏灯箱 SVG 导出绝不写入 var(...) 或系统色 Canvas", () => {
    const prevTheme = document.documentElement.dataset.theme;
    document.documentElement.dataset.theme = "dark";
    try {
      const doc = new DOMParser().parseFromString(
        '<svg viewBox="0 0 120 60"><g><rect fill="#fef08a"/><text fill="#ffffff">浅底</text></g><g><rect fill="#111112"/><text fill="#111111">深底</text></g></svg>',
        "image/svg+xml",
      );
      const svg = doc.documentElement;
      fixMermaidDarkContrast(svg);
      const url = svgElementToDataUrl(svg);
      const xml = atob(url.replace("data:image/svg+xml;base64,", ""));
      expect(xml).not.toContain("var(");
      expect(xml).not.toContain("Canvas");
      expect(xml).toContain("rgb(29, 29, 32)");
      expect(xml).toContain("rgb(24, 24, 27)");
      expect(xml).toContain("rgb(236, 236, 238)");
    } finally {
      if (prevTheme === undefined) delete document.documentElement.dataset.theme;
      else document.documentElement.dataset.theme = prevTheme;
    }
  });
});

describe("P1-D6a & P1-D6b: Dialog 遮罩防穿透与 SearchableSelect 返回键拦截", () => {
  it("Dialog 仅在遮罩起手并点击遮罩时关闭，防止触控穿透和拖选出界误关", () => {
    const onClose = vi.fn();
    const { baseElement } = render(
      <Dialog title="测试弹窗" onClose={onClose}>
        <p>正文内容</p>
      </Dialog>,
    );
    const backdrop = baseElement.querySelector('[role="dialog"]')?.parentElement as HTMLElement;
    const content = screen.getByText("正文内容");

    // 仅 pointerDown 不应立即卸载遮罩
    fireEvent.pointerDown(backdrop);
    expect(onClose).not.toHaveBeenCalled();

    // 从正文拖选到遮罩抬手触发 click 时不得关闭
    fireEvent.pointerDown(content);
    fireEvent.click(backdrop);
    expect(onClose).not.toHaveBeenCalled();

    // 遮罩起手 + 遮罩点击才关闭
    fireEvent.pointerDown(backdrop);
    fireEvent.click(backdrop);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("Dialog 含 autoFocus 输入框时仍同步捕获原聚焦按钮，关闭后正确归还焦点", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "打开";
    document.body.appendChild(trigger);
    trigger.focus();
    try {
      const { unmount } = render(
        <Dialog title="聚焦测试" onClose={() => {}}>
          <input autoFocus aria-label="输入框" />
        </Dialog>,
      );
      expect(document.activeElement).toBe(screen.getByLabelText("输入框"));
      unmount();
      expect(document.activeElement).toBe(trigger);
    } finally {
      trigger.remove();
    }
  });

  it("SearchableSelect 弹层标记 data-ss-pop，系统返回优先收起下拉不穿透到底层页面", () => {
    const pageBack = vi.fn(() => true);
    const unregister = registerBackHandler(pageBack);
    try {
      render(
        <SearchableSelect
          value="a"
          groups={[{ options: [{ value: "a", label: "选项 A" }] }]}
          onChange={() => {}}
        />,
      );
      fireEvent.click(screen.getByRole("button"));
      expect(document.querySelector("[data-ss-pop]")).toBeTruthy();

      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(pageBack).not.toHaveBeenCalled();
      expect(document.querySelector("[data-ss-pop]")).toBeNull();
    } finally {
      unregister();
    }
  });
});

describe("P1-D7b & P2-19: QrScanner、DecisionCards 与 EditableText", () => {
  it("QrScanner 在 video.play 失败与 prepareCamera 报错时均正确释放摄像头且不留未捕获异常", async () => {
    const stopTrack = vi.fn();
    const fakeStream = {
      getTracks: () => [{ stop: stopTrack }],
    } as unknown as MediaStream;

    const origMediaDevices = navigator.mediaDevices;
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia: vi.fn(async () => fakeStream) },
      configurable: true,
    });
    const playSpy = vi
      .spyOn(HTMLMediaElement.prototype, "play")
      .mockRejectedValue(new Error("autoplay blocked"));

    try {
      const { container, unmount } = render(<QrScanner onScanned={() => {}} onClose={() => {}} />);
      await screen.findByText(/摄像头启动失败/);
      expect(stopTrack).toHaveBeenCalledTimes(1);
      const video = container.querySelector("video");
      expect(video?.srcObject ?? null).toBeNull();
      unmount();

      render(
        <QrScanner
          prepareCamera={() => Promise.reject(new Error("permission error"))}
          onScanned={() => {}}
          onClose={() => {}}
        />,
      );
      await screen.findByText(/未获得摄像头权限/);
    } finally {
      playSpy.mockRestore();
      Object.defineProperty(navigator, "mediaDevices", {
        value: origMediaDevices,
        configurable: true,
      });
    }
  });

  it("QrScanner 退后台再回前台后，陈旧 play 失败 catch 不误杀新活跃摄像头流", async () => {
    const stop1 = vi.fn();
    const stop2 = vi.fn();
    const stream1 = { getTracks: () => [{ stop: stop1 }] } as unknown as MediaStream;
    const stream2 = { getTracks: () => [{ stop: stop2 }] } as unknown as MediaStream;
    const play1 = deferred<void>();
    let playCall = 0;

    const origMediaDevices = navigator.mediaDevices;
    const getUserMedia = vi.fn().mockResolvedValueOnce(stream1).mockResolvedValueOnce(stream2);
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia },
      configurable: true,
    });
    const playSpy = vi.spyOn(HTMLMediaElement.prototype, "play").mockImplementation(() => {
      playCall += 1;
      return playCall === 1 ? play1.promise : Promise.resolve();
    });
    let visState: DocumentVisibilityState = "visible";
    const visSpy = vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visState);

    try {
      const { unmount } = render(<QrScanner onScanned={() => {}} onClose={() => {}} />);
      await waitFor(() => expect(getUserMedia).toHaveBeenCalledTimes(1));

      visState = "hidden";
      fireEvent(document, new Event("visibilitychange"));
      visState = "visible";
      fireEvent(document, new Event("visibilitychange"));
      await waitFor(() => expect(getUserMedia).toHaveBeenCalledTimes(2));

      await act(async () => {
        play1.reject(new Error("aborted old play"));
        await Promise.resolve();
      });
      expect(stop2).not.toHaveBeenCalled();
      expect(screen.queryByText(/摄像头启动失败/)).toBeNull();
      unmount();
    } finally {
      visSpy.mockRestore();
      playSpy.mockRestore();
      Object.defineProperty(navigator, "mediaDevices", {
        value: origMediaDevices,
        configurable: true,
      });
    }
  });

  it("DecisionCards 异步提交期间禁用按钮防双击，结束后自动释放", async () => {
    const gate = deferred<void>();
    const onDecide = vi.fn(() => gate.promise);
    render(
      <ApprovalCard
        tool="bash"
        command="ls"
        reason={null}
        decision={null}
        by="human"
        cancelled={false}
        onDecide={onDecide}
      />,
    );

    const allowBtn = screen.getByRole("button", { name: "允许执行" }) as HTMLButtonElement;
    const denyBtn = screen.getByRole("button", { name: "拒绝" }) as HTMLButtonElement;
    fireEvent.click(allowBtn);
    fireEvent.click(allowBtn);
    expect(onDecide).toHaveBeenCalledTimes(1);
    expect(allowBtn.disabled).toBe(true);
    expect(denyBtn.disabled).toBe(true);

    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      await act(async () => {
        gate.reject(new Error("network"));
        await Promise.resolve();
      });
      expect(errSpy).toHaveBeenCalledWith(expect.objectContaining({ message: "network" }));
    } finally {
      errSpy.mockRestore();
    }
    await waitFor(() => expect(allowBtn.disabled).toBe(false));

    const qGate = deferred<void>();
    const onAnswer = vi.fn(() => qGate.promise);
    render(
      <QuestionCard
        prompt="选择环境"
        options={[{ id: "o1", label: "生产" }]}
        answer={null}
        by="human"
        cancelled={false}
        onAnswer={onAnswer}
      />,
    );
    const optBtn = screen.getByRole("button", { name: "生产" }) as HTMLButtonElement;
    fireEvent.click(optBtn);
    fireEvent.click(optBtn);
    expect(onAnswer).toHaveBeenCalledTimes(1);
    expect(optBtn.disabled).toBe(true);
    await act(async () => {
      qGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(optBtn.disabled).toBe(false));
  });

  it("EditableText 在外部值变化后未修改失焦不误提交，disabled 变真自动退出编辑态", () => {
    const onCommit = vi.fn(() => true);
    const { rerender } = render(<EditableText value="Hub A" onCommit={onCommit} />);

    fireEvent.click(screen.getByText("Hub A"));
    const input = screen.getByDisplayValue("Hub A");
    // 远端更新为 Hub B，但用户未修改输入框
    rerender(<EditableText value="Hub B" onCommit={onCommit} />);
    fireEvent.blur(input);
    expect(onCommit).not.toHaveBeenCalled();

    // 编辑中途 disabled 变真应退出编辑且不提交
    fireEvent.click(screen.getByText("Hub B"));
    const input2 = screen.getByDisplayValue("Hub B");
    fireEvent.change(input2, { target: { value: "Hub C" } });
    rerender(<EditableText value="Hub B" disabled onCommit={onCommit} />);
    expect(screen.queryByDisplayValue("Hub C")).toBeNull();
    expect(onCommit).not.toHaveBeenCalled();

    // 正常改名按回车仅提交一次
    rerender(<EditableText value="Hub B" onCommit={onCommit} />);
    fireEvent.click(screen.getByText("Hub B"));
    const input3 = screen.getByDisplayValue("Hub B");
    fireEvent.change(input3, { target: { value: "Hub D" } });
    fireEvent.keyDown(input3, { key: "Enter" });
    fireEvent.blur(input3);
    expect(onCommit).toHaveBeenCalledTimes(1);
    expect(onCommit).toHaveBeenCalledWith("Hub D");
  });
});

it("流式结束和直接挂载长文均恢复跨段落链接和松散列表", () => {
  const text = `${"正文".repeat(190)}\n\n[链接][doc]\n\n[doc]: https://example.org/docs\n\n1. 首项\n\n   续段\n\n2. 次项`;
  const view = render(<Markdown text={text} streaming />);
  view.rerender(<Markdown text={text} />);
  expect(view.getByRole("link").getAttribute("href")).toBe("https://example.org/docs");
  expect(view.container.querySelectorAll("ol")).toHaveLength(1);
  expect(view.container.querySelector("ol > li")?.textContent).toContain("续段");
  const finished = view.container.innerHTML;
  view.unmount();
  expect(render(<Markdown text={text} />).container.innerHTML).toBe(finished);
});

it("触屏只拦截同一指针抬起后的合成点击，取消、新手势和键盘不被误吞", () => {
  const button = document.createElement("button");
  document.body.append(button);
  const clicked = vi.fn();
  button.onclick = clicked;
  const touch = { pointerId: 12, pointerType: "touch", bubbles: true };
  const suppress = () => suppressNextClick(new PointerEvent("pointerdown", touch));
  try {
    suppress();
    fireEvent.pointerCancel(button, touch);
    fireEvent.click(button, { detail: 1 });
    expect(clicked).toHaveBeenCalledTimes(1);
    suppress();
    fireEvent.pointerUp(button, touch);
    fireEvent.click(button, { detail: 0 });
    expect(clicked).toHaveBeenCalledTimes(2);
    fireEvent(button, new PointerEvent("click", { ...touch, detail: 1 }));
    expect(clicked).toHaveBeenCalledTimes(2);
    suppress();
    fireEvent.pointerUp(button, touch);
    fireEvent.pointerDown(button, touch);
    fireEvent.click(button, { detail: 1 });
    expect(clicked).toHaveBeenCalledTimes(3);
  } finally {
    button.remove();
  }
});

it("carousel 代码块拆分为幻灯片画廊渲染且图片支持点击查看大图", async () => {
  const onPreviewImage = vi.fn();
  const onResolveImage = vi.fn(async (src: string) => `data:image/png;base64,${btoa(src)}`);
  const md = [
    "````carousel",
    "![首图](/tmp/one.png)",
    "<!-- slide -->",
    "![次图](/tmp/two.png)",
    "````",
  ].join("\n");
  const view = render(
    <Markdown text={md} onResolveImage={onResolveImage} onPreviewImage={onPreviewImage} />,
  );
  const region = view.getByRole("region", { name: "幻灯片组" });
  expect(region.textContent).toContain("1 / 2");
  expect(region.textContent).toContain("2 / 2");
  const firstBtn = await screen.findByTitle("查看大图：首图");
  expect(await screen.findByTitle("查看大图：次图")).toBeTruthy();
  fireEvent.click(firstBtn);
  expect(onPreviewImage).toHaveBeenCalledWith(`data:image/png;base64,${btoa("/tmp/one.png")}`);
});
