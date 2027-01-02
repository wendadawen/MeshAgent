// Git 三个子页共用的「分支信息」行，以及增删数、相对上游的领先落后。

import { useState, type ReactNode } from "react";
import type { GitBranchInfo } from "../../state/types";
import styles from "./GitInfoLine.module.css";

export function LineStats(props: { additions?: number; deletions?: number }) {
  const { additions = 0, deletions = 0 } = props;
  if (additions <= 0 && deletions <= 0) return null;
  return (
    <span className={styles.stats}>
      {additions > 0 ? <span className={styles.add}>+{additions}</span> : null}
      {deletions > 0 ? <span className={styles.del}>−{deletions}</span> : null}
    </span>
  );
}

/** 一行小字，跟着列表滚走；放不下时整段折行，数字靠右。 */
export function GitInfoLine(props: { children: ReactNode; end?: ReactNode }) {
  return (
    <div className={styles.line} data-git-info="">
      {props.children}
      {props.end ? <span className={styles.end}>{props.end}</span> : null}
    </div>
  );
}

/** 分支名放不下时省略，点一下换行看全。 */
export function GitBranchName(props: { name: string }) {
  const [full, setFull] = useState(false);
  return (
    <button
      type="button"
      className={full ? `${styles.name} ${styles.nameFull}` : styles.name}
      title={props.name}
      aria-expanded={full}
      onClick={() => setFull((v) => !v)}
    >
      {props.name}
    </button>
  );
}

/** 本地分支相对上游：↑ 未推送、↓ 未拉取，为 0 不显示；没有上游显示「未推送」。 */
export function GitSyncState({ branch }: { branch?: GitBranchInfo }) {
  if (!branch || branch.remote) return null;
  const { ahead, behind, upstream } = branch;
  if (!upstream) {
    return (
      <span className={styles.nums} title="这个分支没有上游，还没有推送">
        未推送
      </span>
    );
  }
  if (ahead <= 0 && behind <= 0) return null;
  const detail = [
    ahead > 0 ? `${ahead} 个提交未推送到 ${upstream}` : "",
    behind > 0 ? `${upstream} 上有 ${behind} 个提交未拉取` : "",
  ]
    .filter(Boolean)
    .join("，");
  return (
    <span className={styles.nums} title={detail} aria-label={detail}>
      {ahead > 0 ? <span>↑{ahead}</span> : null}
      {behind > 0 ? <span>↓{behind}</span> : null}
    </span>
  );
}
