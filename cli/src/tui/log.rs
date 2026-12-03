//! エージェントが何をしたかのログ。指示とツールの入力・結果を、押して開かなくても読めるよう最初から展開して出す
use std::{collections::VecDeque, fs};

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthChar;

/// エージェントごとに残す件数
const LIMIT: usize = 100;
/// 1件の詳細で出す行数。長い結果で他の件が押し出されないよう、これを超えた分は省く
const DETAIL_LINES: usize = 200;

struct Entry {
    time: String,
    text: String,
    /// フックが書いた詳細。1行目の見出しと重なる分は除いてある
    detail: Vec<String>,
}

#[derive(Default)]
pub struct Log {
    entries: VecDeque<Entry>,
}

impl Log {
    /// フックの報告を残す。file はフックが詳細を書いたファイル
    pub fn record(&mut self, state: &str, time: &str, file: &str, summary: &str) {
        let text = match state {
            "working" if !summary.is_empty() => summary.to_owned(),
            "blocked" => format!("● {summary}"),
            "stop" => "✓ done".to_owned(),
            _ => return,
        };
        let detail = if file.is_empty() {
            String::new()
        } else {
            fs::read_to_string(file).unwrap_or_default()
        };
        if self.entries.len() == LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            time: time.to_owned(),
            detail: detail_lines(&detail, summary),
            text,
        });
    }

    /// width の幅で折り返した行。古いものが上
    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for entry in &self.entries {
            let style = match entry.text.chars().next() {
                // 指示は操作と見分けやすいよう太字にする
                Some('>') => Style::new().add_modifier(Modifier::BOLD),
                Some('●') => Style::new().fg(Color::Red),
                Some('✓') => Style::new().fg(Color::Green),
                _ => Style::new(),
            };
            let head = width.saturating_sub(entry.time.len() + 1);
            for (i, part) in wrap(&entry.text, head.max(1)).into_iter().enumerate() {
                let time = if i == 0 {
                    entry.time.clone()
                } else {
                    " ".repeat(entry.time.len())
                };
                lines.push(Line::from(vec![
                    Span::styled(time + " ", Modifier::DIM),
                    Span::styled(part, style),
                ]));
            }
            for line in &entry.detail {
                for part in wrap(line, width.saturating_sub(2).max(1)) {
                    lines.push(Line::styled(format!("  {part}"), Color::DarkGray));
                }
            }
        }
        lines
    }
}

/// 詳細のうち、見出しの1行と重なる先頭の行を除いた行。
/// ツールは「ツール名、空行、入力、結果」、指示は全文が書かれている
fn detail_lines(detail: &str, summary: &str) -> Vec<String> {
    let mut lines: Vec<&str> = detail.lines().collect();
    let summary = summary.trim_start_matches(['>', '●', ' ']);
    if lines
        .first()
        .is_some_and(|first| !first.is_empty() && summary.starts_with(first.trim()))
    {
        lines.remove(0);
    }
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let mut lines: Vec<String> = lines[start..]
        .iter()
        .map(|l| l.replace('\t', "    "))
        .collect();
    if lines.len() > DETAIL_LINES {
        let more = lines.len() - DETAIL_LINES;
        lines.truncate(DETAIL_LINES);
        lines.push(format!("… {more} more lines"));
    }
    lines
}

/// 表示幅 width ごとに切る。全角文字は2桁として数える
fn wrap(s: &str, width: usize) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width && used > 0 {
            parts.push(String::new());
            used = 0;
        }
        parts.last_mut().unwrap().push(c);
        used += w;
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(log: &Log, width: usize) -> Vec<String> {
        log.lines(width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn ツールの入力と結果を見出しの下に展開する() {
        let dir = std::env::temp_dir().join(format!("flock-log-{}.txt", std::process::id()));
        fs::write(&dir, "Bash\n\n[command]\nls\n\n[result]\na.txt").unwrap();
        let mut log = Log::default();
        log.record("working", "12:03", dir.to_str().unwrap(), "Bash ls");
        log.record("stop", "12:04", "", "");
        let _ = fs::remove_file(&dir);
        assert_eq!(
            texts(&log, 40),
            [
                "12:03 Bash ls",
                "  [command]",
                "  ls",
                "  ",
                "  [result]",
                "  a.txt",
                "12:04 ✓ done"
            ]
        );
    }

    #[test]
    fn 全角文字は2桁として折り返す() {
        assert_eq!(wrap("あいうab", 5), ["あい", "うab"]);
        assert_eq!(wrap("", 5), [""]);
    }

    #[test]
    fn 指示は全文から見出しの1行目を除く() {
        assert_eq!(detail_lines("直して\n2行目", "> 直して"), ["2行目"]);
    }
}
