// 模型弹层：当前账号可用的模型、推理强度、快速档；底部显示驱动实际下发的参数。

import { Icon } from "../../components/Icon";
import { Segmented, Switch } from "../../components/controls";
import { MenuSep, MenuTitle, Popover } from "../../components/overlays";
import { setModel } from "../../state/actions";
import { EFFORT_LABEL, modelParams, VENDOR_NAME } from "../../state/format";
import { useVisibleModels } from "../../state/selectors";
import type { ModelInfo, Session } from "../../state/types";
import styles from "./Composer.module.css";

export function ModelMenu(props: { session: Session; busy: boolean }) {
  const { session } = props;
  const models = useVisibleModels(session.provider, session.model);
  const current = models.find((m) => m.id === session.model) ?? null;

  const pick = (m: ModelInfo) => {
    const effort =
      m.efforts.length === 0
        ? null
        : session.effort && m.efforts.includes(session.effort)
          ? session.effort
          : m.default_effort;
    void setModel(m.id, effort, session.fast && m.supports_fast);
  };

  return (
    <Popover placement="above-start" className={styles.mpop}>
      <MenuTitle>{VENDOR_NAME[session.provider]} · 本机登录</MenuTitle>
      <div className={styles.mlist}>
        {models.map((m) => (
          <button key={m.id} type="button" className={styles.mrow} onClick={() => pick(m)}>
            <span className={styles.mname}>{m.label}</span>
            <span className={styles.mmeta}>{m.supports_image ? "" : "不收图片"}</span>
            <span className={styles.mcheck}>
              {m.id === session.model ? <Icon name="check" size={14} /> : null}
            </span>
          </button>
        ))}
      </div>
      {current && current.efforts.length > 1 ? (
        <>
          <MenuSep />
          <div className={styles.mopt}>
            推理强度
            <Segmented
              value={session.effort ?? current.default_effort ?? ""}
              options={current.efforts.map((e) => [e, EFFORT_LABEL[e] ?? e] as const)}
              onChange={(e) => void setModel(session.model, e, session.fast)}
            />
          </div>
        </>
      ) : null}
      {current?.supports_fast ? (
        <div className={styles.mopt}>
          快速档
          <Switch
            on={session.fast}
            label="快速档"
            onChange={(on) => void setModel(session.model, session.effort, on)}
          />
        </div>
      ) : null}
      <div className={styles.mfoot}>
        <span className={styles.mparams}>
          {modelParams(session.model, session.effort, session.fast)}
        </span>
        {props.busy ? <span>下一轮生效</span> : null}
      </div>
    </Popover>
  );
}
