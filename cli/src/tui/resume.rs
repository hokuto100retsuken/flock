//! 過去の会話を選び、その続きからエージェントを起動する画面。入力した文字で絞り込み、上下で選ぶ
use std::path::PathBuf;

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
    Frame,
};

use super::{agents::Kind, input};
use crate::{history, hook::Local};

/// 一覧でフォルダ名に取る幅
const FOLDER_WIDTH: usize = 14;
/// エージェントの名前にする、会話のタイトルの文字数
const NAME_CHARS: usize = 20;
const HINT: &str = "type to filter · ↑↓ move · Enter resume · Esc close";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub kind: Kind,
    /// フックが報告するのと同じ形の会話の ID。Antigravity CLI のものには `agy:` が付く
    pub session: String,
    /// 最後に更新した日時（MM/DD HH:MM）
    updated: String,
    pub cwd: PathBuf,
    title: String,
}

impl Conversation {
    fn from(entry: history::Entry) -> Option<Conversation> {
        let (kind, session) = match entry.agent {
            "claude" => (Kind::Claude, entry.id),
            "agy" => (Kind::Antigravity, format!("agy:{}", entry.id)),
            _ => return None,
        };
        Some(Conversation {
            kind,
            session,
            updated: Local::at(entry.updated as libc::time_t).date_clock(),
            cwd: PathBuf::from(entry.cwd),
            // エージェントの名前になり、タブ区切りで書き出すので1行にする
            title: entry.title.replace(['\t', '\n', '\r'], " "),
        })
    }

    fn folder(&self) -> String {
        self.cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.cwd.display().to_string())
    }

    /// 一覧に出すエージェントの名前。タイトルがなければフォルダ名
    pub fn name(&self) -> String {
        match self.title.trim() {
            "" => self.folder(),
            title => title.chars().take(NAME_CHARS).collect(),
        }
    }
}

/// 最近の会話を読む。ファイルを読むので、デーモンの描画を止めないよう別のスレッドから呼ぶ
pub fn load() -> Vec<Conversation> {
    history::recent()
        .into_iter()
        .filter_map(Conversation::from)
        .collect()
}

pub enum Action {
    None,
    Close,
    Open(Conversation),
}

#[derive(Default)]
pub struct Resume {
    /// 読み込み中は None
    conversations: Option<Vec<Conversation>>,
    query: String,
    /// 絞り込んだ一覧の中での位置
    selected: usize,
}

impl Resume {
    pub fn loaded(&mut self, conversations: Vec<Conversation>) {
        self.conversations = Some(conversations);
        self.selected = 0;
    }

    fn filtered(&self) -> Vec<&Conversation> {
        let query = self.query.to_lowercase();
        self.conversations
            .iter()
            .flatten()
            .filter(|c| {
                c.title.to_lowercase().contains(&query)
                    || c.folder().to_lowercase().contains(&query)
            })
            .collect()
    }

    fn move_by(&mut self, step: isize) {
        let last = self.filtered().len().saturating_sub(1) as isize;
        self.selected = (self.selected as isize + step).clamp(0, last) as usize;
    }

    /// 速く打つと複数のキーが一度に届くので、先頭から1つずつ読む
    pub fn keys(&mut self, mut bytes: &[u8]) -> Action {
        while !bytes.is_empty() {
            let len = match bytes {
                [0x1b, b'[' | b'O', b'A', ..] => {
                    self.move_by(-1);
                    3
                }
                [0x1b, b'[' | b'O', b'B', ..] => {
                    self.move_by(1);
                    3
                }
                // 矢印以外のキーの並びは読み飛ばす
                [0x1b, b'[' | b'O', ..] => input::escape_len(bytes),
                [0x1b, ..] | [0x03, ..] => return Action::Close,
                [b'\r' | b'\n', ..] => {
                    return match self.filtered().get(self.selected) {
                        Some(c) => Action::Open((*c).clone()),
                        None => Action::None,
                    }
                }
                [0x7f | 0x08, ..] => {
                    self.query.pop();
                    self.selected = 0;
                    1
                }
                [b, ..] if *b < 0x20 => 1,
                _ => {
                    let len = utf8_len(bytes[0]).min(bytes.len());
                    if let Ok(s) = std::str::from_utf8(&bytes[..len]) {
                        self.query.push_str(s);
                        self.selected = 0;
                    }
                    len
                }
            };
            bytes = &bytes[len..];
        }
        Action::None
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);
        let block = Block::bordered()
            .title(" Resume ".bold())
            .border_style(Color::Green);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 {
            return;
        }
        let row = |i: u16| Rect::new(inner.x, inner.y + i, inner.width, 1);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(" > "),
                Span::raw(self.query.as_str()),
                Span::styled("▏", Modifier::DIM),
            ])),
            row(0),
        );
        frame.render_widget(
            Paragraph::new(format!(" {HINT}").dim()),
            row(inner.height - 1),
        );
        let room = inner.height as usize - 3;
        let filtered = self.filtered();
        let message = match &self.conversations {
            None => Some(" Loading…"),
            Some(_) if filtered.is_empty() => Some(" No conversations"),
            Some(_) => None,
        };
        if let Some(message) = message {
            frame.render_widget(Paragraph::new(message.dim()), row(2));
            return;
        }
        let skip = (self.selected + 1).saturating_sub(room);
        for (i, c) in filtered.iter().enumerate().skip(skip).take(room) {
            let folder: String = c.folder().chars().take(FOLDER_WIDTH).collect();
            let line = Line::from(vec![
                Span::styled(format!(" {} ", c.updated), Modifier::DIM),
                Span::styled(format!("{folder:<FOLDER_WIDTH$} "), Color::Cyan),
                Span::raw(c.title.as_str()),
            ]);
            let style = if i == self.selected {
                Style::new().bg(Color::Blue)
            } else {
                Style::new()
            };
            frame.render_widget(
                Paragraph::new(line).style(style),
                row(2 + (i - skip) as u16),
            );
        }
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0xf0.. => 4,
        0xe0.. => 3,
        0xc0.. => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation(kind: Kind, session: &str, cwd: &str, title: &str) -> Conversation {
        Conversation {
            kind,
            session: session.into(),
            updated: "11/13 10:00".into(),
            cwd: cwd.into(),
            title: title.into(),
        }
    }

    fn resume() -> Resume {
        let mut r = Resume::default();
        r.loaded(vec![
            conversation(Kind::Claude, "c1", "/src/flock", "ログイン画面を直す"),
            conversation(Kind::Antigravity, "agy:a1", "/src/Shop", "在庫の集計"),
            conversation(Kind::Claude, "c2", "/src/blog", "README を書く"),
        ]);
        r
    }

    fn sessions(r: &Resume) -> Vec<&str> {
        r.filtered().iter().map(|c| c.session.as_str()).collect()
    }

    #[test]
    fn タイトルとフォルダ名を大文字小文字を区別せず絞り込む() {
        let mut r = resume();
        r.keys(b"sH");
        assert_eq!(sessions(&r), ["agy:a1"]);
        r.keys(b"\x7f\x7f");
        r.keys("ログ".as_bytes());
        assert_eq!(sessions(&r), ["c1"]);
    }

    #[test]
    fn 貼り付けや矢印以外のキーの並びは文字として入れない() {
        let mut r = resume();
        r.keys(b"\x1b[200~read\x1b[201~\x1b[3~\x1b[1;5C");
        assert_eq!(r.query, "read");
    }

    #[test]
    fn 上下で選んでenterで開く() {
        let mut r = resume();
        let Action::Open(c) = r.keys(b"\x1b[B\x1b[B\x1b[B\r") else {
            panic!("not opened");
        };
        assert_eq!(c.session, "c2");
        assert!(matches!(r.keys(b"\x1b"), Action::Close));
    }

    #[test]
    fn 履歴のagyの会話にはフックと同じ印を付ける() {
        let entry = history::Entry {
            agent: "agy",
            id: "a1".into(),
            updated: 0,
            cwd: "/src/Shop".into(),
            title: String::new(),
        };
        let c = Conversation::from(entry).unwrap();
        assert_eq!((c.kind, c.session.as_str()), (Kind::Antigravity, "agy:a1"));
        assert_eq!(c.name(), "Shop");
    }
}
