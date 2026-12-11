// 移动端页面键盘输入栏。
import type { RefObject } from "react";
import { Button } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { reportError } from "../../state/errors";
import { sendCdpInput } from "../../state/workspace";
import styles from "./WebTab.module.css";

export function WebKeyboardBar(props: {
  value: string;
  onChange: (value: string) => void;
  attachedTabRef: RefObject<string | null>;
}) {
  const sendKey = (key: string) => {
    const id = props.attachedTabRef.current;
    if (id) void sendCdpInput(id, { kind: "key", key }).catch(reportError);
  };
  const submit = async (enter: boolean) => {
    const id = props.attachedTabRef.current;
    if (!id) return;
    try {
      if (props.value) {
        await sendCdpInput(id, { kind: "text", text: props.value });
        if (props.attachedTabRef.current === id) props.onChange("");
      }
      if (enter) await sendCdpInput(id, { kind: "key", key: "Enter" });
    } catch (err) {
      reportError(err);
    }
  };
  return (
    <div className={styles.inputBar}>
      <input
        className={styles.textInput}
        value={props.value}
        placeholder="输入文字到页面焦点…"
        onChange={(e) => props.onChange(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !isComposing(e)) void submit(true);
        }}
      />
      <Button size="xs" onClick={() => void submit(false)}>
        输入
      </Button>
      <button type="button" className={styles.keyPill} onClick={() => sendKey("Enter")}>
        ↵
      </button>
      <button type="button" className={styles.keyPill} onClick={() => sendKey("Backspace")}>
        ⌫
      </button>
      <button type="button" className={styles.keyPill} onClick={() => sendKey("Tab")}>
        Tab
      </button>
    </div>
  );
}
