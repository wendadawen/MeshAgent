// 网页实况人机控制权锁与无头 Chrome 弹窗/<select>/文件选择代理状态钩子。

import { type RefObject, useCallback, useEffect, useState } from "react";
import type { EventEnvelope } from "../../protocol";
import type { WebControlHolder } from "../../protocol/generated/WebControlHolder";
import { reportError } from "../../state/errors";
import {
  getWebControl,
  handleCdpDialog,
  onWorkspaceEvent,
  selectCdpOption,
  setCdpFileInput,
  setWebControl,
} from "../../state/workspace";
import type { AiCursorPulse } from "./webFrameDecoder";
import type { ActiveWebDialog, ActiveWebFileChooser, ActiveWebSelect } from "./WebOverlayDialogs";

export function useWebOverlays(opts: {
  sessionId: string;
  rootOwnerId: string;
  connected: boolean;
  hubId: string | null;
  attachedTabRef: RefObject<string | null>;
  targetId: string | null;
  agentPointerSinkRef: RefObject<((pulse: AiCursorPulse) => void) | null>;
}) {
  const {
    sessionId,
    rootOwnerId,
    connected,
    hubId,
    attachedTabRef,
    targetId,
    agentPointerSinkRef,
  } = opts;
  const [controlHolder, setControlHolder] = useState<WebControlHolder>("ai");
  const [dialog, setDialog] = useState<ActiveWebDialog | null>(null);
  const [selectMenu, setSelectMenu] = useState<ActiveWebSelect | null>(null);
  const [fileChooser, setFileChooser] = useState<ActiveWebFileChooser | null>(null);

  const resetOverlays = useCallback(() => {
    setDialog(null);
    setSelectMenu(null);
    setFileChooser(null);
  }, []);

  useEffect(() => {
    if (!hubId || !connected) {
      setControlHolder("ai");
      resetOverlays();
      return;
    }
    let alive = true;
    void getWebControl(rootOwnerId)
      .then((state) => {
        if (alive) setControlHolder(state.holder);
      })
      .catch(() => undefined);
    return () => {
      alive = false;
    };
  }, [hubId, connected, rootOwnerId, resetOverlays]);

  // 独立订阅控制权变更事件（与 nativeMode 解耦），保证切到真实 Chrome 窗口模式后状态仍实时同步。
  useEffect(() => {
    if (!hubId || !connected) return;
    return onWorkspaceEvent((env) => {
      const ev = env.event;
      if (
        ev.type === "web_control_changed" &&
        (ev.state.session_id === rootOwnerId || ev.state.session_id === sessionId)
      ) {
        setControlHolder(ev.state.holder);
      }
    });
  }, [hubId, connected, rootOwnerId, sessionId]);

  const toggleControl = useCallback(async () => {
    if (!hubId || !connected) return;
    const next: WebControlHolder = controlHolder === "human" ? "ai" : "human";
    try {
      const state = await setWebControl(rootOwnerId, next);
      setControlHolder(state.holder);
    } catch (err) {
      reportError(err);
    }
  }, [hubId, connected, controlHolder, rootOwnerId]);

  const handleOverlayEvent = useCallback(
    (env: EventEnvelope): boolean => {
      const ev = env.event;
      if (ev.type === "web_control_changed") {
        return true;
      }
      if (ev.type === "web_agent_pointer") {
        const sameSession =
          !env.session_id || env.session_id === rootOwnerId || env.session_id === sessionId;
        const sameTarget = !ev.target_id || ev.target_id === targetId;
        if (sameSession && sameTarget) {
          agentPointerSinkRef.current?.({
            x: ev.x,
            y: ev.y,
            action: ev.action,
            startedAt: performance.now(),
          });
        }
        return true;
      }
      const curTab = attachedTabRef.current;
      if (ev.type === "web_dialog_opening") {
        if (curTab && ev.tab_id === curTab) {
          setDialog({
            tabId: ev.tab_id,
            dialogType: ev.dialog_type,
            message: ev.message,
            defaultPrompt: ev.default_prompt ?? "",
            url: ev.url,
          });
        }
        return true;
      }
      if (ev.type === "web_select_menu") {
        if (curTab && ev.tab_id === curTab) {
          setSelectMenu({
            tabId: ev.tab_id,
            selectorId: ev.selector_id,
            multiple: ev.multiple,
            options: ev.options,
          });
        }
        return true;
      }
      if (ev.type === "web_file_chooser") {
        if (curTab && ev.tab_id === curTab) {
          setFileChooser({
            tabId: ev.tab_id,
            backendNodeId: ev.backend_node_id,
            mode: ev.mode,
            accept: ev.accept,
          });
        }
        return true;
      }
      return false;
    },
    [rootOwnerId, sessionId, targetId, attachedTabRef, agentPointerSinkRef],
  );

  const respondDialog = useCallback(
    (accept: boolean, promptText?: string) => {
      if (!dialog) return;
      const cur = dialog;
      setDialog(null);
      void handleCdpDialog(cur.tabId, accept, promptText).catch(reportError);
    },
    [dialog],
  );

  const submitSelect = useCallback(
    (indices: number[]) => {
      if (!selectMenu) return;
      const cur = selectMenu;
      setSelectMenu(null);
      void selectCdpOption(cur.tabId, cur.selectorId, indices).catch(reportError);
    },
    [selectMenu],
  );

  const submitFiles = useCallback(
    (paths: string[]) => {
      if (!fileChooser) return;
      const cur = fileChooser;
      setFileChooser(null);
      void setCdpFileInput(cur.tabId, sessionId, cur.backendNodeId, paths).catch(reportError);
    },
    [fileChooser, sessionId],
  );

  return {
    controlHolder,
    dialog,
    selectMenu,
    fileChooser,
    resetOverlays,
    toggleControl,
    handleOverlayEvent,
    respondDialog,
    submitSelect,
    closeSelect: () => setSelectMenu(null),
    submitFiles,
    cancelFiles: () => setFileChooser(null),
  };
}
