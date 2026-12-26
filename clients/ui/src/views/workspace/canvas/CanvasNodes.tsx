// 将虚拟机输出的声明式节点映射到可信组件。事件只传递基本值或有限的按键语义。

import { createElement, Fragment, type ReactNode } from "react";
import { CanvasDetails, CanvasTextField } from "./canvasFields";
import { Button, Switch } from "../../../components/controls";
import { CanvasChart, chartColor } from "./CanvasCharts";
import { applyCanvasStyle, canvasCss } from "./canvasStyle";
import {
  array,
  eventId,
  isCanvasNode,
  recordOf,
  text,
  type CanvasInput,
  type CanvasNode,
} from "./types";
import styles from "./CanvasPreview.module.css";

export interface CanvasRenderer {
  onEvent: (id: string, value: CanvasInput) => void;
  onOpenLink: (href: string) => void;
}

const tones = new Set(
  "success danger warning info neutral secondary tertiary quaternary added deleted renamed".split(
    " ",
  ),
);
const tone = (value: unknown) => {
  const key = text(value);
  return tones.has(key) ? key : undefined;
};
const primitive = (value: unknown): string | number | undefined =>
  typeof value === "string" || typeof value === "number" ? value : undefined;

const categoryColors: Record<string, string> = {
  gray: "var(--color-text-3)",
  green: "var(--color-ok)",
  red: "var(--color-err)",
  blue: "var(--color-accent)",
  purple: "var(--canvas-series-3)",
  orange: "var(--canvas-series-4)",
  yellow: "var(--color-warn)",
  pink: "var(--canvas-series-5)",
  teal: "var(--canvas-series-6)",
};

function categoryColor(value: unknown, index = 0) {
  const key = text(value);
  return (
    (Object.hasOwn(categoryColors, key) ? categoryColors[key] : undefined) ?? chartColor(index)
  );
}

export function CanvasContent({
  value,
  renderer,
}: {
  value: unknown;
  renderer: CanvasRenderer;
}): ReactNode {
  if (typeof value === "string" || typeof value === "number") return value;
  if (Array.isArray(value)) {
    return value.map((item, index) => (
      <Fragment
        key={
          isCanvasNode(item) && primitive(item.props.key) !== undefined
            ? `k:${text(item.props.key)}`
            : `i:${index}`
        }
      >
        <CanvasContent value={item} renderer={renderer} />
      </Fragment>
    ));
  }
  if (!isCanvasNode(value)) return null;
  const nodeKey = primitive(value.props.key);
  return (
    <CanvasElement
      key={nodeKey !== undefined ? `k:${text(nodeKey)}` : undefined}
      node={value}
      renderer={renderer}
    />
  );
}

const svgTags = new Set(
  "svg g path circle rect line polyline polygon text title ellipse".split(" "),
);
const svgAttributes = [
  "viewBox width height x y x1 x2 y1 y2 cx cy r rx ry d points",
  "strokeWidth strokeDasharray strokeDashoffset strokeLinecap strokeLinejoin",
  "fillOpacity strokeOpacity opacity textAnchor fontSize fontWeight",
  "transform fillRule clipRule preserveAspectRatio",
]
  .join(" ")
  .split(" ");

const SVG_NUMERIC = new Set(
  "width height x y x1 x2 y1 y2 cx cy r rx ry strokeWidth fontSize opacity fillOpacity strokeOpacity".split(
    " ",
  ),
);

const SVG_NUMERIC_STR_RE =
  /^\s*([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?|infinity|nan)\s*([a-z%]*)\s*$/i;

function svgAttrValue(key: string, value: string | number): string | number | undefined {
  if (typeof value === "number") {
    if (!Number.isFinite(value)) return undefined;
    return Math.min(1_000_000, Math.max(-1_000_000, value));
  }
  if (SVG_NUMERIC.has(key)) {
    const match = SVG_NUMERIC_STR_RE.exec(value);
    if (!match) return undefined;
    const num = Number(match[1]);
    if (!Number.isFinite(num)) return undefined;
    const clamped = Math.min(1_000_000, Math.max(-1_000_000, num));
    const unit = match[2] ?? "";
    return unit ? `${clamped}${unit}` : clamped;
  }
  return value.length <= 30000 ? value : undefined;
}

const BOX_CLASSES: Record<string, string | undefined> = {
  Stack: styles.stack,
  Row: styles.row,
  Grid: styles.grid,
  CardBody: styles.cardBody,
};
const TAG_WRAPPERS: Record<string, [keyof HTMLElementTagNameMap, string | undefined]> = {
  H1: ["h1", styles.h1],
  H2: ["h2", styles.h2],
  H3: ["h3", styles.h3],
  Code: ["code", styles.code],
};
const RAW_HTML_TAGS = new Set("div span strong em p small label pre ul ol li".split(" "));

function CanvasElement({ node, renderer }: { node: CanvasNode; renderer: CanvasRenderer }) {
  const p = node.props;
  const content = (value: unknown) => <CanvasContent value={value} renderer={renderer} />;
  const children = content(p.children);
  const send = (key: string, value: CanvasInput = null) => {
    const id = eventId(p[key]);
    if (id) renderer.onEvent(id, value);
  };
  const apply = (el: HTMLElement | SVGElement | null) => applyCanvasStyle(el, p);
  const viewId = /^\d{1,12}$/.test(text(p.viewId)) ? text(p.viewId) : undefined;
  const box = (className: string | undefined, value: ReactNode = children) => (
    <div
      ref={apply}
      className={`${styles.node} ${className ?? ""}`}
      data-tone={tone(p.tone)}
      data-canvas-view={viewId}
    >
      {value}
    </div>
  );
  const click = () => send("onClick", { eventType: "mouse" });
  const rawEvents = {
    onClick: eventId(p.onClick)
      ? (e: React.MouseEvent) => {
          e.stopPropagation();
          click();
        }
      : undefined,
    onKeyDown: eventId(p.onKeyDown)
      ? (e: React.KeyboardEvent) => {
          if ((e.key === "Enter" || e.key === " ") && !e.repeat) {
            e.preventDefault();
            e.stopPropagation();
            send("onKeyDown", { eventType: "keyboard", key: e.key });
          }
        }
      : undefined,
    onMouseEnter: eventId(p.onMouseEnter)
      ? () => send("onMouseEnter", { eventType: "mouse" })
      : undefined,
    onMouseLeave: eventId(p.onMouseLeave)
      ? () => send("onMouseLeave", { eventType: "mouse" })
      : undefined,
    onFocus: eventId(p.onFocus) ? () => send("onFocus", { eventType: "focus" }) : undefined,
    onBlur: eventId(p.onBlur) ? () => send("onBlur", { eventType: "focus" }) : undefined,
  };

  if (Object.hasOwn(BOX_CLASSES, node.type)) return box(BOX_CLASSES[node.type]);
  if (Object.hasOwn(TAG_WRAPPERS, node.type)) {
    const [tag, cls] = TAG_WRAPPERS[node.type]!;
    return createElement(tag, { ref: apply, className: `${styles.node} ${cls ?? ""}` }, children);
  }
  if (RAW_HTML_TAGS.has(node.type)) {
    return createElement(
      node.type,
      {
        ref: apply,
        className: styles.node,
        title: text(p.title) || undefined,
        role: text(p.role) || undefined,
        tabIndex: p.tabIndex === 0 || p.tabIndex === -1 ? p.tabIndex : undefined,
        "data-canvas-view": viewId,
        ...rawEvents,
      },
      children,
    );
  }

  switch (node.type) {
    case "Divider":
      return <hr ref={apply} className={`${styles.node} ${styles.divider}`} />;
    case "Spacer":
      return <span className={styles.spacer} />;
    case "Text":
      return (
        <span
          ref={apply}
          className={`${styles.node} ${styles.text}`}
          data-tone={tone(p.tone)}
          data-size={text(p.size)}
          data-weight={text(p.weight)}
        >
          {children}
        </span>
      );
    case "Link":
    case "a":
      return (
        <button
          ref={apply}
          type="button"
          role="link"
          className={`${styles.node} ${styles.link}`}
          title={text(p.href)}
          onClick={(e) => {
            e.stopPropagation();
            if (eventId(p.onClick)) click();
            else renderer.onOpenLink(text(p.href));
          }}
        >
          {children}
        </button>
      );
    case "Card": {
      if (!p.collapsible) return box(p.variant === "borderless" ? styles.borderless : styles.card);
      const parts = Array.isArray(p.children) ? p.children : p.children == null ? [] : [p.children];
      const first = parts[0];
      const hasHeader = isCanvasNode(first) && first.type === "CardHeader";
      return (
        <CanvasDetails
          props={p}
          className={`${styles.node} ${styles.card}`}
          controlledOpen={typeof p.open === "boolean" ? p.open : undefined}
          defaultOpen={Boolean(p.defaultOpen)}
          onOpenChange={eventId(p.onOpenChange) ? (open) => send("onOpenChange", open) : undefined}
          summary={hasHeader ? content(first.props.children ?? first.props.title) : "详情"}
        >
          {content(hasHeader ? parts.slice(1) : parts)}
        </CanvasDetails>
      );
    }
    case "CardHeader":
      return box(
        styles.cardHead,
        <div className={styles.row}>
          <div>
            {content(p.children ?? p.title)}
            {p.detail != null ? <div className={styles.detail}>{content(p.detail)}</div> : null}
          </div>
          <span className={styles.trailing}>{content(p.trailing)}</span>
        </div>,
      );
    case "Button":
    case "IconButton":
      return (
        <Button
          className={styles.actionButton}
          variant={
            p.variant === "primary" ? "primary" : p.variant === "danger" ? "danger" : "ghost"
          }
          size="sm"
          title={text(p.title)}
          disabled={Boolean(p.disabled)}
          aria-label={text(p["aria-label"]) || undefined}
          onClick={click}
        >
          {content(p.children ?? p.label)}
        </Button>
      );
    case "button":
      return (
        <button
          ref={apply}
          type="button"
          className={`${styles.node} ${styles.rawButton}`}
          title={text(p.title)}
          aria-label={text(p["aria-label"]) || undefined}
          disabled={Boolean(p.disabled)}
          {...rawEvents}
        >
          {children}
        </button>
      );
    case "Pill":
      return (
        <button
          ref={apply}
          type="button"
          className={`${styles.node} ${styles.pill}`}
          data-tone={tone(p.tone)}
          data-active={Boolean(p.active)}
          disabled={Boolean(p.disabled)}
          title={text(p.title)}
          onClick={eventId(p.onClick) ? click : undefined}
        >
          {content(p.leadingContent)}
          {children}
          {content(p.keyboardHint)}
        </button>
      );
    case "Stat":
      return box(
        styles.stat,
        <>
          <strong data-tone={tone(p.tone)}>{content(p.value)}</strong>
          <span>{text(p.label)}</span>
        </>,
      );
    case "Callout":
      return box(
        styles.callout,
        <>
          {p.title != null ? <strong>{content(p.title)}</strong> : null}
          {children}
        </>,
      );
    case "Select":
      return (
        <select
          ref={apply}
          className={`${styles.node} ${styles.input}`}
          value={text(p.value)}
          aria-label={text(p.placeholder) || "画布筛选"}
          disabled={Boolean(p.disabled)}
          onChange={(e) => send("onChange", e.target.value)}
        >
          {p.placeholder ? (
            <option value="" disabled>
              {text(p.placeholder)}
            </option>
          ) : null}
          {array(p.options)
            .map(recordOf)
            .map((option, index) => (
              <option
                key={`${index}:${text(option.value)}`}
                value={text(option.value)}
                disabled={Boolean(option.disabled)}
              >
                {text(option.label)}
              </option>
            ))}
        </select>
      );
    case "Toggle":
      return (
        <Switch
          on={Boolean(p.checked)}
          label={text(p.label) || "开关"}
          disabled={Boolean(p.disabled)}
          onChange={(value) => send("onChange", value)}
        />
      );
    case "Checkbox":
      return (
        <label className={styles.checkbox}>
          <input
            type="checkbox"
            checked={Boolean(p.checked)}
            disabled={Boolean(p.disabled)}
            onChange={(e) => send("onChange", e.target.checked)}
          />
          {content(p.label)}
        </label>
      );
    case "TextInput":
    case "TextArea":
      return (
        <CanvasTextField
          props={p}
          multiline={node.type === "TextArea"}
          hasOnChange={Boolean(eventId(p.onChange))}
          onChange={(value) => send("onChange", value)}
        />
      );
    case "CollapsibleSection":
      return (
        <CanvasDetails
          props={p}
          className={`${styles.node} ${styles.disclosure}`}
          defaultOpen={Boolean(p.defaultOpen)}
          summary={
            <>
              {content(p.leading)}
              {text(p.title)} {p.count != null ? text(p.count) : ""}
              <span className={styles.trailing}>{content(p.trailing)}</span>
            </>
          }
        >
          {children}
        </CanvasDetails>
      );
    case "Swatch":
      return (
        <svg width="14" height="14" aria-hidden="true">
          <rect width="14" height="14" rx="3" fill={categoryColor(p.color)} />
        </svg>
      );
    case "UsageBar": {
      const segments = array(p.segments).slice(0, 24).map(recordOf);
      const rawTotal = Number(p.total);
      const total = Number.isFinite(rawTotal) && rawTotal > 0 ? Math.min(rawTotal, 1e12) : 1;
      let sum = 0;
      return box(
        styles.stack,
        <>
          <div className={styles.row}>
            {content(p.topLeftLabel)}
            <span className={styles.trailing}>{content(p.topRightLabel)}</span>
          </div>
          <div className={styles.usage}>
            {segments.map((segment, index) => {
              const raw = Number(segment.value);
              const value = Number.isFinite(raw) ? Math.max(0, Math.min(total, raw)) : 0;
              sum += value;
              return (
                <span
                  key={text(segment.id) ? `${index}:${text(segment.id)}` : `i:${index}`}
                  title={`${text(segment.id)}: ${value}`}
                  ref={(el) => {
                    el?.style.setProperty("--cv-grow", String(value));
                    el?.style.setProperty("--cv-segment", categoryColor(segment.color, index));
                  }}
                />
              );
            })}
            {total > sum ? (
              <span ref={(el) => el?.style.setProperty("--cv-grow", String(total - sum))} />
            ) : null}
          </div>
        </>,
      );
    }
    case "Table": {
      const headers = array(p.headers).slice(0, 32);
      const rows = array(p.rows).slice(0, 200);
      const align = array(p.columnAlign);
      const alignment = (i: number) =>
        align[i] === "right" ? "right" : align[i] === "center" ? "center" : "left";
      return (
        <div
          ref={apply}
          className={`${styles.node} ${styles.tableWrap}`}
          data-framed={Boolean(p.framed)}
          data-wide={headers.length > 3}
        >
          <table className={styles.table} data-striped={Boolean(p.striped)}>
            <thead>
              <tr>
                {headers.map((header, i) => (
                  <th key={i} data-align={alignment(i)}>
                    {content(header)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map((row, i) => (
                <tr key={i} data-tone={tone(array(p.rowTone)[i])}>
                  {headers.map((_, j) => (
                    <td key={j} data-align={alignment(j)}>
                      {content(array(row)[j])}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      );
    }
    case "BarChart":
    case "LineChart":
    case "PieChart":
      return <CanvasChart type={node.type} props={p} />;
    default: {
      if (!svgTags.has(node.type))
        return <span className={styles.unsupported}>画布包含尚不支持的组件 {node.type}</span>;
      const attrs: Record<string, string | number> = {};
      for (const key of svgAttributes) {
        const value = primitive(p[key]);
        if (value === undefined) continue;
        const next = svgAttrValue(key, value);
        if (next !== undefined) attrs[key] = next;
      }
      for (const key of ["fill", "stroke"]) {
        const value = canvasCss(p[key]);
        if (value !== undefined) attrs[key] = value;
      }
      return createElement(
        node.type,
        { ...attrs, ref: apply, className: styles.svgNode, ...rawEvents },
        children,
      );
    }
  }
}
