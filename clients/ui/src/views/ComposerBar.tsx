// 底部输入：排队条、斜杠提示，以及发送 / 插话 / 打断。

import { useState, type KeyboardEvent } from "react";
import { Button } from "../components/Button";
import type { QueuedMessage, SlashCommand } from "../state/types";
import styles from "./ComposerBar.module.css";

export function ComposerBar(props: {
  queue: QueuedMessage[];
  slash: SlashCommand[];
  busy: boolean;
  onSend: (text: string, steer: boolean) => void;
  onCancel: (queueId: string) => void;
  onInterrupt: () => void;
}) {
  const [draft, setDraft] = useState("");
  const keyword = draft.startsWith("/") ? (draft.slice(1).split(/\s/)[0] ?? "") : null;
  const hints = keyword === null ? [] : props.slash.filter((item) => item.name.includes(keyword));

  const submit = (steer: boolean) => {
    const text = draft.trim();
    if (!text) return;
    setDraft("");
    props.onSend(text, steer);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      submit(false);
    }
  };

  return (
    <div className={styles.bar}>
      {props.queue.length > 0 ? (
        <div className={styles.queue}>
          {props.queue.map((item) => (
            <span key={item.id} className={styles.chip} title={item.text}>
              <span className={styles.chipText}>{item.text}</span>
              <button type="button" className={styles.cancel} onClick={() => props.onCancel(item.id)}>取消</button>
            </span>
          ))}
        </div>
      ) : null}
      {hints.length > 0 ? (
        <div className={styles.hints}>
          {hints.map((item) => {
            const label = item.name.startsWith("/") ? item.name : `/${item.name}`;
            return (
              <button key={item.name} type="button" className={styles.hint} onClick={() => setDraft(`${label} `)}>
                <span>{label}</span>
                <span className={styles.hintDesc}>{item.description}</span>
              </button>
            );
          })}
        </div>
      ) : null}
      <textarea
        className={styles.input}
        rows={3}
        value={draft}
        placeholder={props.busy ? "运行中，可排队或插话" : "输入消息，/ 查看命令"}
        onChange={(event) => setDraft(event.target.value)}
        onKeyDown={onKeyDown}
      />
      <div className={styles.actions}>
        {props.busy ? (
          <>
            <Button onClick={() => submit(false)}>排队</Button>
            <Button variant="primary" onClick={() => submit(true)}>插话</Button>
            <Button variant="danger" onClick={props.onInterrupt}>打断</Button>
          </>
        ) : (
          <Button variant="primary" onClick={() => submit(false)}>发送</Button>
        )}
      </div>
    </div>
  );
}
