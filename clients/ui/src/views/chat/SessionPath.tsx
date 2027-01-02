// 会话项目路径：单行可左右滑看全，最少完整露出末尾目录名，点一下复制完整路径。

import { useLayoutEffect, useRef } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { baseName, homePath, safeBidiText } from "../../lib/format";
import { copyText } from "../../state/ui";
import styles from "./SessionPath.module.css";

export function SessionPath(props: { cwd: string; className?: string }) {
  const { cwd, className } = props;
  const scrollRef = useRef<HTMLDivElement>(null);
  const leafRef = useRef<HTMLSpanElement>(null);
  const shown = safeBidiText(homePath(cwd));
  const leaf = safeBidiText(baseName(cwd));
  const parents = shown.endsWith(leaf) ? shown.slice(0, -leaf.length) : "";

  useLayoutEffect(() => {
    const el = scrollRef.current;
    const leafEl = leafRef.current;
    if (!el || !leafEl) return;
    // 反向排列时 0 就是末尾。
    el.scrollLeft = 0;
    const measure = () => el.style.setProperty("--leaf-w", `${Math.ceil(leafEl.offsetWidth)}px`);
    measure();
    return observeElementResize(leafEl, measure);
  }, [cwd]);

  return (
    <div
      ref={scrollRef}
      className={className ? `${styles.track} ${className}` : styles.track}
      data-session-path=""
    >
      <button
        type="button"
        className={styles.path}
        title={safeBidiText(cwd)}
        onClick={() => copyText(cwd, "已复制路径")}
      >
        <bdi>
          <span className={styles.parents}>{parents}</span>
          <span ref={leafRef} className={styles.leaf}>
            {leaf}
          </span>
        </bdi>
      </button>
    </div>
  );
}
