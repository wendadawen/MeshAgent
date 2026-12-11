// 点击即改的单行文字：回车或失焦提交，Esc 取消；外观由调用方的样式类决定。

import { useState } from "react";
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

  const commit = () => {
    const next = draft?.trim() ?? "";
    setDraft(null);
    if (next && next !== props.value) props.onCommit(next);
  };

  if (draft !== null) {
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
            setDraft(null);
          }
        }}
      />
    );
  }
  return (
    <span
      className={props.className}
      title={props.title}
      onClick={props.disabled ? undefined : () => setDraft(props.value)}
    >
      {props.value}
    </span>
  );
}
