// 工作区「网页」标签页：宿主机真实 Chrome 浏览器实况（自动拉起/发现、任意网址、持久登录态、多标签、手机触控+输入、一键挂载给 Agent 共控）。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { loadExternalMcps, saveExternalMcp } from "../../state/hubActions";
import { toast, useMesh } from "../../state/store";
import type { CdpTargetInfo, Session, WebBrowserInfo } from "../../state/types";
import {
  attachCdp,
  closeCdpTab,
  createCdpTab,
  detachCdp,
  ensureWebBrowser,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  sendCdpInput,
} from "../../state/workspace";
import styles from "./WebTab.module.css";

const BROWSER_MCP_NAME = "browser";

export function WebTab(props: { session: Session }) {
  const { session } = props;
  const externalMcps = useMesh((s) => s.externalMcps);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const [browser, setBrowser] = useState<WebBrowserInfo | null>(null);
  const [targets, setTargets] = useState<CdpTargetInfo[]>([]);
  const [activeTargetId, setActiveTargetId] = useState<string | null>(null);
  const [booting, setBooting] = useState(false);
  const [bootError, setBootError] = useState<string | null>(null);
  const [mountingMcp, setMountingMcp] = useState(false);
  const [frameSrc, setFrameSrc] = useState<string | null>(null);
  const [frameSize, setFrameSize] = useState({ width: 1280, height: 800 });
  const [urlInput, setUrlInput] = useState("");
  const [textInput, setTextInput] = useState("");

  const attachedTabRef = useRef<string | null>(null);
  const attachSeqRef = useRef(0);
  const mountedRef = useRef(true);
  const touchStartRef = useRef<{ x: number; y: number; moved: boolean } | null>(null);

  const detachCurrent = useCallback(async () => {
    attachSeqRef.current += 1;
    const id = attachedTabRef.current;
    attachedTabRef.current = null;
    if (mountedRef.current) setFrameSrc(null);
    if (id) await detachCdp(id).catch(() => undefined);
  }, []);

  const connectTarget = useCallback(
    async (target: CdpTargetInfo) => {
      await detachCurrent();
      const seq = (attachSeqRef.current += 1);
      const tabId = `cdp-${session.id}-${Date.now().toString(36)}-${seq}`;
      attachedTabRef.current = tabId;
      try {
        await attachCdp(session.id, tabId, target.ws_url, 1280, 800);
        if (!mountedRef.current || attachSeqRef.current !== seq) {
          void detachCdp(tabId).catch(() => undefined);
          return;
        }
        setActiveTargetId(target.id);
        setUrlInput(target.url === "about:blank" ? "" : target.url);
      } catch (err) {
        if (attachedTabRef.current === tabId) attachedTabRef.current = null;
        if (mountedRef.current && attachSeqRef.current === seq) reportError(err);
      }
    },
    [detachCurrent, session.id],
  );

  const bootBrowser = useCallback(async () => {
    setBooting(true);
    setBootError(null);
    try {
      const info = await ensureWebBrowser();
      if (!mountedRef.current) return;
      setBrowser(info);
      setTargets(info.targets);
      if (info.targets[0]) {
        void connectTarget(info.targets[0]);
      }
      if (isAdmin) void loadExternalMcps();
    } catch (err) {
      if (mountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setBootError(msg);
      }
    } finally {
      if (mountedRef.current) setBooting(false);
    }
  }, [connectTarget, isAdmin]);

  useEffect(() => {
    mountedRef.current = true;
    void bootBrowser();
    return () => {
      mountedRef.current = false;
      void detachCurrent();
    };
  }, [bootBrowser, detachCurrent]);

  useEffect(() => {
    return onWorkspaceEvent((env) => {
      if (
        env.event.type === "web_screencast_frame" &&
        env.event.tab_id === attachedTabRef.current
      ) {
        setFrameSrc(`data:image/jpeg;base64,${env.event.image_base64}`);
        if (env.event.width > 0 && env.event.height > 0) {
          setFrameSize({ width: env.event.width, height: env.event.height });
        }
        if (env.event.target_url && env.event.target_url !== "about:blank") {
          setUrlInput(env.event.target_url);
        }
      }
    });
  }, []);

  const refreshTabs = async () => {
    if (!browser) return;
    try {
      const next = await listCdpTargets(browser.port);
      if (mountedRef.current) setTargets(next);
    } catch (err) {
      reportError(err);
    }
  };

  const handleNewTab = async () => {
    if (!browser) return;
    try {
      const created = await createCdpTab(browser.port, null);
      if (!mountedRef.current) return;
      setTargets((prev) => [...prev, created]);
      await connectTarget(created);
    } catch (err) {
      reportError(err);
    }
  };

  const handleCloseTab = async (target: CdpTargetInfo) => {
    if (!browser) return;
    try {
      await closeCdpTab(browser.port, target.id);
      if (!mountedRef.current) return;
      const remain = targets.filter((t) => t.id !== target.id);
      setTargets(remain);
      if (activeTargetId === target.id) {
        if (remain[0]) {
          await connectTarget(remain[0]);
        } else {
          await detachCurrent();
          setActiveTargetId(null);
        }
      }
    } catch (err) {
      reportError(err);
    }
  };

  const goToUrl = async () => {
    const id = attachedTabRef.current;
    const raw = urlInput.trim();
    if (!id || !raw) return;
    try {
      await navigateCdp(id, { kind: "goto", url: raw });
      window.setTimeout(() => void refreshTabs(), 800);
    } catch (err) {
      reportError(err);
    }
  };

  const mapPoint = (el: HTMLImageElement, clientX: number, clientY: number) => {
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    return {
      x: Math.round(((clientX - rect.left) / rect.width) * frameSize.width),
      y: Math.round(((clientY - rect.top) / rect.height) * frameSize.height),
    };
  };

  const handleStageClick = (e: React.MouseEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapPoint(e.currentTarget, e.clientX, e.clientY);
    if (!pt) return;
    e.currentTarget.focus();
    void sendCdpInput(id, { kind: "click", x: pt.x, y: pt.y, button: "left" }).catch(reportError);
  };

  const handleStageWheel = (e: React.WheelEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapPoint(e.currentTarget, e.clientX, e.clientY);
    if (!pt) return;
    void sendCdpInput(id, {
      kind: "wheel",
      x: pt.x,
      y: pt.y,
      delta_x: Math.round(e.deltaX),
      delta_y: Math.round(e.deltaY),
    }).catch(reportError);
  };

  const handleTouchStart = (e: React.TouchEvent<HTMLImageElement>) => {
    const t = e.touches[0];
    if (!t) return;
    touchStartRef.current = { x: t.clientX, y: t.clientY, moved: false };
  };

  const handleTouchMove = (e: React.TouchEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    const t = e.touches[0];
    const prev = touchStartRef.current;
    if (!id || !t || !prev) return;
    const dx = prev.x - t.clientX;
    const dy = prev.y - t.clientY;
    if (Math.abs(dx) > 6 || Math.abs(dy) > 6) {
      prev.moved = true;
      prev.x = t.clientX;
      prev.y = t.clientY;
      const pt = mapPoint(e.currentTarget, t.clientX, t.clientY);
      if (pt) {
        void sendCdpInput(id, {
          kind: "wheel",
          x: pt.x,
          y: pt.y,
          delta_x: Math.round(dx * 2),
          delta_y: Math.round(dy * 2),
        }).catch(() => undefined);
      }
    }
  };

  const handleTouchEnd = () => {
    touchStartRef.current = null;
  };

  const handleStageKeyDown = (e: React.KeyboardEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    if (!id || e.metaKey || e.ctrlKey) return;
    if (
      [
        "Enter",
        "Backspace",
        "Tab",
        "Escape",
        "ArrowUp",
        "ArrowDown",
        "ArrowLeft",
        "ArrowRight",
      ].includes(e.key)
    ) {
      e.preventDefault();
      void sendCdpInput(id, { kind: "key", key: e.key }).catch(reportError);
    } else if (e.key.length === 1) {
      e.preventDefault();
      void sendCdpInput(id, { kind: "text", text: e.key }).catch(reportError);
    }
  };

  const submitText = async (withEnter = false) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const body = textInput;
    if (body) {
      await sendCdpInput(id, { kind: "text", text: body }).catch(reportError);
      setTextInput("");
    }
    if (withEnter) {
      await sendCdpInput(id, { kind: "key", key: "Enter" }).catch(reportError);
    }
  };

  const sendKey = (key: string) => {
    const id = attachedTabRef.current;
    if (!id) return;
    void sendCdpInput(id, { kind: "key", key }).catch(reportError);
  };

  const browserMcpMounted = Boolean(
    browser &&
    externalMcps.some(
      (m) => m.name === BROWSER_MCP_NAME && m.args.some((a) => a.includes(browser.cdp_url)),
    ),
  );

  const mountForAgent = async () => {
    if (!browser || mountingMcp) return;
    setMountingMcp(true);
    try {
      const ok = await saveExternalMcp({
        name: BROWSER_MCP_NAME,
        command: "npx",
        args: ["-y", "@playwright/mcp@latest", "--cdp-endpoint", browser.cdp_url],
        env: [],
      });
      if (ok) toast("已挂载给 Agent 共控");
    } finally {
      if (mountedRef.current) setMountingMcp(false);
    }
  };

  if (booting && !browser) {
    return <div className={styles.empty}>正在连接宿主机浏览器…</div>;
  }

  if (bootError && !browser) {
    return (
      <div className={styles.errorWrap}>
        <div className={styles.errorText}>{bootError}</div>
        <Button size="sm" variant="primary" onClick={() => void bootBrowser()}>
          重试
        </Button>
      </div>
    );
  }

  return (
    <div className={styles.root}>
      <div className={styles.browserTabs}>
        <div className={styles.tabStrip}>
          {targets.map((t) => (
            <div
              key={t.id}
              className={activeTargetId === t.id ? `${styles.bTab} ${styles.bTabOn}` : styles.bTab}
            >
              <button
                type="button"
                className={styles.bTabBtn}
                onClick={() => void connectTarget(t)}
              >
                {t.title || t.url || "新标签页"}
              </button>
              {targets.length > 1 ? (
                <button
                  type="button"
                  className={styles.bTabClose}
                  aria-label="关闭标签页"
                  onClick={() => void handleCloseTab(t)}
                >
                  <Icon name="x" size={10} />
                </button>
              ) : null}
            </div>
          ))}
        </div>
        <IconButton title="新建标签页" onClick={() => void handleNewTab()}>
          <Icon name="plus" size={14} />
        </IconButton>
      </div>

      <div className={styles.navBar}>
        <IconButton
          title="后退"
          disabled={!attachedTabRef.current}
          onClick={() =>
            attachedTabRef.current &&
            void navigateCdp(attachedTabRef.current, { kind: "back" }).catch(reportError)
          }
        >
          <Icon name="back" size={14} />
        </IconButton>
        <IconButton
          title="前进"
          disabled={!attachedTabRef.current}
          onClick={() =>
            attachedTabRef.current &&
            void navigateCdp(attachedTabRef.current, { kind: "forward" }).catch(reportError)
          }
        >
          <Icon name="chevR" size={14} />
        </IconButton>
        <IconButton
          title="刷新"
          disabled={!attachedTabRef.current}
          onClick={() =>
            attachedTabRef.current &&
            void navigateCdp(attachedTabRef.current, { kind: "reload" }).catch(reportError)
          }
        >
          <Icon name="refresh" size={14} />
        </IconButton>
        <input
          className={styles.urlInput}
          value={urlInput}
          placeholder="输入任意网址…"
          onChange={(e) => setUrlInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) void goToUrl();
          }}
        />
        <Button size="xs" variant="primary" onClick={() => void goToUrl()}>
          前往
        </Button>
      </div>

      <div className={styles.stageWrap}>
        {frameSrc ? (
          <img
            src={frameSrc}
            alt="浏览器实况"
            tabIndex={0}
            className={styles.cdpImg}
            onClick={handleStageClick}
            onWheel={handleStageWheel}
            onTouchStart={handleTouchStart}
            onTouchMove={handleTouchMove}
            onTouchEnd={handleTouchEnd}
            onKeyDown={handleStageKeyDown}
          />
        ) : (
          <div className={styles.empty}>等待画面…</div>
        )}
      </div>

      <div className={styles.inputBar}>
        <input
          className={styles.textInput}
          value={textInput}
          placeholder="输入文字到页面焦点…"
          onChange={(e) => setTextInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) void submitText(true);
          }}
        />
        <Button size="xs" onClick={() => void submitText(false)}>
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

      {browser ? (
        <div className={styles.statusBar}>
          <span className={styles.statusMeta}>
            {browser.browser_name} · 127.0.0.1:{browser.port}
          </span>
          {isAdmin ? (
            <Button
              size="xs"
              disabled={browserMcpMounted || mountingMcp}
              onClick={() => void mountForAgent()}
            >
              {browserMcpMounted ? "Agent 已共控" : mountingMcp ? "挂载中…" : "供 Agent 共控"}
            </Button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
