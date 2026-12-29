// 内置浏览器 SSRF 主机分类器：WHATWG IPv4/IPv6、过渡段、云元数据与通配 DNS fail-closed 解析。

export type HostClass = "public" | "loopback" | "forbidden";

function parseWhatwgIpv4(
  host: string,
): [number, number, number, number] | null {
  if (!host) return null;
  const parts = host.split(".");
  if (
    parts.length === 0 ||
    parts.length > 4 ||
    parts.some((p) => p.length === 0)
  ) {
    return null;
  }
  const nums: number[] = [];
  for (const part of parts) {
    let val: number;
    if (part.startsWith("0x") || part.startsWith("0X")) {
      const hex = part.slice(2);
      if (!/^[0-9a-fA-F]*$/.test(hex)) return null;
      const trimmed = hex.replace(/^0+/, "");
      val = trimmed ? Number.parseInt(trimmed, 16) : 0;
    } else if (part.length > 1 && part.startsWith("0")) {
      if (!/^[0-7]+$/.test(part)) return null;
      const trimmed = part.replace(/^0+/, "");
      val = trimmed ? Number.parseInt(trimmed, 8) : 0;
    } else {
      if (!/^\d+$/.test(part)) return null;
      const trimmed = part.replace(/^0+/, "");
      val = trimmed ? Number.parseInt(trimmed, 10) : 0;
    }
    if (!Number.isSafeInteger(val) || val < 0) return null;
    nums.push(val);
  }
  const last = nums[nums.length - 1];
  const leading = nums.slice(0, -1);
  if (leading.some((n) => n >= 256)) return null;
  const maxLast = 2 ** (8 * (5 - nums.length));
  if (last >= maxLast) return null;
  let addr = last;
  for (let i = 0; i < leading.length; i += 1) {
    addr += leading[i] * 2 ** (8 * (3 - i));
  }
  return [
    (addr >>> 24) & 0xff,
    (addr >>> 16) & 0xff,
    (addr >>> 8) & 0xff,
    addr & 0xff,
  ];
}

function parseIpv6Hextets(raw: string): number[] | null {
  if (!raw.includes(":")) return null;
  let work = raw;
  const lastColon = work.lastIndexOf(":");
  if (lastColon >= 0 && work.slice(lastColon + 1).includes(".")) {
    const v4 = parseWhatwgIpv4(work.slice(lastColon + 1));
    if (!v4) return null;
    const hi = ((v4[0] << 8) | v4[1]).toString(16);
    const lo = ((v4[2] << 8) | v4[3]).toString(16);
    work = `${work.slice(0, lastColon + 1)}${hi}:${lo}`;
  }
  const halves = work.split("::");
  if (halves.length > 2) return null;
  const parseGroup = (seg: string): number[] | null => {
    if (!seg) return [];
    const out: number[] = [];
    for (const part of seg.split(":")) {
      if (!/^[0-9a-f]{1,4}$/.test(part)) return null;
      out.push(Number.parseInt(part, 16));
    }
    return out;
  };
  const left = parseGroup(halves[0]);
  if (!left) return null;
  if (halves.length === 1) return left.length === 8 ? left : null;
  const right = parseGroup(halves[1]);
  if (!right) return null;
  const missing = 8 - left.length - right.length;
  if (missing < 1) return null;
  return [...left, ...Array<number>(missing).fill(0), ...right];
}

function extractEmbeddedIpv4(
  s: number[],
): [number, number, number, number] | null {
  const pairToV4 = (
    hi: number,
    lo: number,
  ): [number, number, number, number] => [
    (hi >>> 8) & 0xff,
    hi & 0xff,
    (lo >>> 8) & 0xff,
    lo & 0xff,
  ];
  const zeroPrefix =
    s[0] === 0 && s[1] === 0 && s[2] === 0 && s[3] === 0 && s[4] === 0;
  if (zeroPrefix && (s[5] === 0xffff || s[5] === 0)) {
    return pairToV4(s[6], s[7]);
  }
  if (
    s[0] === 0 &&
    s[1] === 0 &&
    s[2] === 0 &&
    s[3] === 0 &&
    s[4] === 0xffff &&
    s[5] === 0
  ) {
    return pairToV4(s[6], s[7]);
  }
  if (
    s[0] === 0x0064 &&
    s[1] === 0xff9b &&
    ((s[2] === 0 && s[3] === 0 && s[4] === 0 && s[5] === 0) || s[2] === 0x0001)
  ) {
    return pairToV4(s[6], s[7]);
  }
  if (s[0] === 0x2002) return pairToV4(s[1], s[2]);
  if (s[0] === 0x2001 && s[1] === 0x0000) {
    return pairToV4(~s[6] & 0xffff, ~s[7] & 0xffff);
  }
  return null;
}

function classifyIpv4(v4: [number, number, number, number]): HostClass {
  const [a, b, c, d] = v4;
  if (
    (a === 169 && b === 254) ||
    (a === 100 && b === 100 && c === 100 && d === 200)
  ) {
    return "forbidden";
  }
  if (a === 127 || a === 0) return "loopback";
  return "public";
}

function classifyIpv6(s: number[]): HostClass {
  // 链路本地 fe80::/10、废弃 site-local fec0::/10 与 ULA / 云元数据 fc00::/7。
  if ((s[0] & 0xffc0) === 0xfe80 || (s[0] & 0xffc0) === 0xfec0) {
    return "forbidden";
  }
  if ((s[0] & 0xfe00) === 0xfc00) return "forbidden";
  const isAllZero = s.every((part) => part === 0);
  const isLoopback =
    s[0] === 0 &&
    s[1] === 0 &&
    s[2] === 0 &&
    s[3] === 0 &&
    s[4] === 0 &&
    s[5] === 0 &&
    s[6] === 0 &&
    s[7] === 1;
  if (isAllZero || isLoopback) return "loopback";
  const embedded = extractEmbeddedIpv4(s);
  if (embedded) return classifyIpv4(embedded);
  return "public";
}

function isPublicIpv4ForWildcard(
  v4: [number, number, number, number],
): boolean {
  const [a, b, c] = v4;
  // RFC 6890 特殊保留/非公网单播段全部拒绝
  if (a === 0 || a === 10 || a === 127 || a >= 224) return false;
  if (a === 100 && b >= 64 && b <= 127) return false;
  if (a === 169 && b === 254) return false;
  if (a === 172 && b >= 16 && b <= 31) return false;
  if (a === 192 && b === 0 && (c === 0 || c === 2)) return false;
  if (a === 192 && b === 88 && c === 99) return false;
  if (a === 192 && b === 168) return false;
  if (a === 198 && (b === 18 || b === 19)) return false;
  if (a === 198 && b === 51 && c === 100) return false;
  if (a === 203 && b === 0 && c === 113) return false;
  return true;
}

const STRICT_DOTTED_IPV4_RE =
  /^(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d{0,2})$/;
const STRICT_DASHED_IPV4_RE =
  /^(?:0|[1-9]\d{0,2})-(?:0|[1-9]\d{0,2})-(?:0|[1-9]\d{0,2})-(?:0|[1-9]\d{0,2})$/;

function parseStrictDecimalIpv4(
  raw: string,
  sep: "." | "-",
): [number, number, number, number] | null {
  const re = sep === "." ? STRICT_DOTTED_IPV4_RE : STRICT_DASHED_IPV4_RE;
  if (!re.test(raw)) return null;
  const parts = raw.split(sep).map((p) => Number.parseInt(p, 10));
  if (parts.some((n) => n < 0 || n > 255)) return null;
  return [parts[0], parts[1], parts[2], parts[3]];
}

function extractWildcardDnsIpv4(
  prefix: string,
): [number, number, number, number] | null {
  const labels = prefix.split(".");
  if (labels.some((l) => !l)) return null;
  // 统一 < 4 与 >= 4 段通配符 DNS：仅允许严格十进制四段（点分/连字符）或完整 8 位十六进制，严禁前导零/八进制/缩写/单整数。
  if (labels.length >= 4) {
    const dotted = parseStrictDecimalIpv4(labels.slice(-4).join("."), ".");
    if (dotted) return dotted;
  }
  const tail = labels[labels.length - 1] ?? "";
  const dashed = parseStrictDecimalIpv4(tail, "-");
  if (dashed) return dashed;
  if (/^[0-9a-f]{8}$/.test(tail)) {
    const n = Number.parseInt(tail, 16);
    return [(n >>> 24) & 0xff, (n >>> 16) & 0xff, (n >>> 8) & 0xff, n & 0xff];
  }
  return null;
}

export function classifyHost(rawHost: string): HostClass {
  const unbracketed =
    rawHost.startsWith("[") && rawHost.endsWith("]")
      ? rawHost.slice(1, -1)
      : rawHost;
  const noZone = unbracketed.split("%", 1)[0] ?? "";
  const bare = noZone.replace(/\.+$/, "").toLowerCase();
  if (!bare) return "forbidden";
  if (
    bare === "metadata.google.internal" ||
    bare.endsWith(".metadata.google.internal")
  ) {
    return "forbidden";
  }
  if (bare === "localhost" || bare.endsWith(".localhost")) return "loopback";
  const v6 = parseIpv6Hextets(bare);
  if (v6) return classifyIpv6(v6);
  const v4 = parseWhatwgIpv4(bare);
  if (v4) return classifyIpv4(v4);
  for (const alias of ["localtest.me", "lvh.me", "vcap.me"]) {
    if (bare === alias || bare.endsWith(`.${alias}`)) return "loopback";
  }
  for (const suffix of [".nip.io", ".sslip.io", ".xip.io"]) {
    if (bare.endsWith(suffix)) {
      const prefix = bare.slice(0, -suffix.length);
      const embedded = extractWildcardDnsIpv4(prefix);
      if (!embedded || !isPublicIpv4ForWildcard(embedded)) return "forbidden";
      return "public";
    }
  }
  return "public";
}
