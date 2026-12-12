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
  disabled?: boolean;
}) {
  const sendKey = (key: string) => {
    const id = props.attachedTabRef.current;
    if (props.disabled || !id) return;
    void sendCdpInput(id, { kind: "key", key }).catch((err) => {
      if (props.attachedTabRef.current === id) reportError(err);
    });
  };
  const submit = async (enter: boolean) => {
    const id = props.attachedTabRef.current;
    if (props.disabled || !id) return;
    try {
      if (props.value) {
        await sendCdpInput(id, { kind: "text", text: props.value });
        if (props.attachedTabRef.current !== id) return;
        props.onChange("");
      }
      if (enter && props.attachedTabRef.current === id) {
        await sendCdpInput(id, { kind: "key", key: "Enter" });
      }
    } catch (err) {
      if (props.attachedTabRef.current === id) reportError(err);
    }
  };
  return (
    <div className={styles.inputBar}>
      <input
        className={styles.textInput}
        value={props.value}
        disabled={props.disabled}
        placeholder="输入文字到页面焦点…"
        onChange={(e) => props.onChange(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !isComposing(e)) void submit(true);
        }}
      />
      <Button size="xs" disabled={props.disabled} onClick={() => void submit(false)}>
        输入
      </Button>
      <button
        type="button"
        className={styles.keyPill}
        disabled={props.disabled}
        onClick={() => sendKey("Enter")}
      >
        ↵
      </button>
      <button
        type="button"
        className={styles.keyPill}
        disabled={props.disabled}
        onClick={() => sendKey("Backspace")}
      >
        ⌫
      </button>
      <button
        type="button"
        className={styles.keyPill}
        disabled={props.disabled}
        onClick={() => sendKey("Tab")}
      >
        Tab
      </button>
    </div>
  );
}
