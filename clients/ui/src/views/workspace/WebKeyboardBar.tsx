// 移动端页面键盘输入栏。
import { type RefObject, useRef } from "react";
import { useSubmitLock } from "../../components/asyncHooks";
import { Button } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { reportError } from "../../state/errors";
import { sendCdpInput } from "../../state/workspace";
import styles from "./WebTab.module.css";

export function WebKeyboardBar(props: {
  value: string;
  onChange: (value: string) => void;
  attachedTabRef: RefObject<string | null>;
  disabled?: boolean;
}) {
  const sendLock = useSubmitLock();
  const ime = useCompositionGuard();
  const latestValueRef = useRef(props.value);
  latestValueRef.current = props.value;

  const sendKey = (key: string) => {
    const id = props.attachedTabRef.current;
    if (props.disabled || !id) return;
    void sendCdpInput(id, { kind: "key", key }).catch((err) => {
      if (props.attachedTabRef.current === id) reportError(err);
    });
  };

  const submit = (enter: boolean) => {
    const id = props.attachedTabRef.current;
    if (props.disabled || !id) return;
    const snapshot = latestValueRef.current;
    sendLock.run(async () => {
      try {
        if (snapshot) {
          await sendCdpInput(id, { kind: "text", text: snapshot });
          if (props.attachedTabRef.current !== id) return;
          const current = latestValueRef.current;
          if (current === snapshot) {
            props.onChange("");
          } else if (current.startsWith(snapshot)) {
            props.onChange(current.slice(snapshot.length));
          }
        }
        if (enter && props.attachedTabRef.current === id) {
          await sendCdpInput(id, { kind: "key", key: "Enter" });
        }
      } catch (err) {
        if (props.attachedTabRef.current === id) reportError(err);
      }
    });
  };

  return (
    <div className={styles.inputBar}>
      <input
        className={styles.textInput}
        value={props.value}
        disabled={props.disabled}
        placeholder="输入文字到页面焦点…"
        onChange={(e) => props.onChange(e.target.value)}
        onCompositionStart={ime.onCompositionStart}
        onCompositionEnd={ime.onCompositionEnd}
        onKeyDown={(e) => {
          if (ime.shouldIgnoreKeyDown(e)) return;
          if (e.key === "Enter") {
            e.preventDefault();
            submit(true);
          }
        }}
      />
      <Button size="xs" disabled={props.disabled || sendLock.busy} onClick={() => submit(false)}>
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
