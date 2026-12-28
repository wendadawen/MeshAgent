import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  closeAllCodeTabs,
  closeCodeTab,
  closeOtherCodeTabs,
  getFileScroll,
  makeCodeReaderScopeKey,
  MAX_OPEN_TABS,
  MAX_READER_SCOPES,
  MAX_SCROLL_ENTRIES,
  openCodeTab,
  pruneCodeReaderHubs,
  saveFileScroll,
  setActiveCodeTab,
  useCodeReader,
} from "../src/state/codeReader";

beforeEach(() => {
  useCodeReader.setState({ scopes: Object.create(null), scopeOrder: [] });
});

describe("codeReader store", () => {
  it("isolates tabs and scrolls by hubId + sessionId scopeKey", () => {
    const k1 = makeCodeReaderScopeKey("hub-a", "s1");
    const k2 = makeCodeReaderScopeKey("hub-b", "s1");
    openCodeTab(k1, { path: "src/a.ts", title: "a.ts", lastOpenedAt: 10 });
    openCodeTab(k2, { path: "src/b.ts", title: "b.ts", lastOpenedAt: 20 });
    saveFileScroll(k1, "src/a.ts", 120);
    saveFileScroll(k2, "src/a.ts", 340);

    expect(useCodeReader.getState().scopes[k1]?.tabs.map((t) => t.path)).toEqual(["src/a.ts"]);
    expect(useCodeReader.getState().scopes[k2]?.tabs.map((t) => t.path)).toEqual(["src/b.ts"]);
    expect(getFileScroll(k1, "src/a.ts")).toBe(120);
    expect(getFileScroll(k2, "src/a.ts")).toBe(340);
  });

  it("activates existing tab without duplication and updates metadata", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: 1 });
    openCodeTab(k, { path: "b.ts", title: "b.ts", lastOpenedAt: 2 });
    openCodeTab(k, {
      path: "a.ts",
      title: "a.ts (renamed)",
      gitStatus: "M",
      gitPath: "src/a.ts",
      gitStaged: true,
      lastOpenedAt: 3,
    });
    const scope = useCodeReader.getState().scopes[k]!;
    expect(scope.tabs).toHaveLength(2);
    expect(scope.activePath).toBe("a.ts");
    expect(scope.tabs[0]).toEqual({
      path: "a.ts",
      title: "a.ts (renamed)",
      gitStatus: "M",
      gitPath: "src/a.ts",
      gitStaged: true,
      lastOpenedAt: 3,
    });
  });

  it("evicts least recently used tab when exceeding MAX_OPEN_TABS", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    for (let i = 0; i < MAX_OPEN_TABS; i += 1) {
      openCodeTab(k, { path: `f${i}.ts`, title: `f${i}.ts`, lastOpenedAt: i + 1 });
    }
    // 刷新 f0 的最近访问时间，使 f1 成为最久未用项
    openCodeTab(k, { path: "f0.ts", title: "f0.ts", lastOpenedAt: 100 });
    openCodeTab(k, { path: "new.ts", title: "new.ts", lastOpenedAt: 101 });

    const paths = useCodeReader.getState().scopes[k]!.tabs.map((t) => t.path);
    expect(paths).toHaveLength(MAX_OPEN_TABS);
    expect(paths).toContain("f0.ts");
    expect(paths).toContain("new.ts");
    expect(paths).not.toContain("f1.ts");
  });

  it("selects adjacent tab when closing active tab, and supports closeOther / closeAll", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: 1 });
    openCodeTab(k, { path: "b.ts", title: "b.ts", lastOpenedAt: 2 });
    openCodeTab(k, { path: "c.ts", title: "c.ts", lastOpenedAt: 3 });
    setActiveCodeTab(k, "b.ts");
    closeCodeTab(k, "b.ts");
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("c.ts");

    closeCodeTab(k, "c.ts");
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("a.ts");

    openCodeTab(k, { path: "d.ts", title: "d.ts", lastOpenedAt: 4 });
    openCodeTab(k, { path: "e.ts", title: "e.ts", lastOpenedAt: 5 });
    closeOtherCodeTabs(k, "d.ts");
    expect(useCodeReader.getState().scopes[k]?.tabs.map((t) => t.path)).toEqual(["d.ts"]);
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("d.ts");

    saveFileScroll(k, "d.ts", 256);
    closeAllCodeTabs(k);
    expect(useCodeReader.getState().scopes[k]?.tabs).toEqual([]);
    expect(useCodeReader.getState().scopes[k]?.activePath).toBeNull();
    expect(getFileScroll(k, "d.ts")).toBe(256);
  });

  it("ignores activating unopened tab and supports clearing activePath with null", () => {
    const k = makeCodeReaderScopeKey("h1", "s1");
    openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: 1 });
    setActiveCodeTab(k, "missing.ts");
    expect(useCodeReader.getState().scopes[k]?.activePath).toBe("a.ts");
    setActiveCodeTab(k, null);
    expect(useCodeReader.getState().scopes[k]?.activePath).toBeNull();
  });

  it("caps scopes at MAX_READER_SCOPES and scrolls at MAX_SCROLL_ENTRIES via LRU", () => {
    for (let i = 0; i < MAX_READER_SCOPES; i += 1) {
      const k = makeCodeReaderScopeKey("h1", `s${i}`);
      openCodeTab(k, { path: "a.ts", title: "a.ts", lastOpenedAt: i + 1 });
    }
    // 触碰 s0，使其比 s1 更新
    setActiveCodeTab(makeCodeReaderScopeKey("h1", "s0"), "a.ts");
    openCodeTab(makeCodeReaderScopeKey("h1", "sNew"), {
      path: "a.ts",
      title: "a.ts",
      lastOpenedAt: 999,
    });
    const state = useCodeReader.getState();
    expect(state.scopeOrder).toHaveLength(MAX_READER_SCOPES);
    expect(state.scopes[makeCodeReaderScopeKey("h1", "s0")]).toBeDefined();
    expect(state.scopes[makeCodeReaderScopeKey("h1", "s1")]).toBeUndefined();

    const k = makeCodeReaderScopeKey("h1", "scrolls");
    for (let i = 0; i < MAX_SCROLL_ENTRIES; i += 1) {
      saveFileScroll(k, `p${i}.ts`, i + 10);
    }
    saveFileScroll(k, "p0.ts", 555);
    saveFileScroll(k, "pNew.ts", 777);
    expect(getFileScroll(k, "p0.ts")).toBe(555);
    expect(getFileScroll(k, "p1.ts")).toBe(0);
    expect(getFileScroll(k, "pNew.ts")).toBe(777);
    expect(useCodeReader.getState().scopes[k]?.scrollOrder).toHaveLength(MAX_SCROLL_ENTRIES);
  });

  it("rejects prototype-pollution keys and non-finite scroll values", () => {
    for (const bad of ["__proto__", "constructor", "prototype", ""]) {
      openCodeTab(bad, { path: "a.ts", title: "a.ts" });
      saveFileScroll("ok\0s1", bad, 100);
      expect(getFileScroll("ok\0s1", bad)).toBe(0);
    }
    const k = makeCodeReaderScopeKey("h1", "s1");
    saveFileScroll(k, "a.ts", -40);
    expect(getFileScroll(k, "a.ts")).toBe(0);
    saveFileScroll(k, "a.ts", Number.NaN);
    expect(getFileScroll(k, "a.ts")).toBe(0);
    saveFileScroll(k, "a.ts", 120);
    const spy = vi.fn();
    const unsub = useCodeReader.subscribe(spy);
    saveFileScroll(k, "a.ts", 120);
    expect(spy).not.toHaveBeenCalled();
    unsub();
  });

  it("prunes scopes belonging to other hubs", () => {
    const keep = makeCodeReaderScopeKey("hub-keep", "s1");
    const drop = makeCodeReaderScopeKey("hub-drop", "s1");
    const nilHub = makeCodeReaderScopeKey(null, "s1");
    openCodeTab(keep, { path: "a.ts", title: "a.ts" });
    openCodeTab(drop, { path: "b.ts", title: "b.ts" });
    openCodeTab(nilHub, { path: "c.ts", title: "c.ts" });

    pruneCodeReaderHubs("hub-keep");
    expect(useCodeReader.getState().scopes[keep]).toBeDefined();
    expect(useCodeReader.getState().scopes[drop]).toBeUndefined();
    expect(useCodeReader.getState().scopes[nilHub]).toBeUndefined();
  });
});
