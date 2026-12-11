// 网页地址输入与输入法确认：提交统一由 WebTab 处理。
import { isComposing } from "../../components/keys";
import styles from "./WebTab.module.css";

export function WebAddressForm(props: {
  value: string;
  onChange: (value: string) => void;
  onEditing: (editing: boolean) => void;
  onSubmit: () => void;
}) {
  return (
    <form
      noValidate
      className={styles.urlForm}
      onSubmit={(event) => {
        event.preventDefault();
        props.onEditing(false);
        props.onSubmit();
      }}
    >
      <input
        type="url"
        inputMode="url"
        enterKeyHint="go"
        className={styles.urlInput}
        value={props.value}
        placeholder="输入网址后按回车…"
        onFocus={() => props.onEditing(true)}
        onBlur={() => props.onEditing(false)}
        onChange={(event) => props.onChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter" && !isComposing(event)) {
            event.preventDefault();
            props.onEditing(false);
            event.currentTarget.blur();
            props.onSubmit();
          }
        }}
      />
    </form>
  );
}
