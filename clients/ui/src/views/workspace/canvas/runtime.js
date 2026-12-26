// 在独立 QuickJS 虚拟机内执行。画布只能使用本地组件、状态和受控交互，不接触浏览器与原生桥。
(() => {
  const marker = "mesh-canvas-node";
  const fragment = "mesh-fragment";
  const slots = new Map();
  const savedState = new Map();
  const handlers = new Map();
  const handlerIds = new Map();
  const viewIds = new Map();
  const localState = Object.create(null);
  let usedSlots = new Set();
  let usedHandlers = new Set();
  let usedViews = new Set();
  let active = null;
  let pendingEffects = [];
  let changed = false;
  let sequence = 0;
  let root;
  let view = [];
  const noop = () => {};
  let themeKind = "light";
  let nodeCount = 0;

  const token = (name) => `var(--color-${name})`;
  const tokens = {
    bg: {
      editor: token("bg"),
      chrome: token("surface-sub"),
      sidebar: token("bg-side"),
      elevated: token("surface"),
    },
    text: {
      primary: token("text"),
      secondary: token("text-2"),
      tertiary: token("text-3"),
      quaternary: token("text-4"),
      link: token("accent"),
      onAccent: token("on-accent"),
    },
    stroke: {
      primary: token("line-strong"),
      secondary: token("line"),
      tertiary: token("line"),
      focused: token("accent-ring"),
    },
    fill: {
      primary: token("active"),
      secondary: token("hover"),
      tertiary: token("surface-sub"),
      quaternary: token("surface-sub"),
    },
    accent: { primary: token("accent"), control: token("accent"), controlHover: token("accent") },
    diff: {
      insertedLine: token("ok"),
      removedLine: token("err"),
      stripAdded: token("ok"),
      stripRemoved: token("err"),
    },
    category: {
      gray: token("text-3"),
      green: token("ok"),
      red: token("err"),
      blue: token("accent"),
      purple: "var(--canvas-series-3)",
      orange: "var(--canvas-series-4)",
      yellow: token("warn"),
      pink: "var(--canvas-series-5)",
      teal: "var(--canvas-series-6)",
    },
  };
  const theme = () => ({
    ...tokens,
    tokens,
    kind: themeKind,
    radius: { none: 0, xs: 2, sm: 4, md: 6, lg: 8, xl: 12, full: 9999 },
    palette: {
      foreground: tokens.text.primary,
      foregroundSecondary: tokens.text.secondary,
      editor: tokens.bg.editor,
      chrome: tokens.bg.chrome,
      accent: tokens.accent.primary,
    },
    typography: { fontFamily: "var(--font-sans)", monoFontFamily: "var(--font-mono)" },
    chart: { palette: tokens.category, sequence: Object.values(tokens.category) },
  });

  const createElement = (type, props, ...children) => ({
    marker,
    type,
    props: {
      ...(props || {}),
      ...(children.length ? { children: children.length === 1 ? children[0] : children } : {}),
    },
  });
  const hook = (init) => {
    if (!active) throw new Error("Hook 必须在画布组件中调用");
    const index = active.index++;
    if (!active.values[index]) active.values[index] = init();
    return active.values[index];
  };
  const setter = (slot, onChange) => (next) => {
    const value = typeof next === "function" ? next(slot.value) : next;
    if (!Object.is(value, slot.value)) {
      slot.value = value;
      if (onChange) onChange(value);
      changed = true;
    }
  };
  const useState = (initial) => {
    const slot = hook(() => ({ value: typeof initial === "function" ? initial() : initial }));
    return [slot.value, setter(slot)];
  };
  const useRef = (initial) => hook(() => ({ current: initial }));
  const equalDeps = (a, b) =>
    Array.isArray(a) &&
    Array.isArray(b) &&
    a.length === b.length &&
    a.every((v, i) => Object.is(v, b[i]));
  const useMemo = (fn, deps) => {
    const slot = hook(() => ({ ready: false, value: undefined, deps: undefined }));
    if (!slot.ready || !equalDeps(slot.deps, deps)) {
      slot.value = fn();
      slot.deps = deps;
      slot.ready = true;
    }
    return slot.value;
  };
  const useEffect = (fn, deps) => {
    const slot = hook(() => ({ deps: undefined, cleanup: undefined, ran: false }));
    if (slot.ran && equalDeps(slot.deps, deps)) return;
    pendingEffects.push(() => {
      if (typeof slot.cleanup === "function") slot.cleanup();
      slot.cleanup = fn();
      slot.deps = deps;
      slot.ran = true;
    });
  };
  const useCanvasState = (key, initial) => {
    if (!savedState.has(key)) savedState.set(key, { value: initial });
    const slot = savedState.get(key);
    return [
      slot.value,
      setter(slot, (value) => {
        localState[key] = value;
      }),
    ];
  };
  const React = Object.freeze({
    createElement,
    Fragment: fragment,
    useState,
    useRef,
    useMemo,
    useEffect,
    useCallback: (fn, deps) => useMemo(() => fn, deps),
  });
  const sdk = {
    ...React,
    useCanvasState,
    useHostTheme: theme,
    // 画布仅负责展示与本地交互；保留空实现以免载入已有内容时报错。
    useCanvasAction: () => noop,
    mergeStyle: (base, override) => ({ ...base, ...override }),
    colorPalette: tokens.category,
    categoryPaletteDark: tokens.category,
    categoryPaletteLight: tokens.category,
    usageColorSequence: Object.keys(tokens.category),
    canvasTokens: tokens,
    canvasTokensLight: tokens,
  };
  for (const component of [
    "Stack",
    "Row",
    "Grid",
    "Divider",
    "Spacer",
    "Text",
    "H1",
    "H2",
    "H3",
    "Code",
    "Link",
    "Card",
    "CardHeader",
    "CardBody",
    "Button",
    "IconButton",
    "Pill",
    "Stat",
    "Callout",
    "Table",
    "Select",
    "TextInput",
    "TextArea",
    "Toggle",
    "Checkbox",
    "CollapsibleSection",
    "UsageBar",
    "Swatch",
    "BarChart",
    "LineChart",
    "PieChart",
  ])
    sdk[component] = component;

  // 仅提供 Canvas SDK（优先自有模块名 "meshagent/canvas"，兼容历史 "cursor/canvas"）与等价的 React Hook。
  const frozenSdk = Object.freeze(sdk);
  globalThis.React = React;
  globalThis.module = { exports: {} };
  globalThis.exports = globalThis.module.exports;
  globalThis.require = (name) => {
    if (name === "meshagent/canvas" || name === "cursor/canvas") return frozenSdk;
    if (name === "react") return React;
    throw new Error(`画布不支持导入 ${name}`);
  };

  // 只提供当前画布的滚动语义；实际 DOM、根页面与所有原生接口均在虚拟机之外。
  const scroller = {
    style: { scrollbarGutter: "stable" },
    scrollTo: (options) => {
      view.push({ type: "scroll", top: Number(options?.top) || 0 });
    },
  };
  globalThis.document = Object.freeze({ scrollingElement: scroller, documentElement: scroller });

  const pathId = (ids, used, path) => {
    used.add(path);
    if (!ids.has(path)) ids.set(path, String(++sequence));
    return ids.get(path);
  };

  function childKey(item, index) {
    return item?.marker === marker && item.props?.key != null
      ? `key:${String(item.props.key)}`
      : String(index);
  }

  function encode(value, path, depth = 0) {
    if (depth > 80 || ++nodeCount > 80000) throw new Error("画布内容超出预览上限");
    if (value == null || typeof value === "boolean" || typeof value === "string")
      return value ?? null;
    if (typeof value === "number") return Number.isFinite(value) ? value : null;
    if (typeof value === "function") {
      const id = pathId(handlerIds, usedHandlers, path);
      handlers.set(id, value);
      return { event: id };
    }
    if (Array.isArray(value))
      return value.map((item, index) =>
        encode(item, `${path}/${childKey(item, index)}`, depth + 1),
      );
    if (typeof value !== "object") return null;
    if (value.marker === marker) {
      const { type, props } = value;
      if (type === fragment) return encode(props.children, path, depth + 1);
      if (typeof type === "function") {
        const key = `${path}/${type.name || "组件"}/${props.key ?? ""}`;
        usedSlots.add(key);
        if (!slots.has(key)) slots.set(key, []);
        const previous = active;
        active = { values: slots.get(key), index: 0 };
        let result;
        try {
          result = type(props);
        } finally {
          active = previous;
        }
        return encode(result, key, depth + 1);
      }
      if (typeof type !== "string") throw new Error("画布引用了不可用组件");
      const nodeProps = encode(props, `${path}/props`, depth + 1);
      if (props.ref) {
        const id = pathId(viewIds, usedViews, path);
        const handle = { scrollIntoView: () => view.push({ type: "focus", id }) };
        if (typeof props.ref === "function") props.ref(handle);
        else if (typeof props.ref === "object") props.ref.current = handle;
        nodeProps.viewId = id;
      }
      return { marker, type, props: nodeProps };
    }
    const out = Object.create(null);
    for (const key of Object.keys(value)) {
      if (key === "__proto__" || key === "constructor" || key === "prototype" || key === "ref")
        continue;
      out[key] = encode(value[key], `${path}/${key}`, depth + 1);
    }
    return out;
  }

  function prune(map, used, cleanup) {
    for (const [key, value] of map) {
      if (used.has(key)) continue;
      if (cleanup) cleanup(value);
      map.delete(key);
    }
  }

  function render() {
    for (let pass = 0; pass < 12; pass++) {
      changed = false;
      nodeCount = 0;
      pendingEffects = [];
      usedSlots = new Set();
      usedHandlers = new Set();
      usedViews = new Set();
      handlers.clear();
      const tree = encode(createElement(root, {}), "root");
      prune(slots, usedSlots, (values) =>
        values.forEach((slot) => {
          if (typeof slot.cleanup === "function") slot.cleanup();
        }),
      );
      prune(handlerIds, usedHandlers);
      prune(viewIds, usedViews);
      for (const effect of pendingEffects) effect();
      if (!changed) {
        let state = "";
        const ownKeys = Object.keys(localState);
        if (ownKeys.length === 0) {
          state = "{}";
        } else {
          try {
            const serialized = JSON.stringify(localState);
            if (typeof serialized === "string" && serialized.length <= 262144 && serialized !== "{}") {
              state = serialized;
            }
          } catch {
            // 循环引用或 BigInt 等不可序列化状态仅跳过持久化，避免崩溃或误删既有存档。
            state = "";
          }
        }
        const result = JSON.stringify({
          tree,
          view,
          state,
        });
        view = [];
        if (result.length > 4000000) throw new Error("画布渲染数据超出预览上限");
        return result;
      }
    }
    throw new Error("画布重复更新次数过多");
  }

  globalThis.meshCanvasStart = (kind, data, persisted) => {
    themeKind = kind === "dark" ? "dark" : "light";
    for (const [key, value] of Object.entries(JSON.parse(data) || {}))
      savedState.set(key, { value });
    for (const [key, value] of Object.entries(JSON.parse(persisted) || {})) {
      savedState.set(key, { value });
      localState[key] = value;
    }
    root = globalThis.module.exports.default;
    if (typeof root !== "function") throw new Error("画布必须默认导出组件");
    return render();
  };
  globalThis.meshCanvasEvent = (id, value) => {
    const handler = handlers.get(id);
    if (!handler) return render();
    if (value && typeof value === "object" && value.eventType) {
      handler({ ...value, preventDefault() {}, stopPropagation() {} });
    } else {
      handler(value);
    }
    return render();
  };
  globalThis.meshCanvasTheme = (kind) => {
    themeKind = kind === "dark" ? "dark" : "light";
    return render();
  };
})();
