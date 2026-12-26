// 文件预览与差异顶栏的可横滑面包屑路径：工作区相对路径的每个中间目录均可点击跳转，外部绝对路径保持完整展示并默认对齐末尾。

import { Fragment, useLayoutEffect, useMemo, useRef } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { sanitizeBidiDisplay } from "./filesTreeHelpers";
import chrome from "./workspaceChrome.module.css";

interface PathBreadcrumbDir {
  name: string;
  path: string;
}

interface ParsedPathBreadcrumbs {
  dirs: PathBreadcrumbDir[];
  leaf: string;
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
    // 外部绝对路径或容器窄于路径总宽时默认对齐末尾（一眼看到文件名），并在容器 resize 时重新对齐。
    const align = () => {
      el.scrollLeft = alignEnd || el.scrollWidth > el.clientWidth ? el.scrollWidth : 0;
    };
    align();
    return observeElementResize(el, align);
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
