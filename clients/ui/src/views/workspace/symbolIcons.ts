// @react-symbols/icons 按需动态加载共享 Hook，避免工作区主分包静态内嵌整套文件图标库。

import { useEffect, useState } from "react";

export type SymbolIconsMod = typeof import("@react-symbols/icons/utils");

let cachedSymbolIcons: SymbolIconsMod | null = null;
let loadingSymbolIcons: Promise<SymbolIconsMod> | null = null;

export function useSymbolIcons(): SymbolIconsMod | null {
  const [mod, setMod] = useState<SymbolIconsMod | null>(cachedSymbolIcons);
  useEffect(() => {
    if (cachedSymbolIcons) {
      if (mod !== cachedSymbolIcons) setMod(cachedSymbolIcons);
      return;
    }
    let alive = true;
    loadingSymbolIcons ??= import("@react-symbols/icons/utils").then((m) => {
      cachedSymbolIcons = m;
      return m;
    });
    void loadingSymbolIcons.then(
      (m) => {
        if (alive) setMod(m);
      },
      () => {
        loadingSymbolIcons = null;
      },
    );
    return () => {
      alive = false;
    };
  }, [mod]);
  return mod;
}
