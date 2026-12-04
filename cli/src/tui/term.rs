//! エージェント1体ぶんの端末。PTY で起動し、出力を vt100 で読んで画面を保つ
use std::{
    env,
    io::{Read, Write},
    num::NonZeroU16,
    path::Path,
    sync::mpsc::{sync_channel, SyncSender},
    thread,
    time::{Duration, Instant},
};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};

use super::daemon::Event;

/// 遡れる行数
const SCROLLBACK: usize = 10_000;
/// エージェントへの入力を溜めておける件数
const INPUTS: usize = 1024;

pub struct Term {
    pub id: u32,
    parser: vt100::Parser<Notes>,
    master: Box<dyn MasterPty + Send>,
    /// エージェントへの入力。読まないエージェントでデーモンが止まらないよう、書くのは別のスレッド
    input: SyncSender<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
}

impl Term {
    /// `command` を `cwd` で起動する。出力は読み取り用のスレッドから `events` へ送る
    pub fn spawn(
        id: u32,
        command: &[String],
        cwd: &Path,
        rows: u16,
        cols: u16,
        events: SyncSender<Event>,
    ) -> Result<Term, String> {
        let (rows, cols) = (rows.max(1), cols.max(1));
        // portable-pty の失敗の文言は PATH をまるごと含んで読みにくいので、見つからないときは先に短く伝える
        if !command[0].contains('/') && !in_path(&command[0]) {
            return Err(format!("{}: command not found", command[0]));
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("cannot open a terminal: {e}"))?;
        let mut builder = CommandBuilder::new(&command[0]);
        builder.args(&command[1..]);
        builder.cwd(cwd);
        builder.env("TERM", "xterm-256color");
        builder.env("COLORTERM", "truecolor");
        // どのエージェントからの報告かを見分ける番号と、報告の送り先。フックが使う
        builder.env("FLOCK_PANE_ID", id.to_string());
        if let Ok(socket) = std::path::absolute(super::socket_path()) {
            builder.env("FLOCK_SOCKET", socket);
        }
        let child = pair
            .slave
            .spawn_command(builder)
            .map_err(|e| format!("{}: {e}", command[0]))?;
        drop(pair.slave);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("cannot read the terminal: {e}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("cannot write to the terminal: {e}"))?;
        let (input, inputs) = sync_channel::<Vec<u8>>(INPUTS);
        thread::spawn(move || {
            for bytes in inputs {
                if writer
                    .write_all(&bytes)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    return;
                }
            }
        });
        // 列が詰まると読むのを待ち、エージェントの出力も止まる。出力の速さにデーモンが追いつけないときに
        // メモリを使い果たさないため
        thread::spawn(move || {
            let mut buf = [0; 64 * 1024];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if events.send(Event::Output(id, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::Closed(id));
        });
        Ok(Term {
            id,
            parser: vt100::Parser::new_with_callbacks(
                nonzero(rows),
                nonzero(cols),
                SCROLLBACK,
                Notes::default(),
            ),
            master: pair.master,
            input,
            child,
        })
    }

    /// 出力を画面に反映する。エージェントが端末に問い合わせていれば答える
    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
        let replies = std::mem::take(&mut self.parser.callbacks_mut().replies);
        if !replies.is_empty() {
            self.write(&replies);
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        // 読まないエージェントに送り続けてもメモリを使い果たさないよう、溜まりすぎた分は捨てる
        let _ = self.input.try_send(bytes.to_vec());
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(1), cols.max(1));
        if self.size() == (rows, cols) {
            return;
        }
        self.parser.set_size(nonzero(rows), nonzero(cols));
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (rows.get(), cols.get())
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// 遡って見ている行数
    pub fn scrolled(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// lines 行だけ遡る（負なら戻る）。遡れる分より先へは行かない
    pub fn scroll(&mut self, lines: isize) {
        let to = (self.scrolled() as isize + lines).max(0) as usize;
        self.parser.screen_mut().set_scrollback(to);
    }

    pub fn render(&mut self, area: Rect) -> Buffer {
        render(&mut self.parser, area)
    }

    /// エージェントがクリップボードに入れようとした中身。取り出したら空にする
    pub fn take_clipboard(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.parser.callbacks_mut().clipboard)
    }

    /// エージェントが付けたウィンドウのタイトル
    pub fn title(&self) -> &str {
        &self.parser.callbacks().title
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// 端末が閉じた後に、エージェントが正常に終わったか。閉じてもすぐには終わっていないことがあるので少し待つ。
    /// 待っても終わらなければ None
    pub fn wait_exit(&mut self) -> Option<bool> {
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status.success()),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => return None,
            }
        }
    }
}

fn in_path(name: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

#[derive(Default)]
struct Notes {
    /// エージェントから端末への問い合わせに返す答え。本物の端末の代わりに flock が答える
    replies: Vec<u8>,
    title: String,
    /// エージェントがクリップボードに入れようとした中身（base64 のまま）
    clipboard: Vec<Vec<u8>>,
}

impl vt100::Callbacks for Notes {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        self.clipboard.push(data.to_vec());
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            // 端末の状態
            (None, 'n', 5) => self.replies.extend_from_slice(b"\x1b[0n"),
            // カーソルの位置
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.replies
                    .extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            // 端末の種類。VT220 相当と答える
            (None, 'c', 0) => self.replies.extend_from_slice(b"\x1b[?62;22c"),
            _ => {}
        }
    }
}

/// 画面を area の大きさで描く。遡っている間も、エージェントの入力欄は今の内容のまま一番下に残す
fn render<C: vt100::Callbacks>(parser: &mut vt100::Parser<C>, area: Rect) -> Buffer {
    let mut buf = Buffer::empty(area);
    let offset = parser.screen().scrollback();
    if offset == 0 {
        draw(parser.screen(), 0, area, &mut buf);
        return buf;
    }
    parser.screen_mut().set_scrollback(0);
    let pin = input_box(parser.screen()).min(area.height);
    let rows = parser.screen().size().0.get();
    let bottom = Rect::new(area.x, area.bottom() - pin, area.width, pin);
    draw(parser.screen(), rows.saturating_sub(pin), bottom, &mut buf);
    parser.screen_mut().set_scrollback(offset);
    let top = Rect::new(area.x, area.y, area.width, area.height - pin);
    draw(parser.screen(), 0, top, &mut buf);
    // 遡っていることが分かるよう、右上に何行遡ったかを出す
    let mark = format!(" ↑{offset} ");
    let width = mark.chars().count() as u16;
    if width <= area.width {
        buf.set_string(
            area.right() - width,
            area.y,
            mark,
            Style::new().fg(Color::Black).bg(Color::Yellow),
        );
    }
    buf
}

/// Claude Code の入力欄（横線で挟まれた部分）から画面の下までの行数。入力欄がなければ 0。
/// 入力が長くて画面のほとんどを占めるときは、遡った内容が見えるよう 2/3 までにする
fn input_box(screen: &vt100::Screen) -> u16 {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let rules: Vec<u16> = screen
        .rows(0, cols)
        .enumerate()
        // /rename した会話では、上の線の途中に名前が入る
        .filter(|(_, line)| {
            let line = line.trim();
            line.starts_with('─')
                && line.ends_with('─')
                && line.chars().filter(|c| *c == '─').count() >= 10
        })
        .map(|(i, _)| i as u16)
        .collect();
    // 下から2本目が入力欄の上の線
    match rules.len() {
        0 | 1 => 0,
        n => (rows - rules[n - 2]).min(rows * 2 / 3),
    }
}

/// 画面の from 行目からを `area` に描く。画面より area が狭ければはみ出た分は描かない
pub fn draw(screen: &vt100::Screen, from: u16, area: Rect, buf: &mut Buffer) {
    for y in 0..area.height {
        for x in 0..area.width {
            let Some(cell) = screen.cell(from + y, x) else {
                continue;
            };
            let target = &mut buf[(area.x + x, area.y + y)];
            // 全角文字の2マス目は中身が空。ratatui は全角文字の次のマスを書き出さないので空白にしておけばよい
            let symbol = cell.contents();
            target.set_symbol(if symbol.is_empty() { " " } else { symbol });
            target.set_fg(color(cell.fgcolor()));
            target.set_bg(color(cell.bgcolor()));
            let mut modifier = Modifier::empty();
            for (on, m) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if on {
                    modifier |= m;
                }
            }
            target.modifier = modifier;
        }
    }
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser(rows: u16, cols: u16) -> vt100::Parser<Notes> {
        vt100::Parser::new_with_callbacks(nonzero(rows), nonzero(cols), 0, Notes::default())
    }

    #[test]
    fn 色と太字を引き継いで描く() {
        let mut p = parser(2, 4);
        p.process(b"\x1b[1;31mab\x1b[0m");
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        draw(p.screen(), 0, buf.area, &mut buf);
        let a = &buf[(0, 0)];
        assert_eq!(a.symbol(), "a");
        assert_eq!(a.fg, Color::Indexed(1));
        assert!(a.modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(2, 0)].symbol(), " ");
    }

    #[test]
    fn 全角文字の次の文字は2マス先に描く() {
        let mut p = parser(1, 4);
        p.process("あb".as_bytes());
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        draw(p.screen(), 0, buf.area, &mut buf);
        assert_eq!(buf[(0, 0)].symbol(), "あ");
        assert_eq!(buf[(2, 0)].symbol(), "b");
    }

    #[test]
    fn カーソル位置の問い合わせに答える() {
        let mut p = parser(5, 10);
        p.process(b"\x1b[3;4H\x1b[6n");
        assert_eq!(p.callbacks().replies, b"\x1b[3;4R");
    }

    #[test]
    fn 遡っている間も入力欄は今の内容のまま一番下に残す() {
        let mut p = vt100::Parser::new(nonzero(6), nonzero(16), 100);
        for i in 0..20 {
            p.process(format!("line{i}\r\n").as_bytes());
        }
        p.process("──────── name ──\r\n> hi\r\n────────────────\r\n? help".as_bytes());
        p.screen_mut().set_scrollback(5);
        let buf = render(&mut p, Rect::new(0, 0, 16, 6));
        let rows: Vec<String> = (0..6)
            .map(|y| (0..16).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        assert_eq!(rows[0].trim_end(), "line13       ↑5");
        assert_eq!(rows[1].trim_end(), "line14");
        assert_eq!(rows[2], "──────── name ──");
        assert_eq!(rows[3].trim_end(), "> hi");
        assert_eq!(rows[5].trim_end(), "? help");
    }

    #[test]
    fn エージェントが付けたタイトルを覚える() {
        let mut p = parser(1, 4);
        p.process("\x1b]0;✳ 直す\x07".as_bytes());
        assert_eq!(p.callbacks().title, "✳ 直す");
    }
}
