// 设置页：左侧导航（Link / Hub / 关于）+ 右侧内容；窄屏为导航与内容两级页面。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon, type IconName } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { VENDOR_NAME } from "../../lib/format";
import { useHubStatus } from "../../state/selectors";
import { usePrefs } from "../../state/prefs";
import { useMesh } from "../../state/store";
import { useUpdater } from "../../state/updater";
import { useModalBack } from "../hooks";
import { AboutPage } from "./AboutPage";
import { AgentDetail, AgentsPage } from "./AgentPages";
import { HubServicePage, LinksPage, NetworkPage } from "./HubPages";
import { GeneralPage, HubsPage, NotifyPage } from "./LinkPages";
import { McpPage } from "./McpPage";
import { formatAppVersion, NETWORK_MODE_LABELS, NOTIFY_ROWS, THEME_LABELS } from "./parts";
import navStyles from "./SettingsNav.module.css";

type Page =
  "general" | "notify" | "hubs" | "host" | "links" | "network" | "agents" | "mcp" | "about";

const LINK_PAGES: [Page, string, IconName][] = [
  ["general", "通用", "sliders"],
  ["notify", "通知", "bell"],
  ["hubs", "Hub 列表", "server"],
];
const HUB_PAGES: [Page, string, IconName][] = [
  ["host", "Hub 服务", "power"],
  ["links", "Link", "phone"],
  ["network", "网络", "globe"],
  ["agents", "Agents", "cpu"],
  ["mcp", "扩展与 MCP", "plug"],
];
const TITLES = Object.fromEntries(
  [...LINK_PAGES, ...HUB_PAGES, ["about", "关于", "info"]].map(([k, t]) => [k, t]),
) as Record<Page, string>;

const LINK_IDENTITY_PAGES = new Set<Page>(["host", "links", "mcp"]);

export function SettingsView(props: { narrow: boolean }) {
  const requested = useMesh((s) => s.settingsPage);
  const [page, setPage] = useState<Page | null>(
    (requested as Page | null) ?? (props.narrow ? null : "general"),
  );
  const [agent, setAgent] = useState<string | null>(null);
  const [dirty, setDirty] = useState(false);
  const [pendingNav, setPendingNav] = useState<(() => void) | null>(null);
  const dirtyRef = useRef(false);
  const lastSyncedPageRef = useRef<Page | null>((requested as Page | null) ?? null);
  const contentInRef = useRef<HTMLDivElement>(null);
  const navBtnRefs = useRef<Partial<Record<Page, HTMLButtonElement | null>>>({});
  const hubId = useMesh((s) => s.hubId);
  const currentLink = useMesh((s) => s.currentLink);
  const hubName = useMesh((s) => s.hubName);
  const hubsCount = useMesh((s) => s.hubs.length);
  const providers = useMesh((s) => s.providers);
  const connection = useMesh((s) => s.connection);
  const revoked = connection.state === "disconnected" && connection.reason?.code === "unauthorized";
  const theme = usePrefs((s) => s.theme);
  const notify = usePrefs((s) => s.notify);
  const updateCurrent = useUpdater((s) => s.state.current);
  const { current: currentHub, online, localStopped } = useHubStatus();

  const onDirtyChange = useCallback((next: boolean) => {
    dirtyRef.current = next;
    setDirty(next);
  }, []);

  const requestNav = useCallback((action: () => void) => {
    if (dirtyRef.current) {
      setPendingNav(() => action);
      return;
    }
    action();
  }, []);

  useModalBack(() => setPendingNav(null), pendingNav !== null);

  useEffect(() => {
    setAgent(null);
    setPendingNav(null);
    dirtyRef.current = false;
    setDirty(false);
  }, [hubId]);

  useEffect(() => {
    if (!requested || requested === lastSyncedPageRef.current) return;
    lastSyncedPageRef.current = requested as Page;
    setPage(requested as Page);
    setAgent(null);
    setPendingNav(null);
  }, [requested]);

  const navStateRef = useRef({ agent, page });
  navStateRef.current = { agent, page };

  const leaveSubPage = useCallback(() => {
    lastSyncedPageRef.current = null;
    useMesh.setState({ settingsPage: null });
    setPage(null);
  }, []);

  useEffect(() => {
    return registerBackHandler(() => {
      if (navStateRef.current.agent) {
        requestNav(() => setAgent(null));
        return true;
      }
      if (props.narrow && navStateRef.current.page) {
        requestNav(leaveSubPage);
        return true;
      }
      return false;
    }, BACK_PRIORITY.view);
  }, [props.narrow, requestNav, leaveSubPage]);

  // 尚未取得当前 Link 身份前不暴露依赖配对身份的 Hub 管理页；仅同机 Hub 已停止时保留「Hub 服务」以支持本机启动。
  // 切 Hub 握手/重连期间或有未保存草稿（非撤销断线）时暂不踢出已打开的子页。
  const canOpenPage = (p: Page) =>
    !LINK_IDENTITY_PAGES.has(p) || currentLink !== null || (p === "host" && localStopped);
  const handshaking =
    hubId !== null && (connection.state === "connecting" || connection.state === "reconnecting");
  const pageAllowed = page === null || canOpenPage(page);
  const holdDirtyPage = dirty && !revoked && page !== null;
  const activePage = page !== null && (pageAllowed || handshaking || holdDirtyPage) ? page : null;
  useEffect(() => {
    if (page !== null && !pageAllowed && !handshaking && !holdDirtyPage) {
      leaveSubPage();
    }
  }, [page, pageAllowed, handshaking, holdDirtyPage, leaveSubPage]);
  const lastHubPagesRef = useRef<Set<Page>>(new Set());
  if (!handshaking) {
    lastHubPagesRef.current = new Set(HUB_PAGES.filter(([k]) => canOpenPage(k)).map(([k]) => k));
  }
  const visibleHubPages = HUB_PAGES.filter(
    ([k]) =>
      canOpenPage(k) ||
      ((handshaking || holdDirtyPage) && (k === page || lastHubPagesRef.current.has(k))),
  );
  const current: Page = activePage ?? "general";
  const showContent = !props.narrow || activePage !== null;
  const narrowSub = props.narrow && activePage !== null;

  // 窄屏进入子页时隐藏了 .nav，需主动迁焦至内容区；返回一级列表时归还焦点至对应导航项。
  const prevNarrowSubRef = useRef<{ sub: boolean; page: Page | null }>({
    sub: narrowSub,
    page: activePage,
  });
  useEffect(() => {
    const prev = prevNarrowSubRef.current;
    prevNarrowSubRef.current = { sub: narrowSub, page: activePage };
    if (!props.narrow) return;
    if (narrowSub && !prev.sub) {
      contentInRef.current?.focus({ preventScroll: true });
    } else if (!narrowSub && prev.sub && prev.page) {
      navBtnRefs.current[prev.page]?.focus({ preventScroll: true });
    }
  }, [props.narrow, narrowSub, activePage]);

  const applyGo = (next: Page) => {
    lastSyncedPageRef.current = next;
    useMesh.setState({ settingsPage: next });
    setPage(next);
    setAgent(null);
  };
  const go = (next: Page) => {
    if (next === page && agent === null) return;
    requestNav(() => applyGo(next));
  };
  const back = () => {
    if (agent) requestNav(() => setAgent(null));
    else if (props.narrow && activePage) requestNav(leaveSubPage);
    else
      requestNav(() => {
        lastSyncedPageRef.current = null;
        useMesh.setState({ mode: "chat", settingsPage: null, narrowView: "list" });
      });
  };
  const notifyEnabledCount = NOTIFY_ROWS.reduce(
    (acc, r) => acc + Number(notify[r.key] === true),
    0,
  );
  const notifySummary =
    notifyEnabledCount === 0
      ? "已关闭"
      : notifyEnabledCount === NOTIFY_ROWS.length
        ? "已开启"
        : `已开 ${notifyEnabledCount} 项`;
  const appVer = formatAppVersion(updateCurrent, connection);
  const availAgents = providers.filter((p) => p.available).length;
  const navSummary: Partial<Record<Page, string>> = {
    general: THEME_LABELS[theme],
    notify: notifySummary,
    hubs: hubsCount === 0 ? "未添加" : hubName || `${hubsCount} 个`,
    host: online ? "在线" : localStopped ? "已停止" : currentHub ? "离线" : undefined,
    network: currentHub ? NETWORK_MODE_LABELS[currentHub.networkMode] : undefined,
    agents: providers.length > 0 ? `${availAgents} 可用` : undefined,
    about: appVer,
  };

  const navButton = ([key, label, icon]: [Page, string, IconName]) => {
    const summary = props.narrow ? navSummary[key] : undefined;
    return (
      <button
        key={key}
        ref={(el) => {
          navBtnRefs.current[key] = el;
        }}
        type="button"
        aria-current={!props.narrow && current === key ? "page" : undefined}
        className={
          !props.narrow && current === key
            ? `${navStyles.navBtn} ${navStyles.navOn}`
            : navStyles.navBtn
        }
        onClick={() => go(key)}
      >
        <Icon name={icon} size={props.narrow ? 16 : 15} className={navStyles.navIco} />
        <span className={navStyles.navLabel}>{label}</span>
        {summary ? <span className={navStyles.navMeta}>{summary}</span> : null}
        <Icon name="chevR" size={14} className={navStyles.navChev} />
      </button>
    );
  };

  const hubKey = hubId ?? "none";

  const content = () => {
    if (current === "agents" && agent)
      return (
        <AgentDetail
          key={hubKey}
          kind={agent}
          narrow={props.narrow}
          onBack={() => requestNav(() => setAgent(null))}
          onDirtyChange={onDirtyChange}
        />
      );
    switch (current) {
      case "general":
        return <GeneralPage key={hubKey} />;
      case "notify":
        return <NotifyPage />;
      case "hubs":
        return <HubsPage />;
      case "host":
        return <HubServicePage key={hubKey} />;
      case "links":
        return <LinksPage key={hubKey} />;
      case "network":
        return <NetworkPage key={hubKey} onDirtyChange={onDirtyChange} />;
      case "agents":
        return <AgentsPage key={hubKey} onOpen={setAgent} />;
      case "mcp":
        return <McpPage key={hubKey} onDirtyChange={onDirtyChange} />;
      case "about":
        return <AboutPage />;
    }
  };

  return (
    <section className={navStyles.wrap}>
      {props.narrow ? (
        <header className={navStyles.top}>
          <IconButton title="返回" onClick={back}>
            <Icon name="back" size={18} />
          </IconButton>
          <span className={navStyles.topTitle}>
            {narrowSub
              ? current === "agents" && agent
                ? (VENDOR_NAME[agent as keyof typeof VENDOR_NAME] ?? agent)
                : TITLES[current]
              : "设置"}
          </span>
        </header>
      ) : null}
      <div className={narrowSub ? `${navStyles.body} ${navStyles.sub}` : navStyles.body}>
        <nav className={navStyles.nav} aria-label="设置导航">
          {!props.narrow ? (
            <div className={navStyles.navTop}>
              <button type="button" className={navStyles.backBtn} onClick={back}>
                <Icon name="back" size={15} />
                <span>返回</span>
              </button>
            </div>
          ) : null}
          <div className={navStyles.navScroll}>
            <div className={navStyles.navHead}>Link</div>
            <div className={navStyles.navGroup}>{LINK_PAGES.map(navButton)}</div>
            <div className={navStyles.navHead}>Hub</div>
            <div className={navStyles.navGroup}>{visibleHubPages.map(navButton)}</div>
            <div className={navStyles.navSep} />
            <div className={navStyles.navAboutGroup}>{navButton(["about", "关于", "info"])}</div>
          </div>
        </nav>
        <div className={navStyles.content}>
          {showContent ? (
            <div
              key={`${current}:${agent ?? ""}`}
              ref={contentInRef}
              tabIndex={-1}
              className={navStyles.contentIn}
            >
              {props.narrow || (current === "agents" && agent) ? null : (
                <h1 className={navStyles.heading}>{TITLES[current]}</h1>
              )}
              {content()}
            </div>
          ) : null}
        </div>
      </div>
      {pendingNav ? (
        <Dialog
          title="放弃未保存的更改？"
          narrow
          onClose={() => setPendingNav(null)}
          footer={
            <>
              <Button onClick={() => setPendingNav(null)}>继续编辑</Button>
              <Button
                variant="danger"
                onClick={() => {
                  const next = pendingNav;
                  setPendingNav(null);
                  dirtyRef.current = false;
                  setDirty(false);
                  next();
                }}
              >
                放弃并切换
              </Button>
            </>
          }
        >
          切换后将丢失未保存内容。
        </Dialog>
      ) : null}
    </section>
  );
}
