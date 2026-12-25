//! 线性空间 Myers 行级最短编辑脚本算法（供 `line_diff` 生成紧凑多 hunk unified diff）。

use std::collections::HashMap;

const MAX_MYERS_D: usize = 1500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

#[derive(Clone, Copy, Debug)]
struct Snake {
    x_start: usize,
    y_start: usize,
    x_end: usize,
    y_end: usize,
}

pub(crate) fn compute_mid_ops(
    old_mid: &[&str],
    new_mid: &[&str],
    old_off: usize,
    new_off: usize,
    out: &mut Vec<EditOp>,
) {
    if old_mid.is_empty() {
        for j in 0..new_mid.len() {
            out.push(EditOp::Insert(new_off + j));
        }
        return;
    }
    if new_mid.is_empty() {
        for i in 0..old_mid.len() {
            out.push(EditOp::Delete(old_off + i));
        }
        return;
    }
    let mut intern: HashMap<&str, u32> = HashMap::with_capacity(old_mid.len() + new_mid.len());
    let mut next_id = 0u32;
    let mut a_ids = Vec::with_capacity(old_mid.len());
    for &line in old_mid {
        let id = *intern.entry(line).or_insert_with(|| {
            let cur = next_id;
            next_id = next_id.saturating_add(1);
            cur
        });
        a_ids.push(id);
    }
    let mut b_ids = Vec::with_capacity(new_mid.len());
    for &line in new_mid {
        let id = *intern.entry(line).or_insert_with(|| {
            let cur = next_id;
            next_id = next_id.saturating_add(1);
            cur
        });
        b_ids.push(id);
    }
    myers_diff(&a_ids, &b_ids, old_off, new_off, out);
}

fn emit_replace(n: usize, m: usize, a_off: usize, b_off: usize, out: &mut Vec<EditOp>) {
    for i in 0..n {
        out.push(EditOp::Delete(a_off + i));
    }
    for j in 0..m {
        out.push(EditOp::Insert(b_off + j));
    }
}

pub(crate) fn myers_diff(a: &[u32], b: &[u32], a_off: usize, b_off: usize, out: &mut Vec<EditOp>) {
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        out.push(EditOp::Equal(a_off + prefix, b_off + prefix));
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < a.len()
        && suffix + prefix < b.len()
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    let a_mid_off = a_off + prefix;
    let b_mid_off = b_off + prefix;
    let n = a_mid.len();
    let m = b_mid.len();

    if n == 0 {
        for j in 0..m {
            out.push(EditOp::Insert(b_mid_off + j));
        }
    } else if m == 0 {
        for i in 0..n {
            out.push(EditOp::Delete(a_mid_off + i));
        }
    } else if n == 1 && m == 1 {
        emit_replace(1, 1, a_mid_off, b_mid_off, out);
    } else if let Some(snake) = find_middle_snake(a_mid, b_mid)
        && (snake.x_start < n || snake.y_start < m)
        && (snake.x_end > 0 || snake.y_end > 0)
    {
        myers_diff(
            &a_mid[..snake.x_start],
            &b_mid[..snake.y_start],
            a_mid_off,
            b_mid_off,
            out,
        );
        for k in 0..snake.x_end.saturating_sub(snake.x_start) {
            out.push(EditOp::Equal(
                a_mid_off + snake.x_start + k,
                b_mid_off + snake.y_start + k,
            ));
        }
        myers_diff(
            &a_mid[snake.x_end..],
            &b_mid[snake.y_end..],
            a_mid_off + snake.x_end,
            b_mid_off + snake.y_end,
            out,
        );
    } else {
        emit_replace(n, m, a_mid_off, b_mid_off, out);
    }

    for k in 0..suffix {
        out.push(EditOp::Equal(
            a_off + a.len() - suffix + k,
            b_off + b.len() - suffix + k,
        ));
    }
}

fn step_diagonal(
    v: &[isize],
    off: isize,
    d: isize,
    k: isize,
    n: usize,
    m: usize,
) -> Option<(usize, usize)> {
    let ni = n as isize;
    let mi = m as isize;
    let right = if k > -d {
        let prev = v[(k - 1 + off) as usize];
        let x = prev + 1;
        let y = x - k;
        (prev >= 0 && x <= ni && y >= 0 && y <= mi).then_some((x as usize, y as usize))
    } else {
        None
    };
    let down = if k < d {
        let prev = v[(k + 1 + off) as usize];
        let x = prev;
        let y = x - k;
        (prev >= 0 && x <= ni && y >= 0 && y <= mi).then_some((x as usize, y as usize))
    } else {
        None
    };
    match (right, down) {
        (Some(r), Some(dn)) => Some(if r.0 > dn.0 { r } else { dn }),
        (Some(r), None) => Some(r),
        (None, Some(dn)) => Some(dn),
        (None, None) => None,
    }
}

fn find_middle_snake(a: &[u32], b: &[u32]) -> Option<Snake> {
    let n = a.len();
    let m = b.len();
    let delta = (n as isize) - (m as isize);
    let odd = (delta & 1) != 0;
    let limit_d = (n + m).div_ceil(2).min(MAX_MYERS_D);
    let off = (limit_d + 1) as isize;
    let size = 2 * limit_d + 3;
    let mut vf = vec![-1isize; size];
    let mut vb = vec![-1isize; size];
    vf[off as usize] = 0;
    vb[off as usize] = 0;

    for d in 1..=(limit_d as isize) {
        let mut kf = -d;
        while kf <= d {
            if let Some((x_start, y_start)) = step_diagonal(&vf, off, d, kf, n, m) {
                let mut x = x_start;
                let mut y = y_start;
                while x < n && y < m && a[x] == b[y] {
                    x += 1;
                    y += 1;
                }
                vf[(kf + off) as usize] = x as isize;
                if odd {
                    let kb = delta - kf;
                    if kb >= -(d - 1) && kb <= (d - 1) {
                        let rx = vb[(kb + off) as usize];
                        if rx >= 0 && (x as isize) + rx >= n as isize {
                            return Some(Snake {
                                x_start,
                                y_start,
                                x_end: x,
                                y_end: y,
                            });
                        }
                    }
                }
            } else {
                vf[(kf + off) as usize] = -1;
            }
            kf += 2;
        }

        let mut kb = -d;
        while kb <= d {
            if let Some((rx_start, ry_start)) = step_diagonal(&vb, off, d, kb, n, m) {
                let mut rx = rx_start;
                let mut ry = ry_start;
                while rx < n && ry < m && a[n - 1 - rx] == b[m - 1 - ry] {
                    rx += 1;
                    ry += 1;
                }
                vb[(kb + off) as usize] = rx as isize;
                if !odd {
                    let kf = delta - kb;
                    if kf >= -d && kf <= d {
                        let xf = vf[(kf + off) as usize];
                        if xf >= 0 && xf + (rx as isize) >= n as isize {
                            return Some(Snake {
                                x_start: n - rx,
                                y_start: m - ry,
                                x_end: n - rx_start,
                                y_end: m - ry_start,
                            });
                        }
                    }
                }
            } else {
                vb[(kb + off) as usize] = -1;
            }
            kb += 2;
        }
    }
    None
}
