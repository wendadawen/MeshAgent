// 设置页（1:1 对齐 docs/prototype/meshagent.html：通用外观/字号/发送键、Hub 服务、Link 配对、Agents 二级详情、关于）。

import { useEffect, useState } from "react";
import { Button } from "../components/Button";
import { Icon, type IconName } from "../components/Icon";
import { StatusDot } from "../components/StatusDot";
import type { DeviceLevel, MeshController, ProviderKind, ThemePref } from "../state/types";
import { SettingsAgents } from "./SettingsAgents";
import styles from "./SettingsView.module.css";

type Tab = "general" | "host" | "links" | "agents" | "about";

export function SettingsView(props: {
  store: MeshController;
  narrow: boolean;
  sidebarCollapsed: boolean;
  onExpandSidebar: () => void;
  onBack: () => void;
}) {
  const { store } = props;
  const [tab, setTab] = useState<Tab>("general");
  const [agentDetail, setAgentDetail] = useState<ProviderKind | null>(null);
  const [pairLevel, setPairLevel] = useState<DeviceLevel>("write");
  const [pair, setPair] = useState<{ code: string; expiresAt: number; level: DeviceLevel } | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const [pairBusy, setPairBusy] = useState(false);

  useEffect(() => {
    if (!pair) return;
    const id = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [pair]);

  const issueCode = async () => {
    setPairBusy(true);
    try {
      const res = await store.createPairingCode(pairLevel);
      setPair({ code: res.code, expiresAt: res.expiresAt, level: pairLevel });
      setNow(Date.now());
    } catch (err) {
      store.notify(err instanceof Error ? err.message : "生成配对码失败");
    } finally {
      setPairBusy(false);
    }
  };

  const hubName = store.connection.state === "connected" ? store.connection.server.name : "本机 Hub";
  const pairSecs = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;

  return (
    <section className={styles.wrap}>
      <header className={styles.top}>
        {props.narrow ? (
          <button type="button" className={styles.ib} title="返回" onClick={props.onBack}>
            <Icon name="back" size={16} />
          </button>
        ) : props.sidebarCollapsed ? (
          <button type="button" className={styles.ib} title="展开侧栏" onClick={props.onExpandSidebar}>
            <Icon name="sidebar" size={16} />
          </button>
        ) : null}
        <span className={styles.topTitle}>设置</span>
      </header>

      <div className={styles.body}>
        <nav className={styles.nav}>
          <div className={styles.navGroup}>本 Link</div>
          <NavBtn icon="sliders" label="通用" active={tab === "general"} onClick={() => { setTab("general"); setAgentDetail(null); }} />
          <div className={styles.navGroup}>Hub · {hubName}</div>
          <NavBtn icon="power" label="Hub 服务" active={tab === "host"} onClick={() => { setTab("host"); setAgentDetail(null); }} />
          <NavBtn
            icon="phone"
            label="Link"
            active={tab === "links"}
            onClick={() => { setTab("links"); setAgentDetail(null); void store.refreshDevices(); }}
          />
          <NavBtn icon="cpu" label="Agents" active={tab === "agents"} onClick={() => { setTab("agents"); setAgentDetail(null); }} />
          <div className={styles.navSep} />
          <NavBtn icon="info" label="关于" active={tab === "about"} onClick={() => { setTab("about"); setAgentDetail(null); }} />
        </nav>

        <div className={styles.content}>
          <div className={styles.contentIn}>
            {tab === "general" ? (
              <>
                <h2 className={styles.heading}>通用</h2>
                <div className={styles.subHead}>外观</div>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>主题</b></div>
                    <div className={styles.seg}>
                      {([["system", "跟随系统"], ["light", "亮色"], ["dark", "暗色"]] as [ThemePref, string][]).map(([id, label]) => (
                        <button key={id} type="button" className={store.themePref === id ? styles.segOn : styles.segBtn} onClick={() => store.setThemePref(id)}>
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>字体大小</b></div>
                    <div className={styles.seg}>
                      {([[0.93, "小"], [1, "标准"], [1.07, "大"], [1.15, "特大"]] as [number, string][]).map(([val, label]) => (
                        <button key={val} type="button" className={store.fontScale === val ? styles.segOn : styles.segBtn} onClick={() => store.setFontScale(val)}>
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                </div>
                <div className={styles.subHead}>输入</div>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>发送消息</b></div>
                    <div className={styles.seg}>
                      <button type="button" className={store.sendKey === "enter" ? styles.segOn : styles.segBtn} onClick={() => store.setSendKey("enter")}>Enter</button>
                      <button type="button" className={store.sendKey === "mod" ? styles.segOn : styles.segBtn} onClick={() => store.setSendKey("mod")}>⌘ Enter</button>
                    </div>
                  </div>
                </div>
                <div className={styles.subHead}>语言</div>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>界面语言</b></div>
                    <span className={styles.val}>简体中文</span>
                  </div>
                </div>
              </>
            ) : null}

            {tab === "host" ? (
              <>
                <h2 className={styles.heading}>Hub 服务</h2>
                <div className={styles.card}>
                  <div className={styles.hstat}>
                    <StatusDot tone={store.connection.state === "connected" ? "online" : "offline"} />
                    <div className={styles.rowText}>
                      <b>{store.connection.state === "connected" ? "运行中" : "已停止"}</b>
                      <small className={styles.mono}>{store.daemon.wsUrl ?? "—"}</small>
                    </div>
                    {store.capabilities.canManageLocalDaemon ? (
                      <Button variant={store.daemon.running ? "danger" : "primary"} size="sm" disabled={store.daemonBusy} onClick={() => void store.toggleDaemon()}>
                        <Icon name="power" size={14} />
                        <span>{store.daemonBusy ? "处理中" : store.daemon.running ? "停止" : "启动"}</span>
                      </Button>
                    ) : null}
                  </div>
                </div>
                <div className={styles.subHead}>运行</div>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>空闲休眠</b><small>无活动 15 分钟自动释放常驻进程，下次发消息无感恢复</small></div>
                    <span className={styles.val}>15 分钟</span>
                  </div>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>日志路径</b><small className={styles.mono}>~/.meshagent/server.log</small></div>
                    <span className={styles.val}>4MB 轮转</span>
                  </div>
                </div>
              </>
            ) : null}

            {tab === "links" ? (
              <>
                <h2 className={styles.heading}>Link</h2>
                <div className={styles.subHead}>配对</div>
                <div className={styles.card}>
                  {pair && pairSecs > 0 ? (
                    <div className={styles.row}>
                      <div className={styles.rowText}>
                        <span className={styles.pair}>{pair.code}</span>
                        <small>{Math.floor(pairSecs / 60)}:{String(pairSecs % 60).padStart(2, "0")} · {pair.level === "admin" ? "管理" : "读写"}</small>
                      </div>
                      <Button variant="secondary" size="sm" onClick={() => void navigator.clipboard?.writeText(pair.code).then(() => store.notify("已复制"))}>
                        <Icon name="copy" size={14} />
                        <span>复制</span>
                      </Button>
                      <button type="button" className={styles.ib} title="作废" onClick={() => setPair(null)}>
                        <Icon name="x" size={15} />
                      </button>
                    </div>
                  ) : (
                    <div className={styles.row}>
                      <div className={styles.rowText}><b>权限</b></div>
                      <div className={styles.seg}>
                        <button type="button" className={pairLevel === "write" ? styles.segOn : styles.segBtn} onClick={() => setPairLevel("write")}>读写</button>
                        <button type="button" className={pairLevel === "admin" ? styles.segOn : styles.segBtn} onClick={() => setPairLevel("admin")}>管理</button>
                      </div>
                      <Button variant="primary" size="sm" disabled={pairBusy} onClick={() => void issueCode()}>生成配对码</Button>
                    </div>
                  )}
                </div>

                <div className={styles.subHead}>已配对</div>
                <div className={styles.card}>
                  {store.devices.length === 0 ? (
                    <div className={styles.emptyRow}>无已配对 Link</div>
                  ) : (
                    store.devices.map((device) => (
                      <div key={device.id} className={styles.row}>
                        <Icon name="phone" size={17} className={styles.mutedIco} />
                        <div className={styles.rowText}>
                          <b>{device.name}</b>
                          <small>{device.level === "admin" ? "管理" : "读写"}</small>
                        </div>
                        <Button variant="secondary" size="xs" onClick={() => void store.revokeDevice(device.id)}>踢下线</Button>
                      </div>
                    ))
                  )}
                </div>
              </>
            ) : null}

            {tab === "agents" ? (
              <SettingsAgents providers={store.providers} selected={agentDetail} onSelect={setAgentDetail} />
            ) : null}

            {tab === "about" ? (
              <>
                <h2 className={styles.heading}>关于</h2>
                <div className={styles.card}>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>MeshAgent</b><small className={styles.mono}>v0.1.0</small></div>
                    <span className={styles.okt}>已就绪</span>
                  </div>
                  <div className={styles.row}>
                    <div className={styles.rowText}><b>项目主页</b><small className={styles.mono}>github.com/wendadawen/MeshAgent</small></div>
                  </div>
                </div>
              </>
            ) : null}
          </div>
        </div>
      </div>
    </section>
  );
}

function NavBtn(props: { icon: IconName; label: string; active: boolean; onClick: () => void }) {
  return (
    <button type="button" className={props.active ? `${styles.navBtn} ${styles.navOn}` : styles.navBtn} onClick={props.onClick}>
      <Icon name={props.icon} size={15} />
      <span>{props.label}</span>
    </button>
  );
}
