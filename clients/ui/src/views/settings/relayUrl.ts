// 中继地址提交前校验（与服务端 crates/transport validate_relay_url 规则一致；空串允许清空）。

export function validateRelayUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/[\u0000-\u0020\u007f]/.test(trimmed)) return "中继地址不能包含空白或控制字符";
  if (trimmed.includes("#")) return "中继地址不允许包含 # 片段";
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return "中继地址格式或端口非法";
  }
  if (parsed.protocol !== "wss:" && parsed.protocol !== "ws:") {
    return "中继地址必须以 wss:// 或 ws:// 开头";
  }
  if (!parsed.hostname) return "中继地址缺少有效主机名";
  if (parsed.username || parsed.password) {
    return "中继地址不允许包含 user:pass@ 凭据，请使用 ?token= 参数";
  }
  return null;
}
