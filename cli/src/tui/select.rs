//! 右の画面をドラッグして選んだ文字。離したらクライアントの端末のクリップボードへ送る
use ratatui::{buffer::Buffer, layout::Position, style::Modifier};
use unicode_width::UnicodeWidthStr;

/// 選んでいる範囲。位置は右の画面の中での (列, 行)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub end: (u16, u16),
    /// 押してから動かしたか。動かさずに離したらクリックとしてエージェントへ渡す
    pub dragged: bool,
}

impl Selection {
    pub fn new(at: (u16, u16)) -> Selection {
        Selection {
            anchor: at,
            end: at,
            dragged: false,
        }
    }

    pub fn extend(&mut self, to: (u16, u16)) {
        if to != self.end {
            self.end = to;
            self.dragged = true;
        }
    }

    /// 読む順に並べた始まりと終わり
    fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let key = |(col, row): (u16, u16)| (row, col);
        if key(self.anchor) <= key(self.end) {
            (self.anchor, self.end)
        } else {
            (self.end, self.anchor)
        }
    }

    fn contains(&self, col: u16, row: u16) -> bool {
        let ((c1, r1), (c2, r2)) = self.ordered();
        (r1..=r2).contains(&row) && !(row == r1 && col < c1) && !(row == r2 && col > c2)
    }

    /// 選んだ範囲を反転して見せる。buf の左上が右の画面の左上
    pub fn highlight(&self, buf: &mut Buffer) {
        let area = buf.area;
        for row in 0..area.height {
            for col in 0..area.width {
                if self.contains(col, row) {
                    let cell = &mut buf[Position::new(area.x + col, area.y + row)];
                    cell.modifier ^= Modifier::REVERSED;
                }
            }
        }
    }

    /// 選んだ文字。行末の空白は除き、行の間は改行でつなぐ
    pub fn text(&self, buf: &Buffer) -> String {
        let area = buf.area;
        let ((c1, r1), (c2, r2)) = self.ordered();
        let mut lines = Vec::new();
        for row in r1..=r2.min(area.height.saturating_sub(1)) {
            let from = if row == r1 { c1 } else { 0 };
            let to = if row == r2 {
                c2
            } else {
                area.width.saturating_sub(1)
            };
            let mut line = String::new();
            let mut col = from;
            while col <= to && col < area.width {
                let symbol = buf[Position::new(area.x + col, area.y + row)].symbol();
                line.push_str(symbol);
                // 全角文字の2マス目は空白で埋めてあるので飛ばす
                col += symbol.width().max(1) as u16;
            }
            lines.push(line.trim_end().to_owned());
        }
        lines.join("\n")
    }
}

/// text をクリップボードに入れるよう端末に頼む OSC 52
pub fn copy_sequence(text: &str) -> Vec<u8> {
    clipboard_sequence(&base64(text.as_bytes()))
}

/// base64 にした中身をクリップボードに入れる OSC 52
pub fn clipboard_sequence(encoded: &[u8]) -> Vec<u8> {
    let mut out = b"\x1b]52;c;".to_vec();
    out.extend_from_slice(encoded);
    out.push(0x07);
    out
}

fn base64(bytes: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize]);
            } else {
                out.push(b'=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn buffer(lines: &[&str]) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(40, 0, 10, lines.len() as u16));
        for (y, line) in lines.iter().enumerate() {
            buf.set_string(40, y as u16, line, ratatui::style::Style::new());
        }
        buf
    }

    #[test]
    fn 逆向きに選んでも読む順に_行末の空白を除いて取る() {
        let buf = buffer(&["abc  xyz", "日本語 ok", "end"]);
        let mut s = Selection::new((1, 2));
        s.extend((5, 0));
        assert!(s.dragged);
        assert_eq!(s.text(&buf), "xyz\n日本語 ok\nen");
    }

    #[test]
    fn 選んだ範囲だけ反転する() {
        let mut buf = buffer(&["abcd", "efgh"]);
        let mut s = Selection::new((2, 0));
        s.extend((0, 1));
        s.highlight(&mut buf);
        let reversed: Vec<bool> = [(41, 0), (42, 0), (49, 0), (40, 1), (41, 1)]
            .iter()
            .map(|&(x, y)| buf[(x, y)].modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(reversed, [false, true, true, true, false]);
    }

    #[test]
    fn クリップボードへの送り方() {
        assert_eq!(base64(b"ab"), b"YWI=");
        assert_eq!(base64("あ".as_bytes()), b"44GC");
        assert_eq!(copy_sequence("a"), b"\x1b]52;c;YQ==\x07");
    }
}
