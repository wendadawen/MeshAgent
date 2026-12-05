// 设置页 Agents 列表与二级详情子面板。

import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import { formatLimit } from "../components/ModelPopover";
import type { ProviderInfo, ProviderKind } from "../state/types";
import styles from "./SettingsView.module.css";

const PROTO_LABEL: Record<ProviderKind, string> = {
  cursor: "ACP",
  agy: "ACP",
  codex: "JSON-RPC",
  claude: "Stream",
  mock: "Mock",
};

export function SettingsAgents(props: {
  providers: ProviderInfo[];
  selected: ProviderKind | null;
  onSelect: (kind: ProviderKind | null) => void;
}) {
  const detail = props.selected ? (props.providers.find((p) => p.kind === props.selected) ?? null) : null;

  if (!detail) {
    return (
      <>
        <h2 className={styles.heading}>Agents</h2>
        <div className={styles.card}>
          {props.providers.map((item) => (
            <button
              key={item.kind}
              type="button"
              className={`${styles.row} ${styles.clickRow}`}
              onClick={() => props.onSelect(item.kind)}
            >
              <VendorBadge kind={item.kind} size="md" />
              <div className={styles.rowText}>
                <b>
                  {VENDOR_LABELS[item.kind]}
                  <span className={styles.proto}>{PROTO_LABEL[item.kind]}</span>
                </b>
                <small className={styles.mono}>
                  {item.available ? `${item.version ?? "已就绪"} · ${item.models.length} 个模型族` : "未检测到 CLI"}
                </small>
              </div>
              <span className={item.available ? styles.okt : styles.offt}>{item.available ? "可用" : "未安装"}</span>
              <Icon name="chevR" size={14} className={styles.mutedIco} />
            </button>
          ))}
        </div>
      </>
    );
  }

  return (
    <>
      <div className={styles.agentHead}>
        <button type="button" className={styles.ib} title="返回" onClick={() => props.onSelect(null)}>
          <Icon name="back" size={16} />
        </button>
        <VendorBadge kind={detail.kind} size="md" />
        <span>{VENDOR_LABELS[detail.kind]}</span>
        <span className={styles.proto}>{PROTO_LABEL[detail.kind]}</span>
      </div>
      <div className={styles.subHead}>CLI</div>
      <div className={styles.card}>
        <div className={styles.row}>
          <div className={styles.rowText}><b>版本</b></div>
          <span className={styles.val}>{detail.version ?? "未知"}</span>
        </div>
        <div className={styles.row}>
          <div className={styles.rowText}><b>默认模型</b></div>
          <span className={styles.val}>{detail.default_model ?? "—"}</span>
        </div>
      </div>
      <div className={styles.subHead}>可用模型（{detail.models.length}）</div>
      <div className={styles.card}>
        {detail.models.map((m) => (
          <div key={m.id} className={styles.row}>
            <div className={styles.rowText}>
              <b>{m.label}</b>
              <small className={styles.mono}>
                {m.id}
                {m.efforts.length ? ` · 强度: ${m.efforts.join("/")}` : ""}
              </small>
            </div>
            <span className={styles.val}>{formatLimit(m.context_limit)}</span>
          </div>
        ))}
      </div>
    </>
  );
}
