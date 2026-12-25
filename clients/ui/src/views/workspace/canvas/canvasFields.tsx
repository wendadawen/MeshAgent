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
  // 受控属性同步后记录最新受控值，仅忽略同值的程序性 toggle，绝不吞掉 Worker 未回包前的连续用户切换。
  useLayoutEffect(() => {
    if (controlled) lastOpenRef.current = Boolean(args.controlledOpen);
  }, [controlled, args.controlledOpen]);
  const onToggle = (e: SyntheticEvent<HTMLDetailsElement>) => {
    if (e.target !== e.currentTarget) return;
    const nextOpen = e.currentTarget.open;
    if (lastOpenRef.current === nextOpen) return;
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
  const controlled = props.value !== undefined;
  const initialValue = controlled ? text(props.value) : text(props.defaultValue);
  const [value, setValue] = useState(initialValue);
  const focused = useRef(false);
  // 记录发起本地编辑时的 props 快照；一旦 Worker 返回新一帧 props（即使值被规范/拒绝而未变）即视为该轮编辑已落定。
  const pendingPropsRef = useRef<Record<string, unknown> | null>(null);

  useEffect(() => {
    if (!controlled) {
      pendingPropsRef.current = null;
      return;
    }
    if (pendingPropsRef.current !== null && pendingPropsRef.current !== props) {
      pendingPropsRef.current = null;
    }
    if (!focused.current && pendingPropsRef.current === null) {
      setValue(text(props.value));
    }
  }, [controlled, props]);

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
      if (controlled && pendingPropsRef.current === null) {
        setValue(text(props.value));
      }
    },
    onChange: (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      const next = event.target.value;
      setValue(next);
      if (controlled) {
        pendingPropsRef.current = next === text(props.value) ? null : props;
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
