//! エージェントのフォルダで何が変わったか。git diff HEAD と、まだ追跡していないファイルを出す
use std::{
    path::Path,
    process::{Command, Stdio},
};

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style, Stylize},
    text::Line,
    widgets::{Block, Clear, Paragraph},
    Frame,
};

use super::input::{self, Key};
use crate::Result;

/// 読み込む行数の上限。大きな生成物の差分で重くならないよう、これを超えた分は省く
const LIMIT: usize = 20_000;
const HINT: &str = "j/k scroll · Space/b page · r reload · Esc close";

/// cwd の変更を1行ずつ。変更がなければ空
pub fn load(cwd: &Path) -> Result<Vec<String>> {
    // diff はリポジトリ全体を出すので、追跡していないファイルも全体から拾えるよう一番上で動かす
    let top = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let cwd = Path::new(top.trim());
    // まだコミットがないリポジトリには HEAD がないので、空のツリーとの差分を出す
    let base = match git(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Ok(_) => "HEAD".to_owned(),
        Err(_) => git(cwd, &["hash-object", "-t", "tree", "/dev/null"])?
            .trim()
            .to_owned(),
    };
    let diff = git(cwd, &["diff", &base, "--no-color", "--no-ext-diff"])?;
    let untracked = git(cwd, &["ls-files", "--others", "--exclude-standard"])?;
    let mut lines: Vec<String> = diff.lines().map(|l| l.replace('\t', "    ")).collect();
    if !untracked.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push("Untracked files:".to_owned());
        lines.extend(untracked.lines().map(|path| format!("    {path}")));
    }
    if lines.len() > LIMIT {
        let more = lines.len() - LIMIT;
        lines.truncate(LIMIT);
        lines.push(format!("… {more} more lines"));
    }
    Ok(lines)
}

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        // 日本語のファイル名を \346… のような形にしない
        .args(["-c", "core.quotePath=false"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        // 失敗の前に経過を出すことがあるので、最後の行を理由にする
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(stderr
            .trim()
            .lines()
            .last()
            .unwrap_or("git failed")
            .to_owned())
    }
}

pub enum Action {
    None,
    Close,
    Reload,
}

/// 右側に出す diff の画面
pub struct Diff {
    /// どのエージェントの diff か
    pub agent: u32,
    /// 読み込み中は None
    lines: Option<Result<Vec<String>>>,
    /// 一番上に出している行
    top: usize,
    /// 最後に描いたときの、本文の高さ。ページ送りに使う
    height: usize,
}

impl Diff {
    pub fn new(agent: u32) -> Diff {
        Diff {
            agent,
            lines: None,
            top: 0,
            height: 1,
        }
    }

    pub fn loaded(&mut self, lines: Result<Vec<String>>) {
        let len = lines.as_ref().map_or(0, Vec::len);
        self.lines = Some(lines);
        // 読み直しても見ていた位置を保つ
        self.top = self.top.min(len.saturating_sub(self.height));
    }

    pub fn scroll(&mut self, step: isize) {
        let len = match &self.lines {
            Some(Ok(lines)) => lines.len(),
            _ => 0,
        };
        let max = len.saturating_sub(self.height);
        self.top = (self.top as isize + step).clamp(0, max as isize) as usize;
    }

    pub fn keys(&mut self, mut bytes: &[u8]) -> Action {
        let page = self.height.max(1) as isize;
        let mut action = Action::None;
        loop {
            // 文字は入力欄に入れず、届いた順に1文字ずつキーとして読む
            let mut typed = String::new();
            let (key, rest) = input::edit_line(&mut typed, bytes);
            for c in typed.chars() {
                match c {
                    'j' => self.scroll(1),
                    'k' => self.scroll(-1),
                    ' ' | 'f' => self.scroll(page),
                    'b' => self.scroll(-page),
                    'g' => self.top = 0,
                    'G' => self.scroll(isize::MAX / 2),
                    'r' => action = Action::Reload,
                    'q' => return Action::Close,
                    _ => {}
                }
            }
            match key {
                None => return action,
                Some(Key::Up) => self.scroll(-1),
                Some(Key::Down) => self.scroll(1),
                Some(Key::Cancel) => return Action::Close,
                Some(Key::Enter) => {}
            }
            bytes = rest;
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, name: &str) {
        frame.render_widget(Clear, area);
        let block = Block::bordered()
            .title(format!(" Diff: {name} ").bold())
            .border_style(Color::Yellow);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 2 {
            return;
        }
        let body = Rect::new(inner.x, inner.y, inner.width, inner.height - 1);
        self.height = body.height as usize;
        let hint = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
        frame.render_widget(Paragraph::new(format!(" {HINT}").dim()), hint);
        let lines = match &self.lines {
            None => return frame.render_widget(Paragraph::new(" Loading…".dim()), body),
            Some(Err(e)) => {
                return frame.render_widget(Paragraph::new(format!(" {e}").red()), body)
            }
            Some(Ok(lines)) if lines.is_empty() => {
                return frame.render_widget(Paragraph::new(" No changes".dim()), body)
            }
            Some(Ok(lines)) => lines,
        };
        let shown: Vec<Line> = lines
            .iter()
            .skip(self.top)
            .take(body.height as usize)
            .map(|l| Line::styled(l.as_str(), style(l)))
            .collect();
        frame.render_widget(Paragraph::new(shown), body);
    }
}

/// 追加は緑、削除は赤、まとまりの見出しは水色、ファイルの見出しは太字
fn style(line: &str) -> Style {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
        Style::new().add_modifier(Modifier::BOLD)
    } else if line.starts_with('+') {
        Style::new().fg(Color::Green)
    } else if line.starts_with('-') {
        Style::new().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::new().fg(Color::Cyan)
    } else if line == "Untracked files:" {
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn 変更と追跡していないファイルを出す() {
        let repo = std::env::temp_dir().join(format!("flock-diff-{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        assert_eq!(load(&repo).unwrap(), Vec::<String>::new());
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "a.txt"]).unwrap();
        // コミットがなくても読める
        assert!(load(&repo).unwrap().iter().any(|l| l == "+a"));
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "a",
            ],
        )
        .unwrap();
        fs::write(repo.join("a.txt"), "b\n").unwrap();
        fs::write(repo.join("新規.txt"), "").unwrap();
        fs::create_dir(repo.join("sub")).unwrap();
        // サブフォルダから読んでも、リポジトリ全体の変更を出す
        let lines = load(&repo.join("sub")).unwrap();
        let _ = fs::remove_dir_all(&repo);
        assert!(lines.contains(&"-a".to_owned()) && lines.contains(&"+b".to_owned()));
        assert_eq!(
            lines[lines.len() - 2..],
            ["Untracked files:", "    新規.txt"]
        );
    }

    #[test]
    fn リポジトリの外では読めないと伝える() {
        assert!(load(Path::new("/"))
            .unwrap_err()
            .contains("not a git repository"));
    }

    #[test]
    fn 送りすぎないところで止まる() {
        let mut diff = Diff::new(1);
        diff.height = 3;
        diff.loaded(Ok((0..10).map(|i| i.to_string()).collect()));
        diff.keys(b"G");
        assert_eq!(diff.top, 7);
        diff.keys(b"kk\x1b[A");
        assert_eq!(diff.top, 4);
        diff.keys(b"g");
        assert_eq!(diff.top, 0);
        assert!(matches!(diff.keys(b"\x1b"), Action::Close));
    }
}
