// 设置页：左侧导航（Link / Hub / 关于）+ 右侧内容；窄屏为导航与内容两级页面。

import { useEffect, useRef, useState } from "react";
import { Icon, VendorMark, type IconName } from "../../components/Icon";
import { QuotaBuckets } from "../../components/QuotaBuckets";
import { Button, IconButton, Tag } from "../../components/controls";
import { registerBackHandler } from "../../state/back";
import { clock, formatResetIn, VENDOR_NAME } from "../../state/format";
import { useHubStatus } from "../../state/selectors";
import { usePrefs, type ThemePref } from "../../state/prefs";
import { useMesh } from "../../state/store";
import type { ProviderQuota } from "../../state/types";
import { useUpdater } from "../../state/updater";
import { isBurnPaceFast } from "../chat/QuotaPopover";
import { useQuotaLoader } from "../chat/useQuotaLoader";
import { useNow } from "../hooks";
import { AgentDetail, AgentsPage } from "./AgentPages";
import { HubServicePage, LinksPage, NetworkPage } from "./HubPages";
import { GeneralPage, HubsPage, NotifyPage } from "./LinkPages";
import { AboutPage, McpPage } from "./MorePages";
import { Card, EmptyRow, Group, Value } from "./parts";
import moreStyles from "./MorePages.module.css";
import navStyles from "./SettingsNav.module.css";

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

const THEME_LABELS: Record<ThemePref, string> = {
  system: "跟随系统",
  light: "亮色",
  dark: "暗色",
};

const NETWORK_MODE_LABELS = {
  auto: "自动",
  lan_only: "仅局域网",
  relay_only: "仅中继",
} as const;

export function SettingsView(props: { narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const requested = useMesh((s) => s.settingsPage);
  const [page, setPage] = useState<Page | null>(
    (requested as Page | null) ?? (props.narrow ? null : "general"),
  );
  const [agent, setAgent] = useState<string | null>(null);
  const currentLink = useMesh((s) => s.currentLink);
  const hubName = useMesh((s) => s.hubName);
  const hubsCount = useMesh((s) => s.hubs.length);
  const providers = useMesh((s) => s.providers);
  const connection = useMesh((s) => s.connection);
  const theme = usePrefs((s) => s.theme);
  const notify = usePrefs((s) => s.notify);
  const updateCurrent = useUpdater((s) => s.state.current);
  const { current: currentHub, online, localStopped } = useHubStatus();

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
  const pageAllowed = page === null || canOpenPage(page);
  const activePage = page !== null && pageAllowed ? page : null;
  useEffect(() => {
    if (page !== null && !pageAllowed) {
      setPage(null);
    }
  }, [page, pageAllowed]);
  const visibleHubPages = HUB_PAGES.filter(([k]) => canOpenPage(k));
  const current: Page = activePage ?? "general";
  const showContent = !props.narrow || activePage !== null;

  const go = (next: Page) => {
    setPage(next);
    setAgent(null);
  };
  const back = () => {
    if (agent) setAgent(null);
    else if (props.narrow && activePage) setPage(null);
    else useMesh.setState({ mode: "chat", narrowView: "list" });
  };
  const notifyEnabledCount =
    Number(notify.approval) + Number(notify.done) + Number(notify.failed) + Number(notify.sound);
  const notifySummary =
    notifyEnabledCount === 0
      ? "已关闭"
      : notifyEnabledCount === 4
        ? "已开启"
        : `已开 ${notifyEnabledCount} 项`;
  const appVer = updateCurrent
    ? `v${updateCurrent}`
    : connection.state === "connected"
      ? `v${connection.server.version}`
      : undefined;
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
        type="button"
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
    <section className={navStyles.wrap}>
      <header className={navStyles.top}>
        {props.narrow ? (
          <IconButton title="返回" onClick={back}>
            <Icon name="back" size={18} />
          </IconButton>
        ) : props.collapsed ? (
          <IconButton title="展开侧栏" onClick={props.onExpand}>
            <Icon name="sidebar" />
          </IconButton>
        ) : null}
        <span className={navStyles.topTitle}>
          {props.narrow && activePage
            ? current === "agents" && agent
              ? (VENDOR_NAME[agent as keyof typeof VENDOR_NAME] ?? agent)
              : TITLES[current]
            : "设置"}
        </span>
      </header>
      <div
        className={
          props.narrow && activePage ? `${navStyles.body} ${navStyles.sub}` : navStyles.body
        }
      >
        <nav className={navStyles.nav}>
          <div className={navStyles.navHead}>Link</div>
          <div className={navStyles.navGroup}>{LINK_PAGES.map(navButton)}</div>
          <div className={navStyles.navHead}>Hub</div>
          <div className={navStyles.navGroup}>{visibleHubPages.map(navButton)}</div>
          <div className={navStyles.navSep} />
          <div className={navStyles.navAboutGroup}>{navButton(["about", "关于", "info"])}</div>
        </nav>
        <div className={navStyles.content}>
          {showContent ? (
            <div key={`${current}:${agent ?? ""}`} className={navStyles.contentIn}>
              {props.narrow || (current === "agents" && agent) ? null : (
                <h1 className={navStyles.heading}>{TITLES[current]}</h1>
              )}
              {content()}
            </div>
          ) : null}
        </div>
      </div>
    </section>
  );
}

function usageEmptyHint(q: ProviderQuota): string {
  if (q.stale && !q.logged_in) {
    return q.checked_at ? `同步失败 · 上次同步 ${clock(q.checked_at)}` : "同步失败，稍后重试";
  }
  if (!q.logged_in) return "未登录";
  if (q.provider === "claude") return "首轮对话后同步";
  return "暂无官方额度";
}

export function UsagePage() {
  const quotas = useMesh((s) => s.quotas);
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: false });
  const now = useNow(30_000);
  const list = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);

  return (
    <>
      <Group
        title="实时额度"
        extra={
          <Button size="xs" disabled={!online || loading} onClick={() => void reload()}>
            {loading ? "刷新中…" : "刷新"}
          </Button>
        }
      />
      {list.length === 0 ? (
        <Card>
          <EmptyRow>{loading ? "正在读取各 Agent 官方额度…" : "暂无额度数据"}</EmptyRow>
        </Card>
      ) : (
        <div className={moreStyles.usageStack}>
          {list.map((q) => (
            <div key={q.provider} className={moreStyles.usageCard}>
              <div className={moreStyles.usageHead}>
                <VendorMark kind={q.provider} size="tile" />
                <span className={moreStyles.usageTitle}>
                  {VENDOR_NAME[q.provider]}
                  {q.plan_label ? <Tag>{q.plan_label}</Tag> : null}
                </span>
                <Value tone={q.logged_in ? "ok" : "off"}>
                  {q.stale && q.logged_in
                    ? q.checked_at
                      ? `上次同步 ${clock(q.checked_at)}`
                      : "上次同步"
                    : q.stale
                      ? "同步失败"
                      : q.logged_in
                        ? "已登录"
                        : "未登录"}
                </Value>
              </div>
              {q.buckets.length > 0 ? (
                <QuotaBuckets
                  variant="page"
                  zeroAt={0}
                  lowAt={20}
                  items={q.buckets.map((b, idx) => ({
                    key: b.id ?? `${b.label}-${idx}`,
                    label: b.label,
                    remainingPercent: b.remaining_percent,
                    resetText: formatResetIn(b.resets_at, now),
                    detail: b.detail ?? null,
                    paceWarn: isBurnPaceFast(b, now),
                  }))}
                />
              ) : (
                <div className={moreStyles.usageNote}>{usageEmptyHint(q)}</div>
              )}
            </div>
          ))}
        </div>
      )}
    </>
  );
}
