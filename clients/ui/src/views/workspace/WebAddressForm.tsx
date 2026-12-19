// 网页顶栏导航控件与地址输入（含输入法组词防护）：动作回调统一由 WebTab 驱动。
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import type { WebControlHolder } from "../../protocol/generated/WebControlHolder";
import type { WebCdpNavAction } from "../../state/types";
import styles from "./WebTab.module.css";

export function WebAddressForm(props: {
  value: string;
  disabled?: boolean;
  onChange: (value: string) => void;
  onEditing: (editing: boolean) => void;
  onSubmit: () => void;
}) {
  const ime = useCompositionGuard();
  return (
    <form
      noValidate
      className={styles.urlForm}
      onSubmit={(event) => {
        event.preventDefault();
        if (props.disabled) return;
        props.onEditing(false);
        props.onSubmit();
      }}
    >
      <input
        type="url"
        inputMode="url"
        enterKeyHint="go"
        aria-label="网址"
        className={styles.urlInput}
        value={props.value}
        disabled={props.disabled}
        placeholder="输入网址后按回车…"
        onFocus={(event) => {
          props.onEditing(true);
          event.currentTarget.select();
        }}
        onBlur={() => props.onEditing(false)}
        onChange={(event) => props.onChange(event.target.value)}
        onCompositionStart={ime.onCompositionStart}
        onCompositionEnd={ime.onCompositionEnd}
        onKeyDown={(event) => {
          if (ime.shouldIgnoreKeyDown(event)) return;
          if (event.key === "Enter") {
            event.preventDefault();
            if (props.disabled) return;
            props.onEditing(false);
            event.currentTarget.blur();
            props.onSubmit();
          }
        }}
      />
    </form>
  );
}

export function WebNavBar(props: {
  connected: boolean;
  hasTarget: boolean;
  urlInput: string;
  canUseNativeWindow: boolean;
  embedPreview: boolean;
  controlHolder: WebControlHolder;
  hasHardwareKeyboard: boolean;
  showKeyboard: boolean;
  onUrlChange: (value: string) => void;
  onUrlEditing: (editing: boolean) => void;
  onSubmitUrl: () => void;
  onNavAction: (action: Extract<WebCdpNavAction, { kind: "back" | "forward" | "reload" }>) => void;
  onOpenNativeMode: () => void;
  onToggleControl: () => void;
  onToggleKeyboard: () => void;
}) {
  const navDisabled = !props.connected || !props.hasTarget;
  return (
    <div className={styles.navBar}>
      <IconButton
        title="后退"
        disabled={navDisabled}
        onClick={() => props.onNavAction({ kind: "back" })}
      >
        <Icon name="back" size={14} />
      </IconButton>
      <IconButton
        title="前进"
        disabled={navDisabled}
        onClick={() => props.onNavAction({ kind: "forward" })}
      >
        <Icon name="forward" size={14} />
      </IconButton>
      <WebAddressForm
        value={props.urlInput}
        disabled={!props.connected}
        onChange={props.onUrlChange}
        onEditing={props.onUrlEditing}
        onSubmit={props.onSubmitUrl}
      />
      <IconButton
        title="刷新"
        disabled={navDisabled}
        onClick={() => props.onNavAction({ kind: "reload" })}
      >
        <Icon name="refresh" size={14} />
      </IconButton>
      {props.canUseNativeWindow && props.embedPreview ? (
        <IconButton
          title="切到 Chrome 窗口"
          disabled={navDisabled}
          onClick={props.onOpenNativeMode}
        >
          <Icon name="external" size={14} />
        </IconButton>
      ) : null}
      <Button
        size="sm"
        variant={props.controlHolder === "human" ? "primary" : "ghost"}
        disabled={navDisabled}
        onClick={props.onToggleControl}
      >
        {props.controlHolder === "human" ? "交还 AI" : "我来接管"}
      </Button>
      {props.hasHardwareKeyboard ? null : (
        <IconButton
          title="输入键盘"
          disabled={navDisabled}
          active={props.showKeyboard}
          onClick={props.onToggleKeyboard}
        >
          <Icon name="keyboard" size={14} />
        </IconButton>
      )}
    </div>
  );
}
