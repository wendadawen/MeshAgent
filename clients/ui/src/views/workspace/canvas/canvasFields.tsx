// 画布文本输入与折叠块：从节点映射中拆出，避免单文件越过行数上限。

import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type SyntheticEvent,
} from "react";
import { applyCanvasStyle } from "./canvasStyle";
import { text } from "./types";
import styles from "./CanvasPreview.module.css";

export function CanvasDetails(args: {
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

export function CanvasTextField({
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
