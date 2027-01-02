// 文件预览与差异顶栏的可横滑面包屑路径：工作区相对路径的每个中间目录均可点击跳转，外部绝对路径保持完整展示并默认对齐末尾。

import { Fragment, useLayoutEffect, useMemo, useRef, type ReactNode } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { useNarrow } from "../hooks";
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

/** 提取路径的父目录部分（兼容 POSIX 与 Windows 路径）；根目录单文件无父目录时返回空串。 */
export function extractParentDir(path: string): string {
  if (!path) return "";
  const idx = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  if (idx < 0) return "";
  if (idx === 0) return path.slice(0, 1);
  if (idx === 2 && /^[A-Za-z]:$/.test(path.slice(0, 2))) return path.slice(0, 3);
  return path.slice(0, idx);
}

interface PathBreadcrumbsProps {
  path: string;
  alignEnd?: boolean;
  dirOnly?: boolean;
  className?: string;
  onSelectDir?: (dirPath: string) => void;
  /** 代替文件名的一行（打开多个文件时的切换入口），给了就分两行显示。 */
  nameSlot?: ReactNode;
}

/** 手机上文件名单独一行，目录以小字放在下面左右滑动；其他宽度保持单行路径。 */
export function PathBreadcrumbs(props: PathBreadcrumbsProps) {
  const narrow = useNarrow();
  if (props.dirOnly || !(narrow || props.nameSlot)) return <PathLine {...props} />;
  const dir = extractParentDir(props.path);
  return (
    <div className={chrome.pathStack}>
      {props.nameSlot ?? (
        <span className={chrome.pathName}>
          <bdi>
            {sanitizeBidiDisplay(
              dir ? props.path.slice(dir.length).replace(/^[/\\]/, "") : props.path,
            )}
          </bdi>
        </span>
      )}
      {dir ? <PathLine {...props} dirOnly /> : null}
    </div>
  );
}

function PathLine(props: PathBreadcrumbsProps) {
  const { path, alignEnd = false, dirOnly = false, className, onSelectDir } = props;
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const parsed = useMemo(() => splitPathBreadcrumbs(path), [path]);
  const externalParent = useMemo(
    () => (dirOnly && parsed.dirs.length === 0 ? extractParentDir(path) : ""),
    [dirOnly, parsed.dirs.length, path],
  );
  const hasDirItems = parsed.dirs.length > 0;
  const emptyDirOnly = dirOnly && !hasDirItems && !externalParent;
  const clickable = Boolean(onSelectDir && hasDirItems);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el || emptyDirOnly) return;
    // 外部绝对路径或容器窄于路径总宽时默认对齐末尾（一眼看到文件名/末端目录），并在容器 resize 时重新对齐。
    const align = () => {
      el.scrollLeft = alignEnd || el.scrollWidth > el.clientWidth ? el.scrollWidth : 0;
    };
    align();
    return observeElementResize(el, align);
  }, [path, alignEnd, emptyDirOnly]);

  if (emptyDirOnly) return null;

  const safePath = sanitizeBidiDisplay(path);
  const extra = className ? ` ${className}` : "";

  if (!clickable) {
    const displayText = dirOnly
      ? sanitizeBidiDisplay(
          hasDirItems ? (parsed.dirs[parsed.dirs.length - 1]?.path ?? "") : externalParent,
        )
      : safePath;
    if (dirOnly) {
      return (
        <div
          key={path}
          ref={scrollRef}
          className={`${chrome.monoScroll} ${chrome.pathBar} ${chrome.pathDirOnly}${extra}`}
          data-path-breadcrumbs=""
          title={safePath}
        >
          <span className={chrome.pathInner}>
            <bdi>{displayText}</bdi>
          </span>
        </div>
      );
    }
    return (
      <div
        key={path}
        ref={scrollRef}
        className={`${chrome.monoScroll}${extra}`}
        data-path-breadcrumbs=""
        title={safePath}
      >
        <bdi>{displayText}</bdi>
      </div>
    );
  }

  const dirItems = parsed.dirs.map((dir, index) => {
    const safeDirPath = sanitizeBidiDisplay(dir.path);
    const safeDirName = sanitizeBidiDisplay(dir.name);
    const showSep = !dirOnly || index < parsed.dirs.length - 1;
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
        {showSep ? (
          <span className={chrome.pathSep} aria-hidden="true">
            /
          </span>
        ) : null}
      </Fragment>
    );
  });

  return (
    <div
      key={path}
      ref={scrollRef}
      role="navigation"
      aria-label="文件路径导航"
      className={`${chrome.monoScroll} ${chrome.pathBar}${dirOnly ? ` ${chrome.pathDirOnly}` : ""}${extra}`}
      data-path-breadcrumbs=""
      title={safePath}
    >
      {dirOnly ? (
        <span className={chrome.pathInner}>{dirItems}</span>
      ) : (
        <>
          {dirItems}
          <span className={chrome.pathLeaf}>
            <bdi>{sanitizeBidiDisplay(parsed.leaf)}</bdi>
          </span>
        </>
      )}
    </div>
  );
}
