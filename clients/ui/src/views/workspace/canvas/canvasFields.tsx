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
  const lastOpenRef = useRef<boolean>(controlled ? Boolean(args.controlledOpen) : args.defaultOpen);
  // 非受控折叠块仅在挂载时按 defaultOpen 初始化一次，避免后续画布重绘覆盖用户切换态。
  useLayoutEffect(() => {
    if (initialOpenRef.current !== null && detailsRef.current)
      detailsRef.current.open = initialOpenRef.current;
  }, []);
  // 受控属性同步后记录最新受控值，仅忽略同值的程序性 toggle，并在 Worker 拒绝变更时回弹 DOM。
  useLayoutEffect(() => {
    if (!controlled) return;
    const expected = Boolean(args.controlledOpen);
    lastOpenRef.current = expected;
    if (detailsRef.current && detailsRef.current.open !== expected) {
      detailsRef.current.open = expected;
    }
  }, [controlled, args.controlledOpen, args.props]);
  const onToggle = (e: SyntheticEvent<HTMLDetailsElement>) => {
    if (e.target !== e.currentTarget) return;
    const nextOpen = e.currentTarget.open;
    if (lastOpenRef.current === nextOpen) return;
    if (controlled && !args.onOpenChange) {
      e.currentTarget.open = Boolean(args.controlledOpen);
      return;
    }
    lastOpenRef.current = nextOpen;
    args.onOpenChange?.(nextOpen);
  };
  return (
    <details
      ref={(el) => {
        detailsRef.current = el;
        applyCanvasStyle(el, args.props);
      }}
      className={args.className}
      onToggle={onToggle}
      {...(controlled ? { open: args.controlledOpen } : {})}
    >
      <summary>{args.summary}</summary>
      {args.children}
    </details>
  );
}

export function CanvasTextField({
  props,
  multiline,
  hasOnChange = true,
  onChange,
}: {
  props: Record<string, unknown>;
  multiline: boolean;
  hasOnChange?: boolean;
  onChange: (value: string) => void;
}) {
  const controlled = props.value !== undefined;
  const controlledText = controlled ? text(props.value) : "";
  const initialValue = controlled ? controlledText : text(props.defaultValue);
  const [value, setValue] = useState(initialValue);
  const focused = useRef(false);
  // 记录待确认的本地编辑值与当时受控基线值；仅在 Worker 真正变更受控值或失焦确认时复位，避免无关重绘（如 theme）覆盖草稿。
  const pendingRef = useRef<{ baseline: string; draft: string } | null>(null);

  useEffect(() => {
    if (!controlled) {
      pendingRef.current = null;
      return;
    }
    const pending = pendingRef.current;
    if (pending) {
      // Worker 推送了新的受控值（包括规范化值），立即接纳并清除待确认态。
      if (controlledText !== pending.baseline) {
        pendingRef.current = null;
        setValue(controlledText);
      }
      return;
    }
    if (!focused.current) {
      setValue(controlledText);
    }
  }, [controlled, controlledText]);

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
      if (controlled) {
        if (!hasOnChange || pendingRef.current === null) {
          pendingRef.current = null;
          setValue(controlledText);
        }
      }
    },
    onChange: (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      const next = event.target.value;
      if (controlled && !hasOnChange) {
        pendingRef.current = null;
        setValue(next);
        return;
      }
      setValue(next);
      if (controlled) {
        pendingRef.current =
          next === controlledText ? null : { baseline: controlledText, draft: next };
      }
      onChange(next);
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
