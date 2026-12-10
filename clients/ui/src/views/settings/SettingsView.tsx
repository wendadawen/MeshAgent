// 设置页：左侧导航（Link / Hub / 关于）+ 右侧内容；窄屏为导航与内容两级页面。

import { useEffect, useRef, useState } from "react";
import { Icon, type IconName } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { registerBackHandler } from "../../state/back";
import { VENDOR_NAME } from "../../state/format";
import { refreshLinks, refreshProcesses } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import { setNarrowView } from "../../state/ui";
import { AgentDetail, AgentsPage } from "./AgentPages";
import { HubServicePage, LinksPage, NetworkPage } from "./HubPages";
import { GeneralPage, HubsPage, NotifyPage } from "./LinkPages";
import { AboutPage, McpPage, UsagePage } from "./MorePages";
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
  ["usage", "用量", "chart"],
  ["mcp", "外部 MCP", "plug"],
];
const TITLES = Object.fromEntries(
  [...LINK_PAGES, ...HUB_PAGES, ["about", "关于", "info"]].map(([k, t]) => [k, t]),
) as Record<Page, string>;

const ADMIN_ONLY_PAGES = new Set<Page>(["host", "links", "mcp"]);

export function SettingsView(props: { narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const requested = useMesh((s) => s.settingsPage);
  const [page, setPage] = useState<Page | null>(
    (requested as Page | null) ?? (props.narrow ? null : "general"),
  );
  const [agent, setAgent] = useState<string | null>(null);
  const currentLink = useMesh((s) => s.currentLink);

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

  // 管理级专属页面严格白名单仅 admin 可见；网络（含本机局域网/中继开关）、Agents（只读）与用量页对读写 Link 保持开放。
  const hideAdminPages = currentLink?.level !== "admin";
  const visibleHubPages = hideAdminPages
    ? HUB_PAGES.filter(([k]) => !ADMIN_ONLY_PAGES.has(k))
    : HUB_PAGES;
  const rawCurrent: Page = page ?? "general";
  const current: Page = hideAdminPages && ADMIN_ONLY_PAGES.has(rawCurrent) ? "general" : rawCurrent;
  const showContent = !props.narrow || page !== null;

  const go = (next: Page) => {
    setPage(next);
    setAgent(null);
    if (next === "links") void refreshLinks();
    if (next === "host") void refreshProcesses();
  };
  const back = () => {
    if (agent) setAgent(null);
    else if (props.narrow && page) setPage(null);
    else setNarrowView("list");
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
