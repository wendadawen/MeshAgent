// 异步提问待处理入口、超 10MB 提前拒收、浮层 IME/隐藏祖先与侧栏焦点虚拟滚动回归测试。

import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Popover } from "../src/components/overlays";
import { SearchableSelect } from "../src/components/SearchableSelect";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import { useComposerAttachments } from "../src/views/composer/composerImages";
import * as imageCompress from "../src/views/composer/imageCompress";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { QuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { SessionList } from "../src/views/sidebar/SessionList";
import { DESKTOP_ROW_HEIGHT, SessionRow } from "../src/views/sidebar/SessionRow";
import { InboxMenu } from "../src/views/sidebar/SidebarMenus";
import { testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

function flushRaf(): Promise<void> {
  return new Promise((resolve) => {
    window.requestAnimationFrame(() => resolve());
  });
}

describe("收件箱异步提问、浮层交互与侧栏焦点回归", () => {
  const origMatchMedia = window.matchMedia;
  const origFileReader = globalThis.FileReader;
  const origScrollIntoView = Element.prototype.scrollIntoView;

  beforeEach(() => {
    resetMeshState({
      hubId: "h1",
      hubName: "主机A",
      connection: testConnectedState("h1", "主机A"),
      hubs: [testHub("h1", "主机A")],
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    window.matchMedia = origMatchMedia;
    globalThis.FileReader = origFileReader;
    Element.prototype.scrollIntoView = origScrollIntoView;
    document.body.innerHTML = "";
  });

  it("InboxMenu 在仅存在 idle deferred 异步提问时仍拉取并展示，桌面端弹层暴露 role=dialog", async () => {
    const idleDeferred = testSession({
      id: "s-def",
      title: "异步提问会话",
      status: "idle",
      pending_summary: "请选择部署环境",
      updated_at: 5_000,
    });
    const archivedPending = testSession({
      id: "s-arch",
      title: "归档旧会话",
      status: "idle",
      archived: true,
      pending_summary: "不应显示的摘要",
      updated_at: 4_000,
    });
    const loadSpy = vi.spyOn(hubActions, "loadPending").mockResolvedValue([
      {
        kind: "question",
        id: "q-def-1",
        sessionId: idleDeferred.id,
        prompt: "请选择部署环境",
        options: [{ id: "staging", label: "预发" }],
        items: [
          {
            id: "env",
            prompt: "请选择部署环境",
            options: [{ id: "staging", label: "预发" }],
            multi_select: false,
            required: false,
            allow_text: true,
          },
        ],
        deferred: true,
        ts: Date.now(),
      },
    ]);
    useMesh.setState({
      sessions: [idleDeferred, archivedPending],
      pendingVersion: 0,
    });

    const view = render(
      <>
        <InboxMenu />
        <SessionList query="" narrow={false} />
        <QuickSwitcher open onClose={() => undefined} />
        <QuotaStrip />
      </>,
    );

    await waitFor(() => expect(loadSpy).toHaveBeenCalled());
    const inboxBtn = await screen.findByRole("button", { name: /待处理/ });
    expect(screen.getByText("待回答")).toBeTruthy();
    expect(screen.getByText("请选择部署环境")).toBeTruthy();
    expect(screen.queryByText("不应显示的摘要")).toBeNull();

    fireEvent.click(inboxBtn);
    const inboxDlg = await screen.findByRole("dialog", { name: /待处理 · 1/ });
    expect(inboxDlg.id).toBe(inboxBtn.getAttribute("aria-controls"));

    const quotaBtn = screen.getByTitle("查看三家厂商官方剩余额度明细");
    fireEvent.click(quotaBtn);
    const quotaDlg = await screen.findByRole("dialog", { name: "官方额度" });
    expect(quotaDlg.id).toBe(quotaBtn.getAttribute("aria-controls"));
    view.unmount();
  });

  it("readImage 在 blob.size > 10 MB 时不触发 FileReader/Base64 编码，直接返回 oversize", async () => {
    const oversizedBlob = new Blob([new Uint8Array(ComposerParts.MAX_IMAGE_BYTES + 1)], {
      type: "image/png",
    });
    const file = new File([new Uint8Array(64)], "huge.png", { type: "image/png" });
    vi.spyOn(imageCompress, "compressImageIfNeeded").mockResolvedValue({
      blob: oversizedBlob,
      mime: "image/png",
    });
    const readerSpy = vi.fn();
    class FakeFileReader {
      constructor() {
        readerSpy();
      }
    }
    globalThis.FileReader = FakeFileReader as unknown as typeof FileReader;

    await expect(ComposerParts.readImage(file, "image/png")).resolves.toBe("oversize");
    expect(readerSpy).not.toHaveBeenCalled();

    const oversizedGif = new File([new Uint8Array(ComposerParts.MAX_IMAGE_BYTES + 1)], "huge.gif", {
      type: "image/gif",
    });
    await expect(ComposerParts.readImage(oversizedGif, "image/gif")).resolves.toBe("oversize");
    expect(readerSpy).not.toHaveBeenCalled();

    vi.spyOn(ComposerParts, "readImage").mockResolvedValueOnce("oversize");
    const s1 = testSession({ id: "comp-1", title: "发图会话" });
    useMesh.setState({ sessions: [s1], activeId: s1.id, toasts: [] });
    function UploadHarness() {
      const inputRef = useRef<HTMLTextAreaElement | null>(null);
      const fileRef = useRef<HTMLInputElement | null>(null);
      const textRef = useRef("");
      const { onInputChange } = useComposerAttachments({
        sid: s1.id,
        hubId: "h1",
        archived: false,
        imagesOk: true,
        modelName: "测试模型",
        inputRef,
        fileRef,
        textRef,
        flushText: () => undefined,
        commitLocalText: () => undefined,
      });
      return <input ref={fileRef} type="file" aria-label="上传图片" onChange={onInputChange} />;
    }
    render(<UploadHarness />);
    const input = screen.getByLabelText("上传图片");
    fireEvent.change(input, { target: { files: [file] } });
    await waitFor(() =>
      expect(useMesh.getState().toasts.some((t) => t.text === "单张图片不能超过 10 MB")).toBe(true),
    );
  });

  it("Popover 忽略 compositionend 后 24ms 内的 Escape 不闩锁抢焦，且祖先 display:none 时自动收起", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "触发";
    document.body.appendChild(trigger);
    trigger.focus();

    function TestPop(props: { open: boolean }) {
      return props.open ? (
        <Popover placement="below-start">
          <button type="button">弹层按钮</button>
        </Popover>
      ) : null;
    }

    const { rerender } = render(<TestPop open />);
    const popBtn = screen.getByRole("button", { name: "弹层按钮" });
    popBtn.focus();

    const compEnd = new Event("compositionend", { bubbles: true });
    Object.defineProperty(compEnd, "timeStamp", { value: 100 });
    window.dispatchEvent(compEnd);

    const imeEsc = new KeyboardEvent("keydown", { key: "Escape", bubbles: true });
    Object.defineProperty(imeEsc, "timeStamp", { value: 112 });
    window.dispatchEvent(imeEsc);

    rerender(<TestPop open={false} />);
    expect(document.activeElement).not.toBe(trigger);

    trigger.focus();
    rerender(<TestPop open />);
    const popBtn2 = screen.getByRole("button", { name: "弹层按钮" });
    popBtn2.focus();
    const realEsc = new KeyboardEvent("keydown", { key: "Escape", bubbles: true });
    Object.defineProperty(realEsc, "timeStamp", { value: 200 });
    window.dispatchEvent(realEsc);
    rerender(<TestPop open={false} />);
    expect(document.activeElement).toBe(trigger);

    const onDismiss = vi.fn();
    const hiddenHost = document.createElement("div");
    hiddenHost.style.display = "none";
    document.body.appendChild(hiddenHost);
    const anchorWrap = document.createElement("div");
    hiddenHost.appendChild(anchorWrap);
    render(
      <Popover placement="below-start" onDismiss={onDismiss}>
        <div>隐藏测试</div>
      </Popover>,
      { container: anchorWrap },
    );
    expect(onDismiss).toHaveBeenCalled();
  });

  it("SearchableSelect 宿主页支持 Home/End、打开时滚动选中项，并在失焦或卸载后恢复祖先 tabindex", async () => {
    const scrollSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollSpy;
    window.matchMedia = vi.fn().mockImplementation((query: string) => ({
      matches: query.includes("pointer: coarse"),
      media: query,
      onchange: null,
      addListener: () => undefined,
      removeListener: () => undefined,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
      dispatchEvent: () => false,
    }));

    const options = Array.from({ length: 5 }, (_, i) => ({
      value: `v${i}`,
      label: `选项 ${i}`,
    }));
    const { rerender, container, unmount } = render(
      <section data-testid="sec">
        <SearchableSelect value="v3" groups={[{ options }]} />
      </section>,
    );
    const section = container.querySelector("section")!;
    expect(section.hasAttribute("tabindex")).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "选项 3" }));
    await act(async () => {
      await flushRaf();
    });
    expect(scrollSpy).toHaveBeenCalledWith({ block: "nearest" });

    const popHost = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    popHost.focus();
    fireEvent.keyDown(popHost, { key: "End" });
    expect(screen.getByRole("combobox").getAttribute("aria-activedescendant")).toContain("opt-4");
    fireEvent.keyDown(popHost, { key: "Home" });
    expect(screen.getByRole("combobox").getAttribute("aria-activedescendant")).toContain("opt-0");

    rerender(
      <section data-testid="sec">
        <SearchableSelect value="v3" groups={[{ options }]} disabled />
      </section>,
    );
    expect(document.activeElement).toBe(section);
    expect(section.getAttribute("tabindex")).toBe("-1");

    fireEvent.blur(section);
    expect(section.hasAttribute("tabindex")).toBe(false);

    // 再验证卸载路径同样恢复临时写入的 tabindex。
    rerender(
      <section data-testid="sec">
        <SearchableSelect value="v3" groups={[{ options }]} />
      </section>,
    );
    fireEvent.click(screen.getByRole("button", { name: "选项 3" }));
    const popHost2 = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    popHost2.focus();
    rerender(
      <section data-testid="sec">
        <SearchableSelect value="v3" groups={[{ options }]} disabled />
      </section>,
    );
    expect(section.getAttribute("tabindex")).toBe("-1");
    unmount();
    expect(section.hasAttribute("tabindex")).toBe(false);
  });

  it("SessionList 在展开超 40 条虚拟分组时滚动定位离屏活跃会话", async () => {
    const list: Session[] = Array.from({ length: 60 }, (_, i) =>
      testSession({
        id: `s-${i}`,
        title: `会话 ${i}`,
        cwd: "/repo",
        updated_at: 100_000 - i,
      }),
    );
    useMesh.setState({ sessions: list, mode: "chat", activeId: null });

    function Harness() {
      const scrollRef = useRef<HTMLDivElement | null>(null);
      return (
        <div
          ref={(el) => {
            scrollRef.current = el;
            if (el) {
              Object.defineProperty(el, "clientHeight", { value: 300, configurable: true });
            }
          }}
        >
          <SessionList query="" narrow={false} scrollRef={scrollRef} />
        </div>
      );
    }

    const view = render(<Harness />);
    fireEvent.click(screen.getByRole("button", { name: /^更多 \(/ }));
    const rowsEl = view.container.querySelector<HTMLElement>("[data-group-rows]")!;
    const scroller = view.container.firstElementChild as HTMLDivElement;
    rowsEl.style.paddingTop = "4px";
    vi.spyOn(scroller, "getBoundingClientRect").mockReturnValue({
      top: 100,
      bottom: 400,
      left: 0,
      right: 300,
      width: 300,
      height: 300,
      x: 0,
      y: 100,
      toJSON: () => ({}),
    });
    vi.spyOn(rowsEl, "getBoundingClientRect").mockReturnValue({
      top: 180,
      bottom: 2340,
      left: 0,
      right: 300,
      width: 300,
      height: 2160,
      x: 0,
      y: 180,
      toJSON: () => ({}),
    });
    scroller.scrollTop = 0;

    act(() => {
      useMesh.setState({ activeId: "s-55" });
    });
    // baseTop = 180 - 100 + 0 + 4 = 84；行 55 中点 = 55 * DESKTOP_ROW_HEIGHT + DESKTOP_ROW_HEIGHT / 2。
    const expectedScrollTop = 84 + 55 * DESKTOP_ROW_HEIGHT + DESKTOP_ROW_HEIGHT / 2 - 150;
    await waitFor(() => expect(scroller.scrollTop).toBe(expectedScrollTop));
  });

  it("SessionRow 从更多操作归档或置顶后将焦点移至新行、相邻行或搜索框", async () => {
    const s1 = testSession({ id: "r1", title: "会话一", updated_at: 2_000 });
    const s2 = testSession({ id: "r2", title: "会话二", updated_at: 1_000 });

    function Harness() {
      const [rows, setRows] = useState([s1, s2]);
      const [moved, setMoved] = useState(false);
      return (
        <aside>
          <input placeholder="搜索会话" />
          <div data-moved={String(moved)}>
            {rows.map((s) => (
              <SessionRow
                key={s.id}
                session={s}
                active={false}
                unread={false}
                pinned={false}
                runStartedAt={null}
                onSelect={() => undefined}
                onPin={(id) => {
                  setMoved(true);
                  setRows((prev) => [
                    ...prev.filter((x) => x.id !== id),
                    ...prev.filter((x) => x.id === id),
                  ]);
                }}
                onArchive={(id) => {
                  setRows((prev) => prev.filter((x) => x.id !== id));
                }}
              />
            ))}
          </div>
        </aside>
      );
    }

    render(<Harness />);
    const moreBtns = screen.getAllByTitle("更多操作");
    fireEvent.click(moreBtns[0]!);
    fireEvent.click(await screen.findByRole("menuitem", { name: "置顶" }));
    await act(async () => {
      await flushRaf();
    });
    expect(document.activeElement).toBe(
      document.querySelector('[data-session-id="r1"] [data-row-main]'),
    );

    const r1More = document
      .querySelector('[data-session-id="r1"]')!
      .querySelector<HTMLButtonElement>('[title="更多操作"]')!;
    fireEvent.click(r1More);
    fireEvent.click(await screen.findByRole("menuitem", { name: "归档" }));
    await act(async () => {
      await flushRaf();
    });
    expect(document.activeElement).toBe(
      document.querySelector('[data-session-id="r2"] [data-row-main]'),
    );

    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "归档" }));
    await act(async () => {
      await flushRaf();
    });
    expect(document.activeElement).toBe(screen.getByPlaceholderText("搜索会话"));
  });

  it("InboxMenu 高频 pendingVersion 防抖合并、文件名字符集对齐与焦点取消保护", async () => {
    // 1. sanitizeImageName 剥离后端 has_forbidden_name_char 定义的全部不可见/占位字符。
    const dirtyName =
      "a\u00ADb\u2028c\u2029d\u115Fe\u1160f\u17B4g\u17B5h\u180Ei\u2061\u2065j\u3164k\uFFA0.png";
    expect(ComposerParts.sanitizeImageName(dirtyName)).toBe("abcdefghijk.png");

    // 2. Popover Escape 后若未关弹层而按下非 Escape 键（如 Enter），restoreOnEscape 清零不再误抢焦。
    const trigger = document.createElement("button");
    document.body.appendChild(trigger);
    trigger.focus();
    function PopHarness(props: { open: boolean }) {
      return props.open ? (
        <Popover placement="below-start">
          <button type="button">内层按钮</button>
        </Popover>
      ) : null;
    }
    const popView = render(<PopHarness open />);
    const inner = screen.getByRole("button", { name: "内层按钮" });
    inner.focus();
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    popView.rerender(<PopHarness open={false} />);
    expect(document.activeElement).not.toBe(trigger);
    popView.unmount();
    trigger.remove();

    // 3. SearchableSelect fallback.focus() 失败时立即撤回临时 tabindex。
    const ssOpts = [{ value: "a", label: "选项A" }];
    const ssView = render(
      <section>
        <SearchableSelect value="a" groups={[{ options: ssOpts }]} />
      </section>,
    );
    const sec = ssView.container.querySelector("section")!;
    vi.spyOn(sec, "focus").mockImplementation(() => undefined);
    fireEvent.click(screen.getByRole("button", { name: "选项A" }));
    document.querySelector<HTMLElement>("[data-mesh-popover]")!.focus();
    ssView.rerender(
      <section>
        <SearchableSelect value="a" groups={[{ options: ssOpts }]} disabled />
      </section>,
    );
    expect(sec.hasAttribute("tabindex")).toBe(false);
    ssView.unmount();

    // 4. SessionRow actionsDisabled 由 true 恢复 false（取消/失败）时清零 lastActionFocusRef。
    const sCancel = testSession({ id: "rc1", title: "取消会话", updated_at: 1000 });
    const sOther = testSession({ id: "rc2", title: "相邻会话", updated_at: 900 });
    function CancelHarness(props: { disabled: boolean; drop: boolean }) {
      return (
        <aside>
          <input placeholder="搜索会话" />
          {props.drop ? null : (
            <SessionRow
              session={sCancel}
              active={false}
              unread={false}
              pinned={false}
              actionsDisabled={props.disabled}
              runStartedAt={null}
              onSelect={() => undefined}
              onArchive={() => undefined}
            />
          )}
          <SessionRow
            session={sOther}
            active={false}
            unread={false}
            pinned={false}
            runStartedAt={null}
            onSelect={() => undefined}
          />
        </aside>
      );
    }
    const rowView = render(<CancelHarness disabled={false} drop={false} />);
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "归档" }));
    await act(async () => {
      await flushRaf();
    });
    const rc1Main = document.querySelector<HTMLElement>('[data-session-id="rc1"] [data-row-main]')!;
    expect(document.activeElement).toBe(rc1Main);
    rowView.rerender(<CancelHarness disabled drop={false} />);
    rowView.rerender(<CancelHarness disabled={false} drop={false} />);
    rowView.rerender(<CancelHarness disabled={false} drop />);
    await act(async () => {
      await flushRaf();
    });
    expect(document.activeElement).not.toBe(
      document.querySelector('[data-session-id="rc2"] [data-row-main]'),
    );
    rowView.unmount();

    // 5. InboxMenu 初始挂载立即请求；高频 pendingVersion 连续变化防抖合并为 1 次请求。
    vi.useFakeTimers();
    try {
      const loadSpy = vi.spyOn(hubActions, "loadPending").mockResolvedValue([]);
      useMesh.setState({ sessions: [], pendingVersion: 0 });
      render(<InboxMenu />);
      expect(loadSpy).toHaveBeenCalledTimes(1);
      act(() => {
        useMesh.setState({ pendingVersion: 1 });
        useMesh.setState({ pendingVersion: 2 });
        useMesh.setState({ pendingVersion: 3 });
      });
      expect(loadSpy).toHaveBeenCalledTimes(1);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(150);
      });
      expect(loadSpy).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });
});
