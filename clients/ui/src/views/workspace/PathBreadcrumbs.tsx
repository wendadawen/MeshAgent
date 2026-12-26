// 文件预览与差异顶栏的可横滑面包屑路径：工作区相对路径的每个中间目录均可点击跳转，外部绝对路径保持完整展示并默认对齐末尾。

import { Fragment, useLayoutEffect, useMemo, useRef } from "react";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import chrome from "./workspaceChrome.module.css";

interface PathBreadcrumbDir {
  name: string;
  path: string;
}

interface ParsedPathBreadcrumbs {
  dirs: PathBreadcrumbDir[];
  leaf: string;
}

const BIDI_DISPLAY_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;

function sanitizeBidiDisplay(text: string): string {
  return text.replace(
    BIDI_DISPLAY_RE,
    (ch) => `[U+${(ch.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

/** 将工作区相对路径拆分为中间目录与末尾文件名；外部绝对路径或根目录单文件不拆分。 */
export function splitPathBreadcrumbs(path: string): ParsedPathBreadcrumbs {
  if (!path || isAbsoluteFilePath(path)) {
    return { dirs: [], leaf: path };
  }
  const parts = path.split("/");
  if (parts.length <= 1 || parts.some((part) => !part)) {
    return { dirs: [], leaf: path };
  }
  const leaf = parts[parts.length - 1] ?? "";
  const dirs: PathBreadcrumbDir[] = [];
  let acc = "";
  for (let i = 0; i < parts.length - 1; i += 1) {
    const name = parts[i] ?? "";
    acc = acc ? `${acc}/${name}` : name;
    dirs.push({ name, path: acc });
  }
  return { dirs, leaf };
}

export function PathBreadcrumbs(props: {
  path: string;
  alignEnd?: boolean;
  onSelectDir?: (dirPath: string) => void;
}) {
  const { path, alignEnd = false, onSelectDir } = props;
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const parsed = useMemo(() => splitPathBreadcrumbs(path), [path]);
  const clickable = Boolean(onSelectDir && parsed.dirs.length > 0);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    // 外部绝对路径默认定位到末尾（一眼看到文件名与就近目录），右划即可拉出完整前置路径；工作区相对路径从头展示。
    el.scrollLeft = alignEnd ? el.scrollWidth : 0;
  }, [path, alignEnd]);

  const safePath = sanitizeBidiDisplay(path);

  if (!clickable) {
    return (
      <div
        key={path}
        ref={scrollRef}
        className={chrome.monoScroll}
        data-path-breadcrumbs=""
        title={safePath}
      >
        <bdi>{safePath}</bdi>
      </div>
    );
  }

  return (
    <div
      key={path}
      ref={scrollRef}
      role="navigation"
      aria-label="文件路径导航"
      className={`${chrome.monoScroll} ${chrome.pathBar}`}
      data-path-breadcrumbs=""
      title={safePath}
    >
      {parsed.dirs.map((dir) => {
        const safeDirPath = sanitizeBidiDisplay(dir.path);
        const safeDirName = sanitizeBidiDisplay(dir.name);
        return (
          <Fragment key={dir.path}>
            <button
              type="button"
              className={chrome.pathSeg}
              title={`跳转到目录 ${safeDirPath}`}
              aria-label={`跳转到目录 ${safeDirPath}`}
              onClick={() => onSelectDir?.(dir.path)}
            >
              <bdi>{safeDirName}</bdi>
            </button>
            <span className={chrome.pathSep} aria-hidden="true">
              /
            </span>
          </Fragment>
        );
      })}
      <span className={chrome.pathLeaf}>
        <bdi>{sanitizeBidiDisplay(parsed.leaf)}</bdi>
      </span>
    </div>
  );
}
