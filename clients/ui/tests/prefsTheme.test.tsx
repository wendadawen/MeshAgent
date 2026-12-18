// 主题切换防灰闪单测：确认切换主题时挂载单帧禁用过渡类并在双 rAF 后移除，卸载时无残留。

import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useApplyPrefs, usePrefs } from "../src/state/prefs";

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
