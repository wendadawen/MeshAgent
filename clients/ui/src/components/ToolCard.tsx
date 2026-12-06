// 工具调用卡：折叠时一行（状态、类别、命令、耗时），展开为终端风格的命令与输出。

import { useState, type ReactNode } from "react";
import { Icon } from "./Icon";
import styles from "./ToolCard.module.css";

const PREVIEW_CHARS = 2000;

/** 各家驱动的工具名归一为五类展示。 */
const KINDS: { match: RegExp; label: string; prompt: string }[] = [
  { match: /^(shell|execute|bash|terminal|command)$/i, label: "终端", prompt: "$" },
  { match: /^(read|view|cat|ls)$/i, label: "读取", prompt: "›" },
  { match: /^(edit|write|multiedit|notebookedit|delete|move|patch)$/i, label: "编辑", prompt: "±" },
  { match: /^(search|grep|glob|websearch|find)$/i, label: "搜索", prompt: "⌕" },
  { match: /(fetch|browser|playwright|navigate)/i, label: "浏览器", prompt: "◎" },
];

function kindOf(name: string) {
  return KINDS.find((k) => k.match.test(name)) ?? { label: name, prompt: "›" };
}

/** 去掉各家标题里与类别重复的英文动词、反引号与 `zsh -lc '…'` 外壳，只留命令本身。 */
function commandOf(input: string): string {
  const unwrapped = input
    .trim()
    .replace(/^`([^`]*)`$/s, "$1")
    .replace(/^\/bin\/(?:zsh|bash|sh) -l?c (.+)$/s, "$1")
    .replace(/^'([^']*)'$/s, "$1");
  const rest = unwrapped.replace(/^(?:Read|Edit|Write|Delete|Move|Find|Grep|Search|Fetch)\s+/, "");
  return rest || unwrapped;
}

export function ToolCard(props: {
  name: string;
  input: string;
  output: string | null;
  ok: boolean | null;
  duration: string | null;
}) {
  const [open, setOpen] = useState(false);
  const [full, setFull] = useState(false);
  const kind = kindOf(props.name);
  const command = commandOf(props.input);
  const output = props.output ?? "";
  const long = output.length > PREVIEW_CHARS;
  const shown = long && !full ? `${output.slice(0, PREVIEW_CHARS)}…` : output;
  const status =
    props.ok === null ? (
      <Icon name="spin" size={14} spin className={styles.run} />
    ) : props.ok ? (
      <Icon name="check" size={14} className={styles.ok} />
    ) : (
      <Icon name="x" size={14} className={styles.err} />
    );

  return (
    <div className={open ? `${styles.tool} ${styles.open}` : styles.tool}>
      <button type="button" className={styles.head} onClick={() => setOpen((v) => !v)}>
        {status}
        <span className={styles.kind}>{kind.label}</span>
        <span className={styles.cmd}>{command.split("\n")[0]}</span>
        {props.duration ? <span className={styles.dur}>{props.duration}</span> : null}
        <Icon name="chevR" size={13} className={styles.chev} />
      </button>
      {open ? (
        <div className={styles.term}>
          <div className={styles.line}>
            <span className={styles.prompt}>{kind.prompt}</span>
            {command}
          </div>
          <pre className={styles.out}>
            {props.ok === null ? "执行中…" : colorize(shown || "(无输出)")}
          </pre>
          {long ? (
            <button type="button" className={styles.more} onClick={() => setFull((v) => !v)}>
              {full ? "收起" : `展开全部（共 ${output.length} 字）`}
            </button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/** diff 增删行与 ok / passed / FAILED / error 关键词着色。 */
function colorize(text: string): ReactNode[] {
  return text.split("\n").flatMap((line, i) => {
    const br = i === 0 ? [] : ["\n"];
    if (/^\+(?!\+)/.test(line))
      return [
        ...br,
        <span key={i} className={styles.add}>
          {line}
        </span>,
      ];
    if (/^-(?!-)/.test(line))
      return [
        ...br,
        <span key={i} className={styles.del}>
          {line}
        </span>,
      ];
    const parts = line.split(/\b(FAILED|error|ok|passed|Finished)\b/);
    return [
      ...br,
      ...parts.map((part, j) =>
        j % 2 === 1 ? (
          <span
            key={`${i}.${j}`}
            className={part === "FAILED" || part === "error" ? styles.del : styles.add}
          >
            {part}
          </span>
        ) : (
          part
        ),
      ),
    ];
  });
}
