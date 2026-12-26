// 工作区「网页」视图：地址栏导航、实时交互画布与会话/Hub/断线严格隔离。

import { useCallback, useState } from "react";
import { Button } from "../../components/controls";
import { capabilities, currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import type { PanelTabItem, Session } from "../../state/types";
import { bumpWebSyncGen, syncWebTabs } from "../../state/ui";
import { closeWebBrowser } from "../../state/workspace";
import { useWebCdpSession } from "./useWebCdpSession";
import { WebNavBar } from "./WebAddressForm";
import { WebKeyboardBar } from "./WebKeyboardBar";
import { WebOverlayDialogs } from "./WebOverlayDialogs";
import { WebStage } from "./WebStage";
import styles from "./WebTab.module.css";
import chrome from "./workspaceChrome.module.css";

/** 统一关闭会话浏览器：先递增同步代际并立即清空顶栏网页标签，防止慢列表回包复活，切 Hub 后不泄露旧错误提示。 */
export async function closeSessionWebBrowser(sessionId: string): Promise<void> {
  const epoch = currentHubEpoch();
  bumpWebSyncGen(sessionId);
  syncWebTabs(sessionId, 0, []);
  try {
    await closeWebBrowser(sessionId);
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export function WebTab(props: { session: Session; tab: PanelTabItem; active?: boolean }) {
  const { session, tab, active = true } = props;
  const hasHardwareKeyboard = capabilities().hasHardwareKeyboard;
  const [showKeyboard, setShowKeyboard] = useState(false);
  const [textInput, setTextInput] = useState("");

  const resetLocalUi = useCallback(() => {
    setTextInput("");
    setShowKeyboard(false);
  }, []);

  const cdp = useWebCdpSession({
    session,
    tab,
    active,
    onResetLocalUi: resetLocalUi,
  });

  const emptyText = !cdp.connected
    ? "连接已断开，重连后恢复页面"
    : cdp.target
      ? "等待画面…"
      : "输入网址后按回车打开页面";
  const stageScopeKey = `${cdp.hubId ?? ""}:${session.id}:${cdp.target?.id ?? ""}:${cdp.connected ? "1" : "0"}`;
  const overlayOpen = Boolean(
    cdp.overlays.dialog || cdp.overlays.selectMenu || cdp.overlays.fileChooser,
  );

  return (
    <div className={chrome.root}>
      <WebNavBar
        connected={cdp.connected}
        hasTarget={Boolean(cdp.target)}
        urlInput={cdp.urlInput}
        hasHardwareKeyboard={hasHardwareKeyboard}
        showKeyboard={showKeyboard}
        onUrlChange={cdp.setUrlInput}
        onUrlEditing={(editing) => {
          cdp.urlEditingRef.current = editing;
        }}
        onSubmitUrl={() => void cdp.goToUrl()}
        onNavAction={(action) => void cdp.runNavAction(action)}
        onToggleKeyboard={() => setShowKeyboard((v) => !v)}
      />

      <div className={styles.stageShell}>
        <WebStage
          stageRef={cdp.stageRef}
          attachedTabRef={cdp.attachedTabRef}
          agentPointerSinkRef={cdp.agentPointerSinkRef}
          onFrameDecoded={cdp.markFrameReceived}
          frameSinkRef={cdp.frameSinkRef}
          scopeKey={stageScopeKey}
          overlayOpen={overlayOpen}
          emptyText={emptyText}
        />
        <WebOverlayDialogs
          active={active}
          busy={cdp.overlays.busy}
          dialog={cdp.overlays.dialog}
          selectMenu={cdp.overlays.selectMenu}
          fileChooser={cdp.overlays.fileChooser}
          onRespondDialog={cdp.overlays.respondDialog}
          onSubmitSelect={cdp.overlays.submitSelect}
          onCloseSelect={cdp.overlays.closeSelect}
          onSubmitFiles={cdp.overlays.submitFiles}
          onCancelFiles={cdp.overlays.cancelFiles}
        />
        {cdp.connected && cdp.error ? (
          <div className={`${styles.errorWrap} ${styles.stageError}`} role="alert">
            <div className={styles.errorText}>{cdp.error}</div>
            <Button
              size="sm"
              variant="primary"
              onClick={() => {
                if (cdp.target) void cdp.connectTarget(cdp.target);
              }}
            >
              重试连接
            </Button>
          </div>
        ) : null}
      </div>

      {!hasHardwareKeyboard && cdp.connected && showKeyboard ? (
        <WebKeyboardBar
          value={textInput}
          onChange={setTextInput}
          attachedTabRef={cdp.attachedTabRef}
          disabled={!cdp.connected || !cdp.target}
        />
      ) : null}
    </div>
  );
}
