//! 按行分段读取：磁盘文件与 Git 任一版本共用，占用内存与文件大小无关。

use mesh_protocol::FileLines;
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_LINES: usize = 1000;
/// JSON 编码后仍适合移动端原生桥的单次载荷。
const MAX_BYTES: usize = 256 * 1024;

/// 逐块喂入内容，只留下从 `start` 起的一段，同时数出总行数。
struct LineWindow {
    start: u64,
    line: u64,
    size: u64,
    open: bool,
    out: Vec<Vec<u8>>,
    bytes: usize,
    full: bool,
    clipped: bool,
}

impl LineWindow {
    fn new(start: u64) -> Self {
        Self {
            start: start.max(1),
            line: 1,
            size: 0,
            open: false,
            out: Vec::new(),
            bytes: 0,
            full: false,
            clipped: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.size += chunk.len() as u64;
        for piece in chunk.split_inclusive(|&b| b == b'\n') {
            let text = piece.strip_suffix(b"\n").unwrap_or(piece);
            if self.line >= self.start && !self.full {
                self.keep(text);
            }
            self.open = text.len() == piece.len();
            if !self.open {
                self.line += 1;
                self.full |= self.out.len() >= MAX_LINES;
            }
        }
    }

    fn keep(&mut self, text: &[u8]) {
        if !self.open {
            self.out.push(Vec::new());
        }
        let room = MAX_BYTES.saturating_sub(self.bytes);
        if text.len() > room && self.out.len() > 1 {
            // 放不下的一行整行留给下一段。
            self.out.pop();
            self.full = true;
            return;
        }
        // 单独一行就超过上限时只保留开头，末尾用「…」标明，后面的行仍能继续读。
        let take = text.len().min(room);
        if let Some(last) = self.out.last_mut() {
            last.extend_from_slice(&text[..take]);
            self.bytes += take;
            if take < text.len() && !self.clipped {
                self.clipped = true;
                let whole = last.len() - last.utf8_chunks().last().map_or(0, |c| c.invalid().len());
                last.truncate(whole);
                last.extend_from_slice("…".as_bytes());
            }
        }
    }

    fn finish(self) -> FileLines {
        FileLines {
            start: self.start,
            total: self.line - 1 + u64::from(self.open),
            size: self.size,
            clipped: self.clipped,
            lines: self
                .out
                .iter()
                .map(|raw| {
                    String::from_utf8_lossy(raw.strip_suffix(b"\r").unwrap_or(raw)).into_owned()
                })
                .collect(),
        }
    }
}

pub(super) async fn read_lines(
    mut reader: impl AsyncRead + Unpin,
    start: u64,
) -> std::io::Result<FileLines> {
    let mut window = LineWindow::new(start);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(window.finish());
        }
        window.feed(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pages_cover_the_whole_file_in_bounded_steps() {
        let long = "长".repeat(MAX_BYTES);
        let mut source: Vec<String> = (1..=2500).map(|i| format!("第 {i} 行")).collect();
        source[1200] = long.clone();
        source[1201] = String::new();
        for (text, total) in [
            (source.join("\r\n"), 2500),
            (source.join("\n") + "\n", 2500),
        ] {
            let mut got = Vec::new();
            while got.len() < total {
                let page = read_lines(text.as_bytes(), got.len() as u64 + 1)
                    .await
                    .unwrap();
                assert_eq!(page.total, total as u64);
                assert_eq!(page.size, text.len() as u64);
                assert_eq!(page.clipped, got.len() == 1200);
                assert!(!page.lines.is_empty() && page.lines.len() <= MAX_LINES);
                assert!(page.lines.iter().map(String::len).sum::<usize>() <= MAX_BYTES + 3);
                got.extend(page.lines);
            }
            let clipped = got[1200].strip_suffix('…').unwrap();
            assert!(!clipped.is_empty() && long.starts_with(clipped));
            got[1200].clone_from(&long);
            assert_eq!(got, source);
        }
        let empty = read_lines(&b""[..], 1).await.unwrap();
        assert_eq!((empty.total, empty.lines.len()), (0, 0));
    }
}
