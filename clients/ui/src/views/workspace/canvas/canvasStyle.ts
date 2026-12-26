// 画布只允许容器内布局和语义颜色，不转发外部资源或脱离容器的定位。

import { recordOf } from "./types";

export function canvasCss(value: unknown, pixels = false): string | undefined {
  if (typeof value === "number" && Number.isFinite(value) && Math.abs(value) <= 10000) {
    return pixels ? `${value}px` : String(value);
  }
  if (
    typeof value !== "string" ||
    value.length > 200 ||
    /\/\*|\*\/|[;{}@\\:]|url\s*\(|expression\s*\(|image-set\s*\(/i.test(value)
  )
    return undefined;
  if (!/^[\w\s#.,%()+\-/*]+$/.test(value)) return undefined;
  // 仅使用应用公开的主题变量，避免画布引用其它界面内部样式。
  const vars = [...value.matchAll(/var\s*\(\s*(--[\w-]+)/gi)];
  if (vars.some((m) => !/^--(?:color-|canvas-series-|font-|fs-|radius-)/.test(m[1] ?? ""))) {
    return undefined;
  }
  return value;
}

const STYLE_PROPS: Record<string, [string, boolean]> = {
  color: ["color", false],
  backgroundColor: ["background", false],
  background: ["background", false],
  width: ["width", true],
  height: ["height", true],
  maxWidth: ["max-width", true],
  minWidth: ["min-width", true],
  minHeight: ["min-height", true],
  maxHeight: ["max-height", true],
  padding: ["padding", true],
  margin: ["margin", true],
  paddingTop: ["padding-top", true],
  paddingBottom: ["padding-bottom", true],
  paddingLeft: ["padding-left", true],
  paddingRight: ["padding-right", true],
  marginTop: ["margin-top", true],
  marginBottom: ["margin-bottom", true],
  marginLeft: ["margin-left", true],
  marginRight: ["margin-right", true],
  borderColor: ["border-color", false],
  borderRadius: ["border-radius", true],
  border: ["border", false],
  borderTop: ["border-top", false],
  borderBottom: ["border-bottom", false],
  fontSize: ["font-size", true],
  fontWeight: ["font-weight", false],
  lineHeight: ["line-height", false],
  fontFamily: ["font-family", false],
  fontVariantNumeric: ["font-variant-numeric", false],
  letterSpacing: ["letter-spacing", true],
  textAlign: ["text-align", false],
  textDecoration: ["text-decoration", false],
  textOverflow: ["text-overflow", false],
  gap: ["gap", true],
  flex: ["flex", false],
  flexGrow: ["flex-grow", false],
  flexShrink: ["flex-shrink", false],
  alignItems: ["align-items", false],
  alignSelf: ["align-self", false],
  justifyContent: ["justify-content", false],
  gridTemplateColumns: ["grid-template-columns", false],
  display: ["display", false],
  flexDirection: ["flex-direction", false],
  flexWrap: ["flex-wrap", false],
  whiteSpace: ["white-space", false],
  opacity: ["opacity", false],
  cursor: ["cursor", false],
  overflow: ["overflow", false],
};

const appliedPropsByElement = new WeakMap<Element, Set<string>>();

export function applyCanvasStyle(
  element: HTMLElement | SVGElement | null,
  props: Record<string, unknown>,
) {
  if (!element) return;
  const prevProps = appliedPropsByElement.get(element);
  const nextProps = new Set<string>();
  const entries: Array<readonly [string, string]> = [];
  const collect = (prop: string, value: unknown, pixels = false) => {
    const valid = canvasCss(value, pixels);
    if (valid !== undefined) {
      nextProps.add(prop);
      entries.push([prop, valid]);
    }
  };
  collect("gap", props.gap, true);
  collect("align-items", props.align);
  collect("justify-content", props.justify);
  collect("flex-wrap", props.wrap ? "wrap" : undefined);
  if (typeof props.columns === "number") {
    if (Number.isFinite(props.columns)) {
      collect(
        "grid-template-columns",
        `repeat(${Math.max(1, Math.min(12, Math.floor(props.columns)))},minmax(0,1fr))`,
      );
    }
  } else collect("grid-template-columns", props.columns);
  for (const [key, value] of Object.entries(recordOf(props.style))) {
    const entry = Object.hasOwn(STYLE_PROPS, key) ? STYLE_PROPS[key] : undefined;
    if (entry) collect(entry[0], value, entry[1]);
  }
  if (prevProps) {
    for (const prop of prevProps) {
      if (!nextProps.has(prop)) element.style.removeProperty(prop);
    }
  }
  for (const [prop, valid] of entries) {
    element.style.setProperty(prop, valid);
  }
  if (nextProps.size > 0) appliedPropsByElement.set(element, nextProps);
  else if (prevProps) appliedPropsByElement.delete(element);
}
