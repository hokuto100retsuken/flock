//! Claude が打ってもらうよう書いたコマンドを右の画面で探し、目立たせて [copy] を付ける。
//! 画面の文字は折り返しや字下げで元と変わるので、空白を除いた文字の並びで突き合わせる
use ratatui::{
    buffer::Buffer,
    layout::Position,
    style::{Color, Modifier, Style},
};

const LABEL: &str = "[copy]";
/// 探すコマンドの数。描くたびに探すので、古いものまでは探さない
const RECENT: usize = 20;

/// 画面で見つけたコマンド。行は右の画面の中での位置
#[derive(Debug, PartialEq)]
pub struct Found {
    pub top: u16,
    pub bottom: u16,
    /// [copy] を描く行
    pub label: u16,
    pub text: String,
}

/// [copy] を描く列。右端に寄せる
pub fn label_col(width: u16) -> u16 {
    width.saturating_sub(LABEL.len() as u16)
}

/// Claude Code が応答の先頭に付ける印
const BULLETS: [char; 2] = ['●', '⏺'];

/// blocks（新しいものから）を画面で探す。指示の欄や状態の行にも同じ文字が出るので、
/// コマンドだけが並んでいる行（応答の先頭の印は許す）に限り、一番下で見つかったものを使う
pub fn find<'a>(buf: &Buffer, blocks: impl Iterator<Item = &'a str>) -> Vec<Found> {
    let area = buf.area;
    let mut chars = Vec::new();
    let mut rows = Vec::new();
    for row in 0..area.height {
        for col in 0..area.width {
            let symbol = buf[Position::new(area.x + col, area.y + row)].symbol();
            for c in symbol.chars().filter(|c| !c.is_whitespace()) {
                chars.push(c);
                rows.push(row);
            }
        }
    }
    let mut found: Vec<Found> = Vec::new();
    for block in blocks.take(RECENT) {
        let target: Vec<char> = block.chars().filter(|c| !c.is_whitespace()).collect();
        if target.is_empty() || target.len() > chars.len() {
            continue;
        }
        let alone = |start: usize| {
            let end = start + target.len() - 1;
            let mut before = chars[..start]
                .iter()
                .zip(&rows[..start])
                .filter(|(_, r)| **r == rows[start])
                .map(|(c, _)| c);
            let after = rows[end + 1..].first() == Some(&rows[end]);
            let bare = match (before.next(), before.next()) {
                (None, _) => true,
                (Some(c), None) => BULLETS.contains(c),
                _ => false,
            };
            bare && !after
        };
        let Some(start) = (0..=chars.len() - target.len())
            .rev()
            .find(|&i| chars[i..i + target.len()] == target[..] && alone(i))
        else {
            continue;
        };
        let (top, bottom) = (rows[start], rows[start + target.len() - 1]);
        if found.iter().any(|f| f.top <= bottom && top <= f.bottom) {
            continue;
        }
        found.push(Found {
            top,
            bottom,
            label: label_row(buf, top, bottom),
            text: block.to_owned(),
        });
    }
    found
}

/// [copy] で文字を隠さないよう、右端が空いている行を選ぶ。
/// コマンドの行を上から見て、どれも埋まっていればすぐ上かすぐ下の行。どこも空いていなければ1行目
fn label_row(buf: &Buffer, top: u16, bottom: u16) -> u16 {
    let area = buf.area;
    let blank = |row: u16| {
        (label_col(area.width)..area.width)
            .all(|col| buf[Position::new(area.x + col, area.y + row)].symbol().trim().is_empty())
    };
    let around = [top.checked_sub(1), Some(bottom + 1).filter(|r| *r < area.height)];
    (top..=bottom)
        .chain(around.into_iter().flatten())
        .find(|row| blank(*row))
        .unwrap_or(top)
}

/// 見つけたコマンドの行に色を付け、1行目の右端に [copy] を描く。
/// flash の行から始まるコマンドは、押したことが分かるよう [copy] を白くする
pub fn mark(buf: &mut Buffer, found: &[Found], flash: Option<u16>) {
    let area = buf.area;
    for f in found {
        let flashed = flash == Some(f.top);
        for row in f.top..=f.bottom.min(area.height.saturating_sub(1)) {
            for col in 0..area.width {
                buf[Position::new(area.x + col, area.y + row)].set_bg(Color::Indexed(236));
            }
        }
        let style = Style::new()
            .fg(Color::Black)
            .bg(if flashed { Color::White } else { Color::Cyan })
            .add_modifier(Modifier::BOLD);
        buf.set_string(area.x + label_col(area.width), area.y + f.label, LABEL, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn screen(lines: &[&str]) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, lines.len() as u16));
        for (row, line) in lines.iter().enumerate() {
            buf.set_string(0, row as u16, line, Style::new());
        }
        buf
    }

    #[test]
    fn 折り返しや字下げがあってもコマンドだけの行を見つける() {
        let buf = screen(&[
            "> ls -la を書いて",
            "● ls -la",
            "  brew install fl",
            "  ock --cask",
            "> ls -la",
            "└ ls -la の表示",
        ]);
        let found = find(&buf, ["ls -la", "brew install flock --cask"].into_iter());
        assert_eq!(
            found,
            [
                Found { top: 1, bottom: 1, label: 1, text: "ls -la".into() },
                Found { top: 2, bottom: 3, label: 3, text: "brew install flock --cask".into() },
            ]
        );
    }

    #[test]
    fn 右端まで埋まった行には印を重ねない() {
        let full = "a".repeat(20);
        let buf = screen(&["", &full, &full]);
        assert_eq!(label_row(&buf, 1, 2), 0);
        let buf = screen(&[&full, &full, ""]);
        assert_eq!(label_row(&buf, 0, 1), 2);
        let buf = screen(&[&full]);
        assert_eq!(label_row(&buf, 0, 0), 0);
    }

    #[test]
    fn 見つけた行の右端に印を描く() {
        let mut buf = screen(&["● ls -la"]);
        let found = find(&buf, ["ls -la"].into_iter());
        mark(&mut buf, &found, None);
        let row: String = (0..20).map(|col| buf[(col, 0)].symbol().to_owned()).collect();
        assert_eq!(row, "● ls -la      [copy]");
        assert_eq!(buf[(3, 0)].bg, Color::Indexed(236));
        assert_eq!(buf[(14, 0)].bg, Color::Cyan);
        mark(&mut buf, &found, Some(0));
        assert_eq!(buf[(14, 0)].bg, Color::White);
        assert_eq!(buf[(3, 0)].bg, Color::Indexed(236));
    }
}
