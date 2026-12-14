// 移动端页面键盘输入栏。
import { type RefObject, useEffect, useRef, useState } from "react";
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
  const [sending, setSending] = useState(false);
  const sendingRef = useRef(false);
  const mountedRef = useRef(true);
  const latestValueRef = useRef(props.value);
  latestValueRef.current = props.value;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const sendKey = (key: string) => {
    const id = props.attachedTabRef.current;
    if (props.disabled || !id) return;
    void sendCdpInput(id, { kind: "key", key }).catch((err) => {
      if (props.attachedTabRef.current === id) reportError(err);
    });
  };

  const submit = async (enter: boolean) => {
    const id = props.attachedTabRef.current;
    if (props.disabled || !id || sendingRef.current) return;
    const snapshot = latestValueRef.current;
    sendingRef.current = true;
    setSending(true);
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
    } finally {
      sendingRef.current = false;
      if (mountedRef.current) setSending(false);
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
          if (e.key === "Enter" && !isComposing(e)) {
            e.preventDefault();
            void submit(true);
          }
        }}
      />
      <Button size="xs" disabled={props.disabled || sending} onClick={() => void submit(false)}>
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
