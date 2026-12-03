//! エージェントの端末を持ち続け、つないできたクライアントに画面を送るデーモン。
//! 画面を映すクライアントは1つだけ。別のクライアントが Hello を送ってきたら、前のクライアントは切り離す
use std::{
    cell::RefCell,
    env, fs,
    io::{self, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{sync_channel, SyncSender},
    thread,
    time::{Duration, Instant},
};

use ratatui::{
    backend::CrosstermBackend,
    layout::{Position, Rect},
    Terminal, TerminalOptions, Viewport,
};

use super::{
    create_socket_dir,
    proto::{Reply, Request},
    socket_path,
    term::{self, Term},
};
use crate::Result;

pub enum Event {
    /// エージェントの出力
    Output(u32, Vec<u8>),
    /// エージェントの端末が閉じた
    Closed(u32),
    Attach(UnixStream),
    Request(u64, Request),
    /// クライアントとの接続が切れた
    Gone(u64),
}

struct Client {
    id: u64,
    stream: UnixStream,
    /// Hello を受けるまでは大きさが分からないので描かない
    screen: Option<Screen>,
}

/// クライアントの端末に描いている内容。ratatui が前回との差分だけを書き出す
struct Screen {
    terminal: Terminal<CrosstermBackend<Sink>>,
    /// terminal が書き出したバイト列。描いた後に取り出してクライアントへ送る
    written: Sink,
    /// クライアントの端末に最後に設定したモード。変わったときだけ送り直す
    modes: Option<Modes>,
}

/// ratatui の書き出し先。描いた後に中身を取り出せるよう共有する
#[derive(Clone, Default)]
struct Sink(Rc<RefCell<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// エージェントが端末に設定するモードのうち、キー入力の送られ方が変わるもの。
/// クライアントの端末にも同じように設定しないと、矢印キーや貼り付けが正しく届かない
#[derive(Clone, Copy, PartialEq)]
struct Modes {
    application_cursor: bool,
    application_keypad: bool,
    bracketed_paste: bool,
}

impl Modes {
    fn of(screen: &vt100::Screen) -> Modes {
        Modes {
            application_cursor: screen.application_cursor(),
            application_keypad: screen.application_keypad(),
            bracketed_paste: screen.bracketed_paste(),
        }
    }

    fn sequence(self) -> Vec<u8> {
        let mut s = Vec::new();
        s.extend_from_slice(if self.application_cursor {
            b"\x1b[?1h"
        } else {
            b"\x1b[?1l"
        });
        s.extend_from_slice(if self.application_keypad {
            b"\x1b="
        } else {
            b"\x1b>"
        });
        s.extend_from_slice(if self.bracketed_paste {
            b"\x1b[?2004h"
        } else {
            b"\x1b[?2004l"
        });
        s
    }
}

/// 列に溜められるイベントの数。エージェントの出力がこれを超えて溜まると、読むのを待たせる
const EVENTS: usize = 64;
/// 続けて届いたイベントをまとめて反映する時間。出力が途切れなくても、この間隔で画面を描く
const FRAME: Duration = Duration::from_millis(16);
/// クライアントへの書き込みを待つ時間。読まなくなったクライアントでデーモンが止まらないよう、超えたら切り離す
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

struct Daemon {
    events: SyncSender<Event>,
    /// 起動するエージェントのコマンド
    command: Vec<String>,
    terms: Vec<Term>,
    active: usize,
    next_term: u32,
    client: Option<Client>,
    /// つないできたが、まだ Hello を送ってきていない接続
    pending: Vec<(u64, UnixStream)>,
    next_client: u64,
    done: bool,
}

pub fn run() -> Result {
    let path = socket_path();
    create_socket_dir()?;
    if UnixStream::connect(&path).is_ok() {
        return Err("flock is already running".into());
    }
    // 前のデーモンが落ちて残ったソケット
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (events, received) = sync_channel(EVENTS);
    let accepted = events.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    if accepted.send(Event::Attach(stream)).is_err() {
                        return;
                    }
                }
                // ファイルを開きすぎているときなどは、空回りしないよう少し待つ
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    let mut daemon = Daemon::new(events, command());
    while let Ok(event) = received.recv() {
        daemon.handle(event);
        // 続けて届いたイベントはまとめて反映してから1回だけ描く。出力が途切れなくても FRAME ごとに描く
        let deadline = Instant::now() + FRAME;
        while Instant::now() < deadline {
            let Ok(event) = received.try_recv() else {
                break;
            };
            daemon.handle(event);
        }
        if daemon.done {
            break;
        }
        daemon.render();
    }
    let _ = fs::remove_file(&path);
    Ok(())
}

impl Daemon {
    fn new(events: SyncSender<Event>, command: Vec<String>) -> Daemon {
        Daemon {
            events,
            command,
            terms: Vec::new(),
            active: 0,
            next_term: 1,
            client: None,
            pending: Vec::new(),
            next_client: 1,
            done: false,
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Output(id, bytes) => {
                if let Some(term) = self.terms.iter_mut().find(|t| t.id == id) {
                    term.process(&bytes);
                }
            }
            Event::Closed(id) => self.close(id),
            Event::Attach(stream) => self.attach(stream),
            Event::Request(id, request) if self.client.as_ref().is_some_and(|c| c.id == id) => {
                self.request(request)
            }
            Event::Request(id, request @ Request::Hello { .. }) => {
                if self.promote(id) {
                    self.request(request);
                }
            }
            Event::Request(..) => {}
            Event::Gone(id) => {
                if self.client.as_ref().is_some_and(|c| c.id == id) {
                    self.client = None;
                }
                self.pending.retain(|(p, _)| *p != id);
            }
        }
    }

    /// つないだだけでは今のクライアントを切り離さない。起動の確認のためにつないだだけのこともあるので、
    /// Hello を受けてから切り替える
    fn attach(&mut self, stream: UnixStream) {
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let Ok(mut reader) = stream.try_clone() else {
            return;
        };
        let id = self.next_client;
        self.next_client += 1;
        let events = self.events.clone();
        thread::spawn(move || {
            while let Ok(request) = Request::read(&mut reader) {
                if events.send(Event::Request(id, request)).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::Gone(id));
        });
        self.pending.push((id, stream));
    }

    /// Hello を送ってきた接続を、画面を映すクライアントにする
    fn promote(&mut self, id: u64) -> bool {
        let Some(index) = self.pending.iter().position(|(p, _)| *p == id) else {
            return false;
        };
        let (id, stream) = self.pending.remove(index);
        self.detach();
        self.client = Some(Client {
            id,
            stream,
            screen: None,
        });
        true
    }

    fn detach(&mut self) {
        if let Some(mut client) = self.client.take() {
            let _ = Reply::Detached.write(&mut client.stream);
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    fn request(&mut self, request: Request) {
        match request {
            Request::Hello { rows, cols, cwd } => {
                if self.terms.is_empty() {
                    self.spawn(&cwd, rows, cols);
                }
                self.resize(rows, cols);
            }
            Request::Resize { rows, cols } => self.resize(rows, cols),
            Request::Input(bytes) => {
                if let Some(term) = self.terms.get_mut(self.active) {
                    term.write(&bytes);
                }
            }
        }
    }

    fn spawn(&mut self, cwd: &str, rows: u16, cols: u16) {
        let id = self.next_term;
        self.next_term += 1;
        match Term::spawn(
            id,
            &self.command,
            &PathBuf::from(cwd),
            rows,
            cols,
            self.events.clone(),
        ) {
            Ok(term) => {
                self.terms.push(term);
                self.active = self.terms.len() - 1;
            }
            Err(e) => {
                if let Some(mut client) = self.client.take() {
                    let _ = Reply::Error(e).write(&mut client.stream);
                }
                self.done = true;
            }
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        for term in &mut self.terms {
            term.resize(rows, cols);
        }
        let Some(client) = &mut self.client else {
            return;
        };
        // ratatui の clear と resize はデーモン自身の端末に問い合わせるので使わない。
        // 大きさが変わるたびに作り直し、端末を消してから全体を描き直す
        let options = TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, cols, rows)),
        };
        let written = Sink::default();
        written.0.borrow_mut().extend_from_slice(b"\x1b[0m\x1b[2J");
        client.screen = Terminal::with_options(CrosstermBackend::new(written.clone()), options)
            .ok()
            .map(|terminal| Screen {
                terminal,
                written,
                modes: None,
            });
    }

    fn close(&mut self, id: u32) {
        let Some(index) = self.terms.iter().position(|t| t.id == id) else {
            return;
        };
        let mut term = self.terms.remove(index);
        term.kill();
        if self.active >= self.terms.len() {
            self.active = self.terms.len().saturating_sub(1);
        }
        if self.terms.is_empty() {
            self.exit();
        }
    }

    fn exit(&mut self) {
        if let Some(mut client) = self.client.take() {
            let _ = Reply::Exited.write(&mut client.stream);
        }
        self.done = true;
    }

    fn render(&mut self) {
        let Some(client) = &mut self.client else {
            return;
        };
        let Some(screen) = &mut client.screen else {
            return;
        };
        let term = self.terms.get(self.active);
        let mut out = Vec::new();
        if let Some(term) = term {
            let modes = Modes::of(term.screen());
            if screen.modes != Some(modes) {
                out.extend(modes.sequence());
                screen.modes = Some(modes);
            }
        }
        let drawn = screen.terminal.draw(|frame| {
            let Some(term) = term else {
                return;
            };
            let area = frame.area();
            term::draw(term.screen(), area, frame.buffer_mut());
            let vt = term.screen();
            if !vt.hide_cursor() && vt.scrollback() == 0 {
                let (row, col) = vt.cursor_position();
                frame.set_cursor_position(Position::new(area.x + col, area.y + row));
            }
        });
        if drawn.is_err() {
            return;
        }
        out.append(&mut screen.written.0.borrow_mut());
        if out.is_empty() {
            return;
        }
        if Reply::Output(out).write(&mut client.stream).is_err() {
            // 読み取りスレッドがソケットの複製を持っているので、閉じないとクライアントに終わりが伝わらない
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
            self.client = None;
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for term in &mut self.terms {
            term.kill();
        }
    }
}

/// 起動するエージェント。FLOCK_COMMAND があればそれを空白で区切って使う（動作確認用）
fn command() -> Vec<String> {
    match env::var("FLOCK_COMMAND") {
        Ok(c) if !c.trim().is_empty() => c.split_whitespace().map(String::from).collect(),
        _ => vec!["claude".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> Request {
        Request::Hello {
            rows: 5,
            cols: 10,
            cwd: "/".into(),
        }
    }

    #[test]
    fn helloを送るまでは今のクライアントを切り離さない() {
        let (events, _received) = sync_channel(EVENTS);
        let mut daemon = Daemon::new(events, vec!["sleep".into(), "5".into()]);
        let (a, mut a_peer) = UnixStream::pair().unwrap();
        daemon.handle(Event::Attach(a));
        daemon.handle(Event::Request(1, hello()));
        let (b, _b_peer) = UnixStream::pair().unwrap();
        daemon.handle(Event::Attach(b));
        assert_eq!(daemon.client.as_ref().map(|c| c.id), Some(1));
        daemon.handle(Event::Request(2, hello()));
        assert_eq!(daemon.client.as_ref().map(|c| c.id), Some(2));
        assert_eq!(Reply::read(&mut a_peer).unwrap(), Reply::Detached);
    }
}
