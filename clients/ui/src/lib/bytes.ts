// 零状态 Base64 字节解码工具：非法字符集直接失败，避免把坏数据当成空文件。

const BASE64_RE = /^[A-Za-z0-9+/]*={0,2}$/;
const B64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/** 标准规范 Base64（无空白、长度对齐、仅字母数字与 `+/=` 且遵循 RFC 4648 §3.5 填充低位归零）。 */
export function isCanonicalBase64(value: string): boolean {
  if (value.length % 4 !== 0 || !BASE64_RE.test(value)) return false;
  if (value.endsWith("==")) {
    const idx = B64_ALPHABET.indexOf(value[value.length - 3]!);
    return idx >= 0 && (idx & 0x0f) === 0;
  }
  if (value.endsWith("=")) {
    const idx = B64_ALPHABET.indexOf(value[value.length - 2]!);
    return idx >= 0 && (idx & 0x03) === 0;
  }
  return true;
}

/** 解码为字节；失败时抛出明确错误，不再静默返回空数组。 */
export function base64ToBytes(b64: string): Uint8Array<ArrayBuffer> {
  if (!isCanonicalBase64(b64)) throw new Error("Base64 内容无效");
  let binary: string;
  try {
    binary = atob(b64);
  } catch {
    throw new Error("Base64 解码失败");
  }
  const buf = new ArrayBuffer(binary.length);
  const bytes = new Uint8Array(buf);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}
