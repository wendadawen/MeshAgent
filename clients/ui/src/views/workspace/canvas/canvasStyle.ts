// 画布只允许容器内布局和语义颜色，不转发外部资源或脱离容器的定位。

import { recordOf } from "./types";

export function canvasCss(value: unknown, pixels = false): string | undefined {
  if (typeof value === "number" && Number.isFinite(value) && Math.abs(value) <= 10000) {
    return pixels ? `${value}px` : String(value);
  }
  if (
    typeof value !== "string" ||
    value.length > 200 ||
    /[;{}@\\:]|url\s*\(|expression\s*\(|image-set\s*\(/i.test(value)
  )
    return undefined;
  if (!/^[\w\s#.,%()+\-/*]+$/.test(value)) return undefined;
  // 仅使用应用公开的主题变量，避免画布引用其它界面内部样式。
  const vars = [...value.matchAll(/var\s*\(\s*(--[\w-]+)/gi)];
  if (
    vars.some((match) => !/^--(?:color-|canvas-series-|font-|fs-|radius-)/.test(match[1] ?? ""))
  ) {
    return undefined;
  }
  return value;
}

const styleVars: Record<string, [string, boolean]> = {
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
  fontVariantNumeric: ["font-numeric", false],
  letterSpacing: ["letter-spacing", true],
  textAlign: ["text-align", false],
  textDecoration: ["text-decoration", false],
  textOverflow: ["text-overflow", false],
  gap: ["gap", true],
  flex: ["flex", false],
  flexGrow: ["grow", false],
  flexShrink: ["shrink", false],
  alignItems: ["align", false],
  alignSelf: ["align-self", false],
  justifyContent: ["justify", false],
  gridTemplateColumns: ["columns", false],
  display: ["display", false],
  flexDirection: ["direction", false],
  flexWrap: ["wrap", false],
  whiteSpace: ["white-space", false],
  opacity: ["opacity", false],
  cursor: ["cursor", false],
  overflow: ["overflow", false],
};

export function applyCanvasStyle(
  element: HTMLElement | SVGElement | null,
  props: Record<string, unknown>,
) {
  if (!element) return;
  // 复用节点时清理旧变量，避免上一帧样式残留。
  for (const [name] of Object.values(styleVars)) {
    element.style.removeProperty(`--cv-${name}`);
    element.removeAttribute(`data-cv-${name}`);
  }
  const set = (name: string, value: unknown, pixels = false) => {
    const valid = canvasCss(value, pixels);
    if (valid !== undefined) {
      element.style.setProperty(`--cv-${name}`, valid);
      element.setAttribute(`data-cv-${name}`, "");
    }
  };
  set("gap", props.gap, true);
  set("align", props.align);
  set("justify", props.justify);
  set("wrap", props.wrap ? "wrap" : undefined);
  if (typeof props.columns === "number") {
    set("columns", `repeat(${Math.max(1, Math.min(12, Math.floor(props.columns)))},minmax(0,1fr))`);
  } else set("columns", props.columns);
  for (const [key, value] of Object.entries(recordOf(props.style))) {
    if (!Object.hasOwn(styleVars, key)) continue;
    const entry = styleVars[key];
    if (entry) set(entry[0], value, entry[1]);
  }
}
