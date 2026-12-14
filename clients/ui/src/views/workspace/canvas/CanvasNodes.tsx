// 将虚拟机输出的声明式节点映射到可信组件。事件只传递基本值或有限的按键语义。

import {
  createElement,
  Fragment,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type SyntheticEvent,
} from "react";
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
            ? text(item.props.key)
            : index
        }
      >
        <CanvasContent value={item} renderer={renderer} />
      </Fragment>
    ));
  }
  if (!isCanvasNode(value)) return null;
  return <CanvasElement node={value} renderer={renderer} />;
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

function CanvasDetails(args: {
  props: Record<string, unknown>;
  className: string;
  controlledOpen?: boolean;
  defaultOpen: boolean;
  onOpenChange?: (open: boolean) => void;
  summary: ReactNode;
  children: ReactNode;
}) {
  const detailsRef = useRef<HTMLDetailsElement | null>(null);
  const controlled = args.controlledOpen !== undefined;
  const initialOpenRef = useRef<boolean | null>(controlled ? null : args.defaultOpen);
  // 非受控折叠块仅在挂载时按 defaultOpen 初始化一次，避免后续画布重绘覆盖用户切换态。
  useLayoutEffect(() => {
    if (initialOpenRef.current !== null && detailsRef.current)
      detailsRef.current.open = initialOpenRef.current;
  }, []);
  const onToggle = (e: SyntheticEvent<HTMLDetailsElement>) => {
    if (args.controlledOpen !== e.currentTarget.open) args.onOpenChange?.(e.currentTarget.open);
  };
  return (
    <details
      ref={(el) => {
        detailsRef.current = el;
        applyCanvasStyle(el, args.props);
      }}
      className={args.className}
      {...(controlled ? { open: args.controlledOpen, onToggle } : {})}
    >
      <summary>{args.summary}</summary>
      {args.children}
    </details>
  );
}

function CanvasTextField({
  props,
  multiline,
  onChange,
}: {
  props: Record<string, unknown>;
  multiline: boolean;
  onChange: (value: string) => void;
}) {
  const [value, setValue] = useState(text(props.value));
  const focused = useRef(false);
  useEffect(() => {
    if (!focused.current) setValue(text(props.value));
  }, [props.value]);
  const controls = {
    className: `${styles.node} ${styles.input}`,
    value,
    placeholder: text(props.placeholder),
    disabled: Boolean(props.disabled),
    onFocus: () => {
      focused.current = true;
    },
    onBlur: () => {
      focused.current = false;
      setValue(text(props.value));
    },
    onChange: (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      setValue(event.target.value);
      onChange(event.target.value);
    },
  };
  return multiline ? (
    <textarea
      {...controls}
      ref={(el) => applyCanvasStyle(el, props)}
      rows={Math.max(2, Math.min(12, Number(props.rows) || 3))}
    />
  ) : (
    <input
      {...controls}
      ref={(el) => applyCanvasStyle(el, props)}
      type={
        ["text", "email", "number", "url", "search", "password"].includes(text(props.type))
          ? text(props.type)
          : "text"
      }
    />
  );
}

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

  switch (node.type) {
    case "Stack":
      return box(styles.stack);
    case "Row":
      return box(styles.row);
    case "Grid":
      return box(styles.grid);
    case "Divider":
      return <hr ref={apply} className={`${styles.node} ${styles.divider}`} />;
    case "Spacer":
      return <span className={styles.spacer} />;
    case "H1":
      return (
        <h1 ref={apply} className={`${styles.node} ${styles.h1}`}>
          {children}
        </h1>
      );
    case "H2":
      return (
        <h2 ref={apply} className={`${styles.node} ${styles.h2}`}>
          {children}
        </h2>
      );
    case "H3":
      return (
        <h3 ref={apply} className={`${styles.node} ${styles.h3}`}>
          {children}
        </h3>
      );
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
    case "Code":
      return (
        <code ref={apply} className={`${styles.node} ${styles.code}`}>
          {children}
        </code>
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
          onOpenChange={(open) => send("onOpenChange", open)}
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
    case "CardBody":
      return box(styles.cardBody);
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
            .map((option) => (
              <option
                key={text(option.value)}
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
      const segments = array(p.segments).map(recordOf);
      const total = Math.max(1, Number(p.total) || 1);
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
              const value = Math.max(0, Number(segment.value) || 0);
              sum += value;
              return (
                <span
                  key={text(segment.id) || index}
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
      const headers = array(p.headers);
      const rows = array(p.rows);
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
    case "div":
    case "span":
    case "strong":
    case "em":
    case "p":
    case "small":
    case "label":
    case "pre":
    case "ul":
    case "ol":
    case "li":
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
    default: {
      if (!svgTags.has(node.type))
        return <span className={styles.unsupported}>画布包含尚不支持的组件 {node.type}</span>;
      const attrs: Record<string, string | number> = {};
      for (const key of svgAttributes) {
        const value = primitive(p[key]);
        if (value !== undefined && String(value).length <= 30000) attrs[key] = value;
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
