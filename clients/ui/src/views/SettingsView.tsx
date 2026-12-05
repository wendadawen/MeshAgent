// 极简精工设置页：Link 外观主题 + Hub 服务启停 + 4 家 Agent 探测 + Link 授权配对管理。

import { useState } from "react";
import { Button } from "../components/Button";
import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import { StatusDot } from "../components/StatusDot";
import type { DeviceLevel, MeshController, ThemePref } from "../state/types";
import styles from "./SettingsView.module.css";

type Tab = "appearance" | "hub" | "agents" | "links";

export function SettingsView(props: {
  store: MeshController;
  narrow: boolean;
  sidebarCollapsed: boolean;
  onExpandSidebar: () => void;
  onBack: () => void;
}) {
  const { store } = props;
  const [tab, setTab] = useState<Tab>("hub");
  const [pairLevel, setPairLevel] = useState<DeviceLevel>("write");
  const [pairCode, setPairCode] = useState<string | null>(null);
  const [pairBusy, setPairBusy] = useState(false);

  const issueCode = async () => {
    setPairBusy(true);
    try {
      const res = await store.createPairingCode(pairLevel);
      setPairCode(res.code);
    } catch (err) {
      store.notify(err instanceof Error ? err.message : "生成配对码失败");
    } finally {
      setPairBusy(false);
    }
  };

  const copyCode = () => {
    if (!pairCode) return;
    void navigator.clipboard?.writeText(pairCode).then(() => store.notify("已复制配对码"));
  };

  return (
    <section className={styles.wrap}>
      <header className={styles.top}>
        {props.sidebarCollapsed ? (
          <button type="button" className={styles.ib} title="展开侧栏" onClick={props.onExpandSidebar}>
            <Icon name="sidebar" size={16} />
          </button>
        ) : null}
        <button type="button" className={styles.backBtn} onClick={props.onBack}>
          <Icon name="back" size={15} />
          <span>返回对话</span>
        </button>
        <span className={styles.topTitle}>设置</span>
      </header>

      <div className={styles.body}>
        <nav className={styles.nav}>
          <div className={styles.navGroup}>本 Link</div>
          <NavBtn icon="monitor" label="外观与主题" active={tab === "appearance"} onClick={() => setTab("appearance")} />
          <div className={styles.navSep} />
          <div className={styles.navGroup}>当前 Hub</div>
          <NavBtn icon="server" label="Hub 服务" active={tab === "hub"} onClick={() => setTab("hub")} />
          <NavBtn icon="bolt" label="Agents" active={tab === "agents"} onClick={() => setTab("agents")} />
          <NavBtn
            icon="link"
            label="Link 授权"
            active={tab === "links"}
            onClick={() => {
              setTab("links");
              void store.refreshDevices();
            }}
          />
        </nav>

        <div className={styles.content}>
          <div className={styles.contentIn}>
            {tab === "appearance" ? (
              <>
                <h2 className={styles.heading}>外观与主题</h2>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}>
                      <b>颜色模式</b>
                      <small>默认跟随系统亮暗外观，也可手动固定</small>
                    </div>
                    <div className={styles.seg}>
                      {(
                        [
                          { id: "system", label: "跟随系统" },
                          { id: "light", label: "浅色" },
                          { id: "dark", label: "深色" },
                        ] as { id: ThemePref; label: string }[]
                      ).map((opt) => (
                        <button
                          key={opt.id}
                          type="button"
                          className={store.themePref === opt.id ? styles.segOn : styles.segBtn}
                          onClick={() => store.setThemePref(opt.id)}
                        >
                          {opt.label}
                        </button>
                      ))}
                    </div>
                  </div>
                </div>
              </>
            ) : null}

            {tab === "hub" ? (
              <>
                <h2 className={styles.heading}>Hub 服务</h2>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <StatusDot tone={store.connection.state === "connected" ? "online" : "offline"} />
                    <div className={styles.rowText}>
                      <b>{store.connection.state === "connected" ? store.connection.server.name : "本机 Hub"}</b>
                      <small className={styles.mono}>
                        {store.daemon.wsUrl ?? "未运行"}
                      </small>
                    </div>
                    {store.capabilities.canManageLocalDaemon ? (
                      <Button
                        variant={store.daemon.running ? "danger" : "primary"}
                        size="sm"
                        disabled={store.daemonBusy}
                        onClick={() => void store.toggleDaemon()}
                      >
                        {store.daemonBusy ? "处理中…" : store.daemon.running ? "停止服务" : "启动服务"}
                      </Button>
                    ) : null}
                  </div>
                  <div className={styles.row}>
                    <div className={styles.rowText}>
                      <b>热进程休眠</b>
                      <small>空闲 15 分钟自动休眠释放内存，下次发消息按 external_id 无感恢复</small>
                    </div>
                    <span className={styles.tag}>已启用</span>
                  </div>
                </div>
              </>
            ) : null}

            {tab === "agents" ? (
              <>
                <h2 className={styles.heading}>Agents</h2>
                <div className={styles.card}>
                  {store.providers.map((item) => (
                    <div key={item.kind} className={styles.row}>
                      <VendorBadge kind={item.kind} size="md" />
                      <div className={styles.rowText}>
                        <b>{VENDOR_LABELS[item.kind]}</b>
                        <small className={styles.mono}>
                          {item.available
                            ? `${item.version ?? "已就绪"} · ${item.models.length} 个模型族`
                            : "未在 Hub 本机检测到 CLI"}
                        </small>
                      </div>
                      <span className={item.available ? styles.tagOk : styles.tag}>
                        {item.available ? "可用" : "未安装"}
                      </span>
                    </div>
                  ))}
                </div>
              </>
            ) : null}

            {tab === "links" ? (
              <>
                <h2 className={styles.heading}>Link 授权</h2>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}>
                      <b>生成一次性配对码</b>
                      <small>手机或其他电脑 Link 粘贴配对码即可接入本 Hub（10 分钟有效）</small>
                    </div>
                    <div className={styles.seg}>
                      <button
                        type="button"
                        className={pairLevel === "write" ? styles.segOn : styles.segBtn}
                        onClick={() => setPairLevel("write")}
                      >
                        读写
                      </button>
                      <button
                        type="button"
                        className={pairLevel === "admin" ? styles.segOn : styles.segBtn}
                        onClick={() => setPairLevel("admin")}
                      >
                        管理
                      </button>
                    </div>
                    <Button variant="primary" size="sm" disabled={pairBusy} onClick={() => void issueCode()}>
                      生成
                    </Button>
                  </div>
                  {pairCode ? (
                    <div className={styles.pairBox}>
                      <code className={styles.pairCode}>{pairCode}</code>
                      <Button variant="secondary" size="xs" onClick={copyCode}>
                        <Icon name="copy" size={12} />
                        <span>复制</span>
                      </Button>
                    </div>
                  ) : null}
                </div>

                <div className={styles.subHead}>已配对 Link（{store.devices.length}）</div>
                <div className={styles.card}>
                  {store.devices.length === 0 ? (
                    <div className={styles.emptyRow}>暂无外部已配对 Link</div>
                  ) : (
                    store.devices.map((device) => (
                      <div key={device.id} className={styles.row}>
                        <div className={styles.rowText}>
                          <b>{device.name}</b>
                          <small className={styles.mono}>{device.level === "admin" ? "管理权限" : "读写权限"}</small>
                        </div>
                        <Button variant="danger" size="xs" onClick={() => void store.revokeDevice(device.id)}>
                          踢下线
                        </Button>
                      </div>
                    ))
                  )}
                </div>
              </>
            ) : null}
          </div>
        </div>
      </div>
    </section>
  );
}

function NavBtn(props: { icon: "monitor" | "server" | "bolt" | "link"; label: string; active: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      className={props.active ? `${styles.navBtn} ${styles.navOn}` : styles.navBtn}
      onClick={props.onClick}
    >
      <Icon name={props.icon} size={15} />
      <span>{props.label}</span>
    </button>
  );
}
