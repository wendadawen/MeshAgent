// 单轮耗时摘要与就近折叠口径：展示 TTFT、TPOT 及复用既有 TPS，不做独立仪表盘。

import { useState } from "react";
import { Icon } from "../../components/Icon";
import { formatTokRate } from "../../state/format";
import { calcFinishedTokRate } from "../../state/timelineHelpers";
import { calcTurnTiming, formatTpot, formatTtft } from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import styles from "./TurnTiming.module.css";

export function TurnTiming(props: { turn: TurnEntry }) {
  const { turn } = props;
  const [open, setOpen] = useState(false);
  const { ttft, tpot } = calcTurnTiming(turn);
  const ttftText = formatTtft(ttft);
  const tpotText = formatTpot(tpot);
  const rate = calcFinishedTokRate(turn);
  const tpsText = rate ? formatTokRate(rate.rate, rate.estimated) : "未知";

  return (
    <>
      <button
        type="button"
        className={`${styles.trigger} ${open ? styles.triggerOpen : ""}`}
        aria-expanded={open}
        aria-label={`性能明细：TTFT ${ttftText}，TPOT ${tpotText}`}
        onClick={() => setOpen((v) => !v)}
      >
        <span>
          TTFT {ttftText} · TPOT {tpotText}
        </span>
        <Icon name={open ? "chevD" : "chevR"} size={11} />
      </button>
      {open ? (
        <div className={styles.detail} role="region" aria-label="本轮性能详情">
          <div>
            TTFT <span className={styles.val}>{ttftText}</span>（{ttft.note}）· TPOT{" "}
            <span className={styles.val}>{tpotText}</span>（{tpot.note}）· TPS{" "}
            <span className={styles.val}>{tpsText}</span>
          </div>
          <div className={styles.scope}>
            事件流观测口径，非服务端实测；未上报逐次推理边界，不按思考切换或工具间隔拆分独立请求。
          </div>
        </div>
      ) : null}
    </>
  );
}
