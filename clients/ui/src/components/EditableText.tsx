// 点击即改的单行文字：回车或失焦提交，Esc 取消；外观由调用方的样式类决定。

import { useEffect, useRef, useState } from "react";
import { isComposing, isPlainEnter } from "./keys";

export function EditableText(props: {
  value: string;
  onCommit: (next: string) => void;
  className?: string;
  inputClassName?: string;
  disabled?: boolean;
  title?: string;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const initialRef = useRef("");
  const editingRef = useRef(false);

  useEffect(() => {
    if (props.disabled && (draft !== null || editingRef.current)) {
      editingRef.current = false;
      setDraft(null);
    }
  }, [props.disabled, draft]);

  const startEdit = () => {
    if (props.disabled) return;
    initialRef.current = props.value;
    editingRef.current = true;
    setDraft(props.value);
  };

  const cancelEdit = () => {
    editingRef.current = false;
    setDraft(null);
  };

  const commit = () => {
    if (!editingRef.current) return;
    editingRef.current = false;
    const next = draft?.trim() ?? "";
    setDraft(null);
    if (next && next !== initialRef.current && next !== props.value && !props.disabled) {
      props.onCommit(next);
    }
  };

  if (draft !== null && !props.disabled) {
    return (
      <input
        className={props.inputClassName}
        value={draft}
        autoFocus
        onFocus={(e) => e.target.select()}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (isPlainEnter(e)) commit();
          if (e.key === "Escape" && !isComposing(e)) {
            e.preventDefault();
            e.stopPropagation();
            cancelEdit();
          }
        }}
      />
    );
  }
  return (
    <span
      className={props.className}
      title={props.title}
      onClick={props.disabled ? undefined : startEdit}
    >
      {props.value}
    </span>
  );
}
