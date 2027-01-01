use std::cmp::Ordering;

pub(super) fn parse_number_answer(raw: &str, integer: bool) -> Option<serde_json::Number> {
    let trimmed = raw.trim();
    if let Ok(v) = trimmed.parse::<i64>() {
        return Some(serde_json::Number::from(v));
    }
    if let Ok(v) = trimmed.parse::<u64>() {
        return Some(serde_json::Number::from(v));
    }
    if integer {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .and_then(serde_json::Number::from_f64)
}

/// 自然数字序比较（确保 `q1, q2, ..., q10` 而非 `q1, q10, q2`）。
pub(super) fn natural_key_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.as_bytes();
    let mut ib = b.as_bytes();
    while !ia.is_empty() && !ib.is_empty() {
        let da = ia[0].is_ascii_digit();
        let db = ib[0].is_ascii_digit();
        if da && db {
            let ea = ia
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(ia.len());
            let eb = ib
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(ib.len());
            let na = &ia[..ea];
            let nb = &ib[..eb];
            let sa = strip_leading_zeros(na);
            let sb = strip_leading_zeros(nb);
            let ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
            if ord != Ordering::Equal {
                return ord;
            }
            let len_ord = na.len().cmp(&nb.len());
            if len_ord != Ordering::Equal {
                return len_ord;
            }
            ia = &ia[ea..];
            ib = &ib[eb..];
        } else {
            let ord = ia[0].cmp(&ib[0]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia = &ia[1..];
            ib = &ib[1..];
        }
    }
    ia.len().cmp(&ib.len())
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let idx = bytes.iter().position(|&b| b != b'0').unwrap_or(bytes.len());
    &bytes[idx..]
}
