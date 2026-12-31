// GitHub 风格 Callout 提示框渲染（> [!NOTE|TIP|IMPORTANT|WARNING|CAUTION]），非 Callout 保持普通引用块。

import { Children, cloneElement, isValidElement, type ReactElement, type ReactNode } from "react";
import { Icon, type IconName } from "./Icon";
import styles from "./Markdown.module.css";

type CalloutKind = "note" | "tip" | "important" | "warning" | "caution";

const CALLOUT_RE = /^\s*\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\](?:[ \t]*\n)?([\s\S]*)$/i;

const CALLOUT_META: Record<CalloutKind, { label: string; icon: IconName; cls: string }> = {
  note: { label: "说明", icon: "info", cls: styles.calloutNote ?? "" },
  tip: { label: "提示", icon: "spark", cls: styles.calloutTip ?? "" },
  important: { label: "重要", icon: "alert", cls: styles.calloutImportant ?? "" },
  warning: { label: "注意", icon: "alert", cls: styles.calloutWarning ?? "" },
  caution: { label: "警告", icon: "alert", cls: styles.calloutCaution ?? "" },
};

interface ElementWithChildren extends ReactElement<{ children?: ReactNode }> {}

function stripMarkerFromFirstParagraph(
  paragraph: ElementWithChildren,
): { kind: CalloutKind; restParagraph: ReactNode } | null {
  const inlineKids = Children.toArray(paragraph.props.children);
  if (inlineKids.length === 0) return null;
  const first = inlineKids[0];
  if (typeof first !== "string") return null;
  const match = CALLOUT_RE.exec(first);
  if (!match?.[1]) return null;

  const kind = match[1].toLowerCase() as CalloutKind;
  const tail = match[2] ?? "";
  const remaining = inlineKids.slice(1);
  // 去掉标记紧随的硬换行 `<br>`，避免正文首行空一行。
  const cleanedRemaining =
    !tail && remaining.length > 0 && isValidElement(remaining[0]) && remaining[0].type === "br"
      ? remaining.slice(1)
      : remaining;

  const nextKids = tail ? [tail, ...cleanedRemaining] : cleanedRemaining;
  const restParagraph =
    nextKids.length > 0 ? cloneElement(paragraph, undefined, ...nextKids) : null;
  return { kind, restParagraph };
}

export function MarkdownBlockquote(props: { children?: ReactNode }) {
  const list = Children.toArray(props.children);
  const firstElIdx = list.findIndex((child) => isValidElement(child) && child.type === "p");
  if (firstElIdx < 0) return <blockquote>{props.children}</blockquote>;

  const firstEl = list[firstElIdx] as ElementWithChildren;
  const parsed = stripMarkerFromFirstParagraph(firstEl);
  if (!parsed) return <blockquote>{props.children}</blockquote>;

  const meta = CALLOUT_META[parsed.kind];
  const body = [
    ...list.slice(0, firstElIdx),
    ...(parsed.restParagraph ? [parsed.restParagraph] : []),
    ...list.slice(firstElIdx + 1),
  ];

  return (
    <aside className={`${styles.callout} ${meta.cls}`} data-callout={parsed.kind}>
      <div className={styles.calloutTitle}>
        <Icon name={meta.icon} size={14} />
        <span>{meta.label}</span>
      </div>
      {body.length > 0 ? <div className={styles.calloutBody}>{body}</div> : null}
    </aside>
  );
}
