// 额度加载共用钩子：按需或进入时拉取官方额度，离线自动暂停并以请求序号防过期回包误关 loading。

import { useCallback, useEffect, useRef, useState } from "react";
import { refreshQuotas } from "../../state/hubActions";
import { useMesh } from "../../state/store";

export function useQuotaLoader(options: { onlyWhenEmpty: boolean }) {
  const { onlyWhenEmpty } = options;
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const reqSeqRef = useRef(0);

  const reload = useCallback(async () => {
    if (useMesh.getState().connection.state !== "connected") return;
    const seq = (reqSeqRef.current += 1);
    setLoading(true);
    try {
      await refreshQuotas();
    } finally {
      if (reqSeqRef.current === seq) setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!online) {
      reqSeqRef.current += 1;
      setLoading(false);
      return;
    }
    if (!onlyWhenEmpty || useMesh.getState().quotas.length === 0) void reload();
    return () => {
      reqSeqRef.current += 1;
    };
  }, [online, onlyWhenEmpty, reload]);

  return { online, loading, reload };
}
