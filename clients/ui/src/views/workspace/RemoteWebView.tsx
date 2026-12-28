// 移动端/远端只读网页实时画面视图：自适应串行轮询、多标签轻切换、防闪烁换帧与克制空态。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import type { RemoteBrowserSnapshot } from "../../protocol";
import { errorLine } from "../../state/errors";
import { fetchRemoteBrowserSnapshot } from "../../state/remoteWeb";
import { useMesh } from "../../state/store";
import { isStatusBusy } from "../../state/types";
import { useHubSlotGuard } from "../hooks";
import styles from "./RemoteWebView.module.css";
import chrome from "./workspaceChrome.module.css";

const BUSY_POLL_MS = 1200;
const IDLE_POLL_MS = 4000;
const ALLOWED_IMAGE_MIMES = new Set(["image/jpeg", "image/png", "image/webp"]);

interface CachedFrame {
  src: string;
  width: number;
  height: number;
}

function formatTabLabel(title: string, url: string): string {
  const cleanTitle = title.trim();
  if (cleanTitle && cleanTitle !== "about:blank") return cleanTitle;
  const cleanUrl = url.trim();
  if (cleanUrl && cleanUrl !== "about:blank") {
    try {
      return new URL(cleanUrl).host || cleanUrl;
    } catch {
      return cleanUrl;
    }
  }
  return "新标签页";
}

function PausePlayGlyph(props: { paused: boolean }) {
  return (
    <svg className={styles.glyph} viewBox="0 0 24 24" width={13} height={13} aria-hidden="true">
      {props.paused ? <path d="M8 5.5l10 6.5-10 6.5z" /> : <path d="M8.5 5.5v13M15.5 5.5v13" />}
    </svg>
  );
}

export function RemoteWebView(props: { sessionId: string; active: boolean }) {
  const { sessionId, active } = props;
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const sessionStatus = useMesh(
    (s) => s.sessions.find((item) => item.id === sessionId)?.status ?? "idle",
  );
  const sessionArchived = useMesh((s) =>
    Boolean(s.sessions.find((item) => item.id === sessionId)?.archived),
  );
  const busy = isStatusBusy(sessionStatus);
  const pollMs = busy ? BUSY_POLL_MS : IDLE_POLL_MS;

  const [snapshot, setSnapshot] = useState<RemoteBrowserSnapshot | null>(null);
  const [lastFrame, setLastFrame] = useState<CachedFrame | null>(null);
  const [selectedTabId, setSelectedTabId] = useState<string | null>(null);
  const [paused, setPaused] = useState(false);
  const [loading, setLoading] = useState(false);
  const [fetchError, setFetchError] = useState<string | null>(null);
  const [docHidden, setDocHidden] = useState(
    () => typeof document !== "undefined" && document.hidden,
  );

  const guard = useHubSlotGuard<"snapshot">(hubId);
  const timerRef = useRef<number | null>(null);
  const inFlightRef = useRef(false);
  const pollMsRef = useRef(pollMs);
  pollMsRef.current = pollMs;
  const selectedTabIdRef = useRef<string | null>(selectedTabId);
  selectedTabIdRef.current = selectedTabId;

  const shouldAutoPoll = active && connected && !sessionArchived && !paused && !docHidden;
  const shouldAutoPollRef = useRef(shouldAutoPoll);
  shouldAutoPollRef.current = shouldAutoPoll;

  const clearTimer = useCallback(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  useEffect(() => {
    if (typeof document === "undefined") return;
    const onVis = () => {
      if (document.hidden) clearTimer();
      setDocHidden(document.hidden);
    };
    document.addEventListener("visibilitychange", onVis);
    return () => document.removeEventListener("visibilitychange", onVis);
  }, [clearTimer]);

  // 切换会话或 Hub 时清空旧画面并作废在途抓帧，严禁跨会话串帧。
  useEffect(() => {
    clearTimer();
    guard.invalidateAll();
    inFlightRef.current = false;
    selectedTabIdRef.current = null;
    setSnapshot(null);
    setLastFrame(null);
    setSelectedTabId(null);
    setFetchError(null);
    setLoading(false);
  }, [hubId, sessionId, clearTimer, guard]);

  const fetchOnce = useCallback(
    async (explicitTabId?: string | null) => {
      if (!connected || sessionArchived) return;
      clearTimer();
      const alive = guard.begin("snapshot");
      inFlightRef.current = true;
      setLoading(true);
      try {
        const targetTabId = explicitTabId !== undefined ? explicitTabId : selectedTabIdRef.current;
        const res = await fetchRemoteBrowserSnapshot(sessionId, {
          ...(targetTabId ? { tabId: targetTabId } : {}),
        });
        if (!alive()) return;
        setSnapshot(res);
        setFetchError(null);

        if (!res.available || res.tabs.length === 0) {
          setLastFrame(null);
          if (selectedTabIdRef.current !== null) {
            selectedTabIdRef.current = null;
            setSelectedTabId(null);
          }
        } else {
          if (
            selectedTabIdRef.current !== null &&
            !res.tabs.some((t) => t.id === selectedTabIdRef.current)
          ) {
            selectedTabIdRef.current = null;
            setSelectedTabId(null);
          }
          if (res.image_base64 && ALLOWED_IMAGE_MIMES.has(res.mime_type)) {
            setLastFrame({
              src: `data:${res.mime_type};base64,${res.image_base64}`,
              width: res.width,
              height: res.height,
            });
          }
        }
      } catch (err) {
        if (!alive()) return;
        setFetchError(errorLine(err));
      } finally {
        if (alive()) {
          inFlightRef.current = false;
          setLoading(false);
          if (shouldAutoPollRef.current) {
            clearTimer();
            timerRef.current = window.setTimeout(() => {
              timerRef.current = null;
              void fetchOnce();
            }, pollMsRef.current);
          }
        }
      }
    },
    [connected, sessionArchived, sessionId, clearTimer, guard],
  );

  // 自动轮询启停：仅在标签可见、已连接、未暂停且页面在前台时拉取；切走或退后台立即停止。
  useEffect(() => {
    if (!shouldAutoPoll) {
      clearTimer();
      if (!active || !connected || sessionArchived) {
        guard.invalidate("snapshot");
        inFlightRef.current = false;
        setLoading(false);
      }
      return;
    }
    void fetchOnce();
    return () => {
      clearTimer();
    };
  }, [hubId, shouldAutoPoll, active, connected, sessionArchived, fetchOnce, clearTimer, guard]);

  // 会话由空闲转为运行中时，若当前正在等待下一次长轮询，立即收紧到忙碌间隔。
  useEffect(() => {
    if (!shouldAutoPoll || inFlightRef.current || timerRef.current === null) return;
    clearTimer();
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      void fetchOnce();
    }, pollMs);
  }, [pollMs, shouldAutoPoll, clearTimer, fetchOnce]);

  // 卸载兜底清理定时器和在途槽位。
  useEffect(
    () => () => {
      clearTimer();
      guard.invalidateAll();
    },
    [clearTimer, guard],
  );

  const tabs = snapshot?.available ? snapshot.tabs : [];
  const currentTabId = snapshot?.active_tab_id ?? selectedTabId ?? tabs[0]?.id ?? null;
  const activeTab = tabs.find((t) => t.id === currentTabId) ?? tabs[0] ?? null;

  const headerTitle = snapshot?.available
    ? activeTab
      ? formatTabLabel(snapshot.title || activeTab.title, snapshot.url || activeTab.url)
      : "网页"
    : snapshot && !snapshot.available
      ? "桌面端未连接"
      : "网页";
  const headerTooltip = (snapshot?.url || activeTab?.url || headerTitle).trim();
  const statusHint = paused ? "已暂停" : fetchError ? "同步受阻" : null;

  const handleSelectTab = (tabId: string) => {
    if (tabId === selectedTabId && tabId === snapshot?.active_tab_id) return;
    selectedTabIdRef.current = tabId;
    setSelectedTabId(tabId);
    void fetchOnce(tabId);
  };

  return (
    <div className={chrome.root}>
      <div className={styles.bar}>
        <div className={styles.meta}>
          <Icon name="globe" size={13} className={styles.metaIcon} />
          <span className={styles.title} title={headerTooltip}>
            {headerTitle}
          </span>
          {statusHint ? <span className={styles.statusTag}>{statusHint}</span> : null}
        </div>
        <div className={styles.actions}>
          <IconButton
            size="sm"
            title="刷新画面"
            aria-label="刷新画面"
            disabled={!connected || sessionArchived || loading}
            onClick={() => void fetchOnce(selectedTabIdRef.current)}
          >
            <Icon name="refresh" size={13} className={loading ? styles.spin : undefined} />
          </IconButton>
          <IconButton
            size="sm"
            title={paused ? "继续自动刷新" : "暂停自动刷新"}
            aria-label={paused ? "继续自动刷新" : "暂停自动刷新"}
            active={paused}
            aria-pressed={paused}
            disabled={!connected || sessionArchived}
            onClick={() => setPaused((v) => !v)}
          >
            <PausePlayGlyph paused={paused} />
          </IconButton>
        </div>
      </div>

      {tabs.length > 1 ? (
        <div className={styles.tabStrip} role="tablist" aria-label="远程网页标签">
          {tabs.map((t) => {
            const selected = t.id === currentTabId;
            const label = formatTabLabel(t.title, t.url);
            return (
              <button
                key={t.id}
                type="button"
                role="tab"
                aria-selected={selected}
                title={t.url || label}
                className={selected ? `${styles.tabItem} ${styles.tabItemOn}` : styles.tabItem}
                onClick={() => handleSelectTab(t.id)}
              >
                {label}
              </button>
            );
          })}
        </div>
      ) : null}

      <div className={styles.stage}>
        {!connected ? (
          <div className={styles.empty}>
            <Icon name="globe" size={26} className={styles.emptyIcon} />
            <div className={styles.emptyTitle}>尚未连接到 Hub</div>
            <div className={styles.emptyDesc}>连接恢复后将自动同步桌面端网页画面</div>
          </div>
        ) : sessionArchived ? (
          <div className={styles.empty}>
            <Icon name="globe" size={26} className={styles.emptyIcon} />
            <div className={styles.emptyTitle}>已归档会话</div>
            <div className={styles.emptyDesc}>已归档会话不支持实时查看网页画面</div>
          </div>
        ) : snapshot && !snapshot.available ? (
          <div className={styles.empty}>
            <Icon name="globe" size={26} className={styles.emptyIcon} />
            <div className={styles.emptyTitle}>桌面端未连接</div>
            <div className={styles.emptyDesc}>
              桌面端未连接，打开 Mac 端 MeshAgent 后即可同步查看网页画面
            </div>
          </div>
        ) : snapshot && snapshot.available && snapshot.tabs.length === 0 ? (
          <div className={styles.empty}>
            <Icon name="globe" size={26} className={styles.emptyIcon} />
            <div className={styles.emptyTitle}>当前会话暂无网页</div>
            <div className={styles.emptyDesc}>
              当前会话暂无网页，Agent 操控浏览器时将在此实时呈现
            </div>
          </div>
        ) : lastFrame ? (
          <img
            className={styles.frameImg}
            src={lastFrame.src}
            alt={headerTitle}
            width={lastFrame.width || undefined}
            height={lastFrame.height || undefined}
            draggable={false}
          />
        ) : fetchError ? (
          <div className={styles.empty}>
            <Icon name="globe" size={26} className={styles.emptyIcon} />
            <div className={styles.emptyTitle}>暂时无法获取网页画面</div>
            <div className={styles.emptyDesc}>{fetchError}</div>
          </div>
        ) : (
          <div className={styles.empty}>
            <Icon name="globe" size={26} className={styles.emptyIcon} />
            <div className={styles.emptyTitle}>正在加载网页画面…</div>
          </div>
        )}
      </div>
    </div>
  );
}
