// 点击即改的单行文字：回车或失焦提交，Esc 取消；外观由调用方的样式类决定。

import { useEffect, useRef, useState } from "react";
import { isComposing, isPlainEnter, useCompositionGuard } from "./keys";

export function EditableText(props: {
  value: string;
  displayValue?: string;
  onCommit: (next: string) => void;
  className?: string;
  inputClassName?: string;
  disabled?: boolean;
  title?: string;
  cancelTick?: number;
  onEditingChange?: (editing: boolean) => void;
}) {
  const { onEditingChange } = props;
  const [draft, setDraft] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const spanRef = useRef<HTMLSpanElement>(null);
  const initialRef = useRef("");
  const editingRef = useRef(false);
  const restoreFocusRef = useRef(false);
  const prevCancelTickRef = useRef(props.cancelTick);
  const ime = useCompositionGuard();
  const editing = draft !== null && !props.disabled;

  useEffect(() => {
    if (editing) {
      const el = inputRef.current;
      if (!el) return;
      el.focus({ preventScroll: true });
      el.select();
      return;
    }
    if (restoreFocusRef.current) {
      restoreFocusRef.current = false;
      spanRef.current?.focus({ preventScroll: true });
    }
  }, [editing]);

  useEffect(() => {
    onEditingChange?.(editing);
  }, [editing, onEditingChange]);

  useEffect(() => {
    if (props.disabled && (draft !== null || editingRef.current)) {
      editingRef.current = false;
      restoreFocusRef.current = false;
      ime.reset();
      setDraft(null);
    }
  }, [props.disabled, draft, ime]);

  useEffect(() => {
    if (props.cancelTick === undefined || props.cancelTick === prevCancelTickRef.current) return;
    prevCancelTickRef.current = props.cancelTick;
    if (editingRef.current || draft !== null) {
      editingRef.current = false;
      restoreFocusRef.current = false;
      ime.reset();
      setDraft(null);
    }
  }, [props.cancelTick, draft, ime]);

  const startEdit = () => {
    if (props.disabled) return;
    initialRef.current = props.value;
    editingRef.current = true;
    restoreFocusRef.current = false;
    ime.reset();
    setDraft(props.value);
  };

  const cancelEdit = (restoreFocus = false) => {
    editingRef.current = false;
    restoreFocusRef.current = restoreFocus;
    ime.reset();
    setDraft(null);
  };

  const commit = (restoreFocus = false) => {
    if (!editingRef.current) return;
    editingRef.current = false;
    restoreFocusRef.current = restoreFocus;
    ime.reset();
    const next = draft?.trim() ?? "";
    setDraft(null);
    if (next && next !== initialRef.current && next !== props.value && !props.disabled) {
      props.onCommit(next);
    }
  };

  if (editing) {
    return (
      <input
        ref={inputRef}
        className={props.inputClassName}
        value={draft}
        onFocus={(e) => e.target.select()}
        onChange={(e) => setDraft(e.target.value)}
        onCompositionStart={ime.onCompositionStart}
        onCompositionEnd={ime.onCompositionEnd}
        onBlur={() => commit(false)}
        onKeyDown={(e) => {
          if (ime.shouldIgnoreKeyDown(e)) {
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
            }
            return;
          }
          if (isPlainEnter(e)) {
            e.preventDefault();
            commit(true);
            return;
          }
          if (e.key === "Escape" && !isComposing(e)) {
            e.preventDefault();
            e.stopPropagation();
            cancelEdit(true);
          }
        }}
      />
    );
  }
  return (
    <span
      ref={spanRef}
      role={props.disabled ? undefined : "button"}
      tabIndex={props.disabled ? undefined : 0}
      className={props.className}
      title={props.title}
      onClick={props.disabled ? undefined : startEdit}
      onKeyDown={
        props.disabled
          ? undefined
          : (e) => {
              if (e.key === "Enter" || e.key === " ") {
                e.preventDefault();
                startEdit();
              }
            }
      }
    >
      {props.displayValue ?? props.value}
    </span>
  );
}
