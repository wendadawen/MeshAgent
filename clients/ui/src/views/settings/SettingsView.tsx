// 设置页：左侧导航（Link / Hub / 关于）+ 右侧内容；窄屏为导航与内容两级页面。

import { useEffect, useRef, useState } from "react";
import { Icon, type IconName } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { registerBackHandler } from "../../state/back";
import { VENDOR_NAME } from "../../state/format";
import { refreshLinks, refreshProcesses } from "../../state/hubActions";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { AgentDetail, AgentsPage } from "./AgentPages";
import { HubServicePage, LinksPage, NetworkPage } from "./HubPages";
import { GeneralPage, HubsPage, NotifyPage } from "./LinkPages";
import { AboutPage, McpPage } from "./MorePages";
import { UsagePage } from "./UsagePage";
import styles from "./Settings.module.css";

type Page =
  | "general"
  | "notify"
  | "hubs"
  | "host"
  | "links"
  | "network"
  | "agents"
  | "usage"
  | "mcp"
  | "about";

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
  ["usage", "额度", "chart"],
  ["mcp", "外部 MCP", "plug"],
];
const TITLES = Object.fromEntries(
  [...LINK_PAGES, ...HUB_PAGES, ["about", "关于", "info"]].map(([k, t]) => [k, t]),
) as Record<Page, string>;

const LINK_IDENTITY_PAGES = new Set<Page>(["host", "links", "mcp"]);

export function SettingsView(props: { narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const requested = useMesh((s) => s.settingsPage);
  const [page, setPage] = useState<Page | null>(
    (requested as Page | null) ?? (props.narrow ? null : "general"),
  );
  const [agent, setAgent] = useState<string | null>(null);
  const currentLink = useMesh((s) => s.currentLink);
  const { localStopped } = useHubStatus();

  useEffect(() => {
    if (!requested) return;
    setPage(requested as Page);
    setAgent(null);
    useMesh.setState({ settingsPage: null });
  }, [requested]);

  const navStateRef = useRef({ agent, page });
  navStateRef.current = { agent, page };

  useEffect(() => {
    if (!props.narrow) return;
    return registerBackHandler(() => {
      if (navStateRef.current.agent) {
        setAgent(null);
        return true;
      }
      if (navStateRef.current.page) {
        setPage(null);
        return true;
      }
      return false;
    });
  }, [props.narrow]);

  // 尚未取得当前 Link 身份前不暴露依赖配对身份的 Hub 管理页；仅同机 Hub 已停止时保留「Hub 服务」以支持本机启动。
  const canOpenPage = (p: Page) =>
    !LINK_IDENTITY_PAGES.has(p) || currentLink !== null || (p === "host" && localStopped);
  const visibleHubPages = HUB_PAGES.filter(([k]) => canOpenPage(k));
  const rawCurrent: Page = page ?? "general";
  const current: Page = canOpenPage(rawCurrent) ? rawCurrent : "general";
  const showContent = !props.narrow || page !== null;

  const go = (next: Page) => {
    setPage(next);
    setAgent(null);
    if (next === "links" && currentLink) void refreshLinks();
    if (next === "host" && currentLink) void refreshProcesses();
  };
  const back = () => {
    if (agent) setAgent(null);
    else if (props.narrow && page) setPage(null);
    else useMesh.setState({ mode: "chat", narrowView: "list" });
  };
  const navButton = ([key, label, icon]: [Page, string, IconName]) => (
    <button
      key={key}
      type="button"
      className={
        !props.narrow && current === key ? `${styles.navBtn} ${styles.navOn}` : styles.navBtn
      }
      onClick={() => go(key)}
    >
      <Icon name={icon} size={15} className={styles.navIco} />
      {label}
      <Icon name="chevR" size={13} className={styles.navChev} />
    </button>
  );

  const content = () => {
    if (current === "agents" && agent)
      return <AgentDetail kind={agent} narrow={props.narrow} onBack={() => setAgent(null)} />;
    switch (current) {
      case "general":
        return <GeneralPage />;
      case "notify":
        return <NotifyPage />;
      case "hubs":
        return <HubsPage />;
      case "host":
        return <HubServicePage />;
      case "links":
        return <LinksPage />;
      case "network":
        return <NetworkPage />;
      case "agents":
        return <AgentsPage onOpen={setAgent} />;
      case "usage":
        return <UsagePage />;
      case "mcp":
        return <McpPage />;
      case "about":
        return <AboutPage />;
    }
  };

  return (
    <section className={styles.wrap}>
      <header className={styles.top}>
        {props.narrow ? (
          <IconButton title="返回" onClick={back}>
            <Icon name="back" />
          </IconButton>
        ) : props.collapsed ? (
          <IconButton title="展开侧栏" onClick={props.onExpand}>
            <Icon name="sidebar" />
          </IconButton>
        ) : null}
        <span className={styles.topTitle}>
          {props.narrow && page
            ? current === "agents" && agent
              ? (VENDOR_NAME[agent as keyof typeof VENDOR_NAME] ?? agent)
              : TITLES[current]
            : "设置"}
        </span>
      </header>
      <div className={props.narrow && page ? `${styles.body} ${styles.sub}` : styles.body}>
        <nav className={styles.nav}>
          <div className={styles.navHead}>Link</div>
          {LINK_PAGES.map(navButton)}
          <div className={styles.navHead}>Hub</div>
          {visibleHubPages.map(navButton)}
          <div className={styles.navSep} />
          {navButton(["about", "关于", "info"])}
        </nav>
        <div className={styles.content}>
          {showContent ? (
            <div key={`${current}:${agent ?? ""}`} className={styles.contentIn}>
              {props.narrow || (current === "agents" && agent) ? null : (
                <h1 className={styles.heading}>{TITLES[current]}</h1>
              )}
              {content()}
            </div>
          ) : null}
        </div>
      </div>
    </section>
  );
}
