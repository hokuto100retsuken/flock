//! エージェントの端末を持ち続け、つないできたクライアントに画面を送るデーモン。
//! 画面を映すクライアントは1つだけ。別のクライアントが Hello を送ってきたら、前のクライアントは切り離す
use std::{
    cell::RefCell,
    env, fs,
    io::{self, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};

use ratatui::{
    backend::CrosstermBackend,
    layout::{Position, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Paragraph},
    Frame, Terminal, TerminalOptions, Viewport,
};

use super::{
    agents::{self, Kind, Saved, Status},
    copy,
    create_socket_dir,
    diff::{self, Diff},
    input::{self, Key, Mouse, Piece},
    log::Log,
    proto::{self, Reply, Request},
    repos::{self, Picker},
    resume::{self, Action, Conversation, Resume},
    saved_path,
    select::{self, Selection},
    socket_path,
    term::Term,
    worktree,
};
use crate::Result;
use unicode_width::UnicodeWidthChar;

pub enum Event {
    /// エージェントの出力
    Output(u32, Vec<u8>),
    /// エージェントの端末が閉じた
    Closed(u32),
    Attach(UnixStream),
    Request(u64, Request),
    /// クライアントとの接続が切れた
    Gone(u64),
    /// Resume で選ぶ、最近の会話を読み終えた
    History(Vec<Conversation>),
    /// diff を読み終えた。どのエージェントのものか
    Diff(u32, Result<Vec<String>>),
    /// 新しいエージェントのための worktree を用意し終えた
    /// 最後は作るよう頼んだ時刻
    Worktree(Kind, String, Result<PathBuf>, Instant),
    /// エージェントを worktree へ移す支度が済んだ。どのエージェントか、ブランチ、移した結果
    Moved(u32, String, Result<worktree::Moved>),
    /// リポジトリの候補を読み終えた。一覧で相対のパスで出す基準のフォルダと、候補
    Repos(Option<PathBuf>, Vec<PathBuf>),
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
/// 左の一覧の幅。端末が狭いときは幅の 1/3 まで縮める
const LIST_WIDTH: u16 = 42;
/// 起動してからこの時間のうちに落ちたエージェントは、戻しても同じく落ちるので戻さない
/// （消した worktree のフォルダや、消えた会話の ID など）
const QUICK_EXIT: Duration = Duration::from_secs(5);
/// working のアイコンをこの順に回す
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPIN: Duration = Duration::from_millis(100);
/// [copy] を押したときに白くしておく時間
const FLASH: Duration = Duration::from_millis(200);
/// ＋ new のリポジトリの選択肢で、一度に出す候補の数
const REPO_ROWS: usize = 8;
/// ホイール1回で動かす行数
const WHEEL_LINES: isize = 3;
const HINT: [&str; 2] = [
    "Alt+j/k move · n new · r resume",
    "Alt+d diff · w worktree · g log · q detach",
];
const NEW_LABEL: &str = "＋ new";
/// ＋ new の選択肢で、エージェントの種類の後に出す、過去の会話を再開する選択肢
const RESUME_LABEL: &str = "Resume";

/// デーモンが動かしているエージェント1体
struct Agent {
    term: Term,
    name: String,
    cwd: PathBuf,
    kind: Kind,
    status: Status,
    /// 会話の ID。フックが報告してくるまでは分からない
    session: Option<String>,
    started: Instant,
    log: Log,
    /// 今のブランチ。リポジトリの外なら None
    branch: Option<String>,
    /// worktree へ移している最中なら、移す先のブランチ
    moving: Option<String>,
}

impl Agent {
    /// 一覧に出す名前。今のブランチ（リポジトリの外ならフォルダ名）
    fn label(&self) -> &str {
        self.branch.as_deref().unwrap_or(&self.name)
    }

    /// 一覧で名前の後に出す、会話の題。まだ付いていなければエージェントの種類
    fn topic(&self) -> String {
        if let Some(branch) = &self.moving {
            return format!("moving to {branch}…");
        }
        match agents::topic(self.term.title()) {
            "" => self.kind.label().to_owned(),
            topic => topic.to_owned(),
        }
    }

    /// エージェントがブランチを切り替えることもあるので、報告が届くたびに読み直す
    fn read_branch(&mut self) {
        self.branch = agents::branch_of(&self.cwd);
    }

    fn saved(&self) -> Saved {
        Saved {
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            kind: self.kind,
            session: self.session.clone(),
        }
    }
}

struct Daemon {
    events: SyncSender<Event>,
    /// Claude Code を起動するコマンド
    claude: Vec<String>,
    agents: Vec<Agent>,
    active: usize,
    next_term: u32,
    client: Option<Client>,
    /// つないできたが、まだ Hello を送ってきていない接続。フックの報告もここから届く
    pending: Vec<(u64, UnixStream)>,
    next_client: u64,
    /// クライアントの端末の大きさ（行、列）
    size: (u16, u16),
    /// クライアントが起動されたフォルダ。新しいエージェントはここで起動する
    cwd: PathBuf,
    /// Alt+n で開いた、起動するエージェントの選択肢。選んでいる位置
    menu: Option<usize>,
    /// ＋ new で種類を選んだ後に打つ、worktree を作るブランチの名前。空なら今のフォルダで起動する
    branch: Option<(Purpose, String)>,
    /// ＋ new で種類を選んだ後に出す、起動するリポジトリの選択肢
    repo: Option<(Kind, Picker)>,
    /// 一覧の下にログを出す。Alt+g で切り替える
    show_log: bool,
    /// 遡って見ているログの、一番上の行。None なら新しいものに付いていく。
    /// 上から数えるので、遡っている間に報告が届いても見ている位置は動かない
    log_scroll: Option<usize>,
    /// 最後に描いた左の列の配置。マウスで押した位置を読むのに使う
    layout: Layout,
    /// 開いている Resume の画面
    resume: Option<Resume>,
    /// 作っている最中の worktree のブランチ
    creating: Vec<String>,
    /// 最後にエージェントへ打った時刻
    typed: Instant,
    /// 右側に出している diff
    diff: Option<Diff>,
    /// 一覧の下に出す、起動できなかったときの文言
    notice: Option<String>,
    /// 右の画面でドラッグして選んでいる範囲
    selection: Option<Selection>,
    /// 最後に描いた右の画面。選んだ文字をここから読む
    shown: Option<ratatui::buffer::Buffer>,
    /// 最後に描いた右の画面で見つけた、Claude が打ってもらうよう書いたコマンド
    copies: Vec<copy::Found>,
    /// [copy] を押したコマンドの1行目と、押した時刻。少しの間白くする
    flashed: Option<(u16, Instant)>,
    /// 次に描くときにクライアントへ送る、クリップボードへの書き込み
    clipboard: Vec<u8>,
    /// エージェントの並びの書き出し先。テストでは書き出さない
    saved_path: Option<PathBuf>,
    /// 最後に書き出した中身。変わったときだけ書き出す
    saved: String,
    /// 異常終了したエージェント。次に起動したときに戻すので、書き出しに残す
    lost: Vec<Saved>,
    started: Instant,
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
    let mut daemon = Daemon::new(events, claude(), Some(saved_path()));
    loop {
        // working のアイコンを回す間は、イベントがなくても描き直す
        let event = if daemon.spinning() {
            match received.recv_timeout(SPIN) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match received.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            }
        };
        if let Some(event) = event {
            daemon.handle(event);
        }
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
    fn new(events: SyncSender<Event>, claude: Vec<String>, saved_path: Option<PathBuf>) -> Daemon {
        Daemon {
            events,
            claude,
            agents: Vec::new(),
            active: 0,
            // 前のデーモンのエージェントが遅れて報告してきても、別のエージェントの報告と取り違えないよう、
            // デーモンごとに番号の始まりを変える
            next_term: (std::process::id() % 100_000) * 1000 + 1,
            client: None,
            pending: Vec::new(),
            next_client: 1,
            size: (24, 80),
            cwd: PathBuf::from("/"),
            menu: None,
            branch: None,
            repo: None,
            resume: None,
            diff: None,
            show_log: true,
            log_scroll: None,
            layout: Layout::default(),
            creating: Vec::new(),
            typed: Instant::now(),
            notice: None,
            selection: None,
            shown: None,
            copies: Vec::new(),
            flashed: None,
            clipboard: Vec::new(),
            saved_path,
            saved: String::new(),
            lost: Vec::new(),
            started: Instant::now(),
            done: false,
        }
    }

    fn spinning(&self) -> bool {
        self.client.is_some()
            && (self.agents.iter().any(|a| a.status == Status::Working) || self.flashed.is_some())
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Output(id, bytes) => {
                if let Some(agent) = self.agents.iter_mut().find(|a| a.term.id == id) {
                    agent.term.process(&bytes);
                    // エージェントがクリップボードに入れようとしたら、クライアントの端末に頼む
                    for encoded in agent.term.take_clipboard() {
                        self.clipboard.extend(select::clipboard_sequence(&encoded));
                    }
                }
            }
            Event::Closed(id) => self.close(id),
            Event::Attach(stream) => self.attach(stream),
            // フックはつないで報告を1件送るだけで、Hello を送らない
            Event::Request(_, Request::Report(report)) => self.report(report),
            Event::Request(id, request) if self.client.as_ref().is_some_and(|c| c.id == id) => {
                self.request(request)
            }
            Event::Request(id, request @ Request::Hello { .. }) => {
                if self.promote(id) {
                    self.request(request);
                }
            }
            Event::Request(..) => {}
            Event::Worktree(kind, branch, prepared, requested) => {
                self.creating.retain(|b| *b != branch);
                let path = match prepared {
                    Ok(path) => path,
                    Err(e) => return self.notice = Some(e),
                };
                // 待っている間に別のエージェントへ打っていたら、打っている途中の入力を奪わないよう映す先は変えない
                if self.typed > requested {
                    if let Err(e) = self.spawn(kind, branch, path, None) {
                        self.notice = Some(e);
                    }
                } else {
                    self.start(kind, branch, path, None);
                }
            }
            Event::Diff(agent, lines) => {
                if let Some(diff) = self.diff.as_mut().filter(|d| d.agent == agent) {
                    diff.loaded(lines);
                }
            }
            Event::Moved(id, branch, moved) => self.moved(id, branch, moved),
            Event::Repos(root, repos) => {
                if let Some((_, picker)) = &mut self.repo {
                    picker.loaded(root, repos);
                }
            }
            Event::History(conversations) => {
                if let Some(resume) = &mut self.resume {
                    resume.loaded(conversations);
                }
            }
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
                self.size = (rows, cols);
                self.cwd = PathBuf::from(cwd);
                if self.agents.is_empty() {
                    self.restore();
                }
                self.resize(rows, cols);
                self.seen();
            }
            Request::Resize { rows, cols } => self.resize(rows, cols),
            Request::Alt(key) => {
                self.notice = None;
                match key {
                    'j' => self.select(agents::neighbor(self.agents.len(), self.active, 1)),
                    'k' => self.select(agents::neighbor(self.agents.len(), self.active, -1)),
                    'n' => {
                        self.resume = None;
                        let open =
                            self.menu.is_some() || self.branch.is_some() || self.repo.is_some();
                        self.menu = if open { None } else { Some(0) };
                        self.branch = None;
                        self.repo = None;
                    }
                    'g' => self.show_log = !self.show_log,
                    'r' if self.resume.is_some() => self.resume = None,
                    'r' => self.open_resume(),
                    'd' if self.diff.is_some() => self.diff = None,
                    'd' => self.open_diff(),
                    'w' => self.ask_move(),
                    _ => {}
                }
            }
            Request::Input(bytes) => self.input(&bytes),
            Request::Report(report) => self.report(report),
        }
    }

    /// 前回のエージェントを会話の続きから起動し直す。戻すものがなければ Claude Code を1体起動する
    fn restore(&mut self) {
        let saved = self
            .saved_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|s| agents::load(&s))
            .unwrap_or_default();
        for agent in saved {
            if !agent.cwd.is_dir() {
                eprintln!(
                    "flock: cannot restore an agent: {}: no such folder",
                    agent.cwd.display()
                );
                continue;
            }
            if let Err(e) = self.spawn(agent.kind, agent.name, agent.cwd, agent.session) {
                eprintln!("flock: cannot restore an agent: {e}");
            }
        }
        if self.agents.is_empty() {
            let cwd = self.cwd.clone();
            if let Err(e) = self.spawn(Kind::Claude, name_of(&cwd), cwd, None) {
                self.fail(e);
            }
        }
        self.active = 0;
    }

    fn spawn(&mut self, kind: Kind, name: String, cwd: PathBuf, session: Option<String>) -> Result {
        let id = self.next_term;
        self.next_term += 1;
        let (rows, cols) = term_size(self.size);
        let command = kind.command(&self.claude, session.as_deref());
        let term = Term::spawn(id, &command, &cwd, rows, cols, self.events.clone())?;
        let branch = agents::branch_of(&cwd);
        self.agents.push(Agent {
            term,
            name,
            cwd,
            kind,
            status: Status::Idle,
            session,
            started: Instant::now(),
            log: Log::default(),
            branch,
            moving: None,
        });
        self.save();
        Ok(())
    }

    fn select(&mut self, index: usize) {
        if index < self.agents.len() {
            self.active = index;
            self.selection = None;
            self.agents[index].read_branch();
            self.log_scroll = None;
            self.seen();
            // diff を出したまま移ったら、移った先の diff に替える
            if self.diff.is_some() {
                self.open_diff();
            }
        }
    }

    fn open_diff(&mut self) {
        self.resume = None;
        let Some(agent) = self.agents.get(self.active) else {
            return;
        };
        self.diff = Some(Diff::new(agent.term.id));
        self.load_diff();
    }

    /// 出している diff を読み直す。見ていた位置は保つ
    fn load_diff(&mut self) {
        let Some(diff) = &self.diff else {
            return;
        };
        let Some(agent) = self.agents.iter().find(|a| a.term.id == diff.agent) else {
            return;
        };
        let (id, cwd, events) = (diff.agent, agent.cwd.clone(), self.events.clone());
        // 大きなリポジトリでは時間がかかるので、画面を止めないよう別のスレッドで読む
        thread::spawn(move || {
            let _ = events.send(Event::Diff(id, diff::load(&cwd)));
        });
    }

    fn diff_keys(&mut self, bytes: &[u8]) {
        let Some(diff) = &mut self.diff else {
            return;
        };
        match diff.keys(bytes) {
            diff::Action::None => {}
            diff::Action::Close => self.diff = None,
            diff::Action::Reload => self.load_diff(),
        }
    }

    /// マウスの操作は flock が受け持つ。キーは開いている Resume か選択肢、なければエージェントへ渡す
    fn input(&mut self, bytes: &[u8]) {
        for piece in input::mice(bytes) {
            match piece {
                Piece::Mouse(mouse) => self.mouse(mouse),
                Piece::Bytes(bytes) if self.resume.is_some() => self.resume_keys(bytes),
                Piece::Bytes(bytes) if self.repo.is_some() => self.repo_keys(bytes),
                Piece::Bytes(bytes) if self.branch.is_some() => self.branch_keys(bytes),
                Piece::Bytes(bytes) if self.menu.is_some() => self.menu_keys(bytes),
                Piece::Bytes(bytes) if self.diff.is_some() => self.diff_keys(bytes),
                Piece::Bytes(bytes) => self.type_to_agent(bytes),
            }
        }
    }

    fn type_to_agent(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.typed = Instant::now();
        self.selection = None;
        if let Some(agent) = self.agents.get_mut(self.active) {
            // 遡っている間に打ったら、打った内容が見えるよう一番下に戻す
            agent.term.scroll(-(agent.term.scrolled() as isize));
            agent.term.write(bytes);
        }
    }

    fn mouse(&mut self, mouse: Mouse) {
        let width = self.layout.width;
        if mouse.col < width {
            if let Some(step) = mouse.wheel() {
                if self.layout.log.is_some_and(|top| mouse.row >= top) {
                    let max = self.layout.log_max;
                    let top = self.log_scroll.unwrap_or(max).min(max) as isize;
                    let top = (top + step * WHEEL_LINES).max(0) as usize;
                    self.log_scroll = (top < max).then_some(top);
                }
            } else if mouse.press && mouse.base() == 0 {
                self.notice = None;
                let click = self.layout.clicks.iter().find(|(row, _)| *row == mouse.row);
                match click.map(|(_, c)| *c) {
                    Some(Click::Agent(i)) => self.select(i),
                    Some(Click::New) => {
                        self.resume = None;
                        self.branch = None;
                        self.repo = None;
                        self.menu = if self.menu.is_some() { None } else { Some(0) };
                    }
                    Some(Click::Choice(i)) => {
                        self.menu = Some(i);
                        self.menu_keys(b"\r");
                    }
                    None => {}
                }
            }
            return;
        }
        // Resume や diff を開いている間は、右側はエージェントの画面ではない
        if self.resume.is_some() {
            return;
        }
        if let Some(diff) = &mut self.diff {
            if let Some(step) = mouse.wheel() {
                diff.scroll(step * WHEEL_LINES);
            }
            return;
        }
        let Some(agent) = self.agents.get_mut(self.active) else {
            return;
        };
        let mouse = Mouse {
            col: mouse.col - width,
            ..mouse
        };
        // 左ボタンでのドラッグは flock が選択に使い、離したらコピーする。動かさなければクリックとして渡す
        let (rows, cols) = term_size(self.size);
        let at = (
            mouse.col.min(cols.saturating_sub(1)),
            mouse.row.min(rows.saturating_sub(1)),
        );
        // コマンドの [copy] を押したらコピーする。選択やエージェントへのクリックにはしない
        if mouse.base() == 0 && at.0 >= copy::label_col(cols) {
            if let Some(found) = self.copies.iter().find(|f| f.label == at.1) {
                if mouse.press {
                    self.clipboard.extend(select::copy_sequence(&found.text));
                    self.flashed = Some((found.top, Instant::now()));
                }
                return;
            }
        }
        match (mouse.base(), mouse.press, &mut self.selection) {
            (0, true, _) => {
                self.selection = Some(Selection::new(at));
                return;
            }
            (32, true, Some(selection)) => {
                selection.extend(at);
                return;
            }
            (0, false, Some(selection)) => {
                let selection = *selection;
                if selection.dragged {
                    if let Some(shown) = &self.shown {
                        let text = selection.text(shown);
                        if !text.is_empty() {
                            self.clipboard.extend(select::copy_sequence(&text));
                        }
                    }
                    return;
                }
                self.selection = None;
                let (col, row) = selection.anchor;
                let press = Mouse { col, row, ..mouse };
                for m in [
                    Mouse {
                        press: true,
                        ..press
                    },
                    press,
                ] {
                    if let Some(bytes) = encode_mouse(agent.term.screen(), m) {
                        agent.term.write(&bytes);
                    }
                }
                return;
            }
            _ => {}
        }
        // マウスを使うエージェントには、そのまま渡す
        if let Some(bytes) = encode_mouse(agent.term.screen(), mouse) {
            agent.term.write(&bytes);
        } else if let Some(step) = mouse.wheel() {
            agent.term.scroll(-step * WHEEL_LINES);
        }
    }

    /// 映しているエージェントの「見ていない間に終わった」を消す
    fn seen(&mut self) {
        if let Some(agent) = self.agents.get_mut(self.active) {
            if agent.status == Status::Done {
                agent.status = Status::Idle;
            }
        }
    }

    /// 選択肢を開いている間のキー。速く打つと複数のキーが一度に届くので、先頭から1つずつ読む。
    /// 選択肢を閉じた後の残りはエージェントへ渡す
    fn menu_keys(&mut self, mut bytes: &[u8]) {
        // エージェントの種類の後に Resume が並ぶ
        let last = Kind::ALL.len();
        while let Some(index) = self.menu {
            let len = match bytes {
                [] => return,
                [0x1b, b'[' | b'O', b'A', ..] => {
                    self.menu = Some(index.saturating_sub(1));
                    3
                }
                [0x1b, b'[' | b'O', b'B', ..] => {
                    self.menu = Some((index + 1).min(last));
                    3
                }
                [b'k', ..] => {
                    self.menu = Some(index.saturating_sub(1));
                    1
                }
                [b'j', ..] => {
                    self.menu = Some((index + 1).min(last));
                    1
                }
                [b'\r' | b'\n', ..] => {
                    self.menu = None;
                    // 残りのキーはブランチの名前か Resume の絞り込みに使う
                    return match Kind::ALL.get(index) {
                        Some(kind) => {
                            self.open_repo(*kind);
                            self.repo_keys(&bytes[1..])
                        }
                        None => {
                            self.open_resume();
                            self.resume_keys(&bytes[1..])
                        }
                    };
                }
                // 矢印以外のキーの並びは読み飛ばす
                [0x1b, b'[' | b'O', ..] => input::escape_len(bytes),
                [0x1b, ..] | [b'q', ..] => {
                    self.menu = None;
                    1
                }
                _ => 1,
            };
            bytes = &bytes[len..];
        }
        self.type_to_agent(bytes);
    }

    /// 一覧から起動して、そのエージェントを映す。起動できなければ一覧の下に知らせる
    fn start(&mut self, kind: Kind, name: String, cwd: PathBuf, session: Option<String>) {
        match self.spawn(kind, name, cwd, session) {
            Ok(()) => self.select(self.agents.len() - 1),
            Err(e) => self.notice = Some(e),
        }
    }

    fn branch_keys(&mut self, bytes: &[u8]) {
        let Some((purpose, branch)) = &mut self.branch else {
            return;
        };
        let purpose = purpose.clone();
        let (key, rest) = input::edit_line(branch, bytes);
        match key {
            None | Some(Key::Up | Key::Down) => return self.branch_keys_rest(rest),
            Some(Key::Cancel) => self.branch = None,
            Some(Key::Enter) => {
                let Some((_, branch)) = self.branch.take() else {
                    return;
                };
                let branch = branch.trim().to_owned();
                match purpose {
                    Purpose::New(kind, cwd) => self.create(kind, branch, cwd),
                    Purpose::Move(id) if !branch.is_empty() => self.move_agent(id, branch),
                    Purpose::Move(_) => {}
                }
            }
        }
        // 閉じた後に続けて打った分は、ふだんどおりエージェントへ渡す
        self.input(rest);
    }

    fn branch_keys_rest(&mut self, rest: &[u8]) {
        if !rest.is_empty() {
            self.branch_keys(rest);
        }
    }

    /// branch が空なら今のフォルダで、あればその worktree を用意して起動する
    fn create(&mut self, kind: Kind, branch: String, cwd: PathBuf) {
        if branch.is_empty() {
            return self.start(kind, name_of(&cwd), cwd, None);
        }
        if self.creating.contains(&branch) {
            self.notice = Some(format!("already creating the worktree for {branch}"));
            return;
        }
        self.notice = None;
        self.creating.push(branch.clone());
        let (events, requested) = (self.events.clone(), Instant::now());
        // checkout に時間がかかっても画面が止まらないよう、別のスレッドで作る
        thread::spawn(move || {
            let prepared = worktree::prepare(&cwd, &branch);
            let _ = events.send(Event::Worktree(kind, branch, prepared, requested));
        });
    }

    /// 起動するリポジトリを選ぶ。今のフォルダと動いているエージェントのリポジトリはすぐ出し、残りは別のスレッドで読む
    fn open_repo(&mut self, kind: Kind) {
        let mut first = vec![self.cwd.clone()];
        for agent in &self.agents {
            let repo = repos::main_repo(&agent.cwd);
            if !first.contains(&repo) {
                first.push(repo);
            }
        }
        self.repo = Some((kind, Picker::new(first)));
        let events = self.events.clone();
        thread::spawn(move || {
            let (root, repos) = repos::load();
            let _ = events.send(Event::Repos(root, repos));
        });
    }

    fn repo_keys(&mut self, bytes: &[u8]) {
        let Some((kind, picker)) = &mut self.repo else {
            return;
        };
        let kind = *kind;
        let (action, rest) = picker.keys(bytes);
        match action {
            repos::Action::None => {}
            repos::Action::Cancel => {
                self.repo = None;
                self.input(rest);
            }
            // 続けて届いた分はブランチの名前に使う
            repos::Action::Choose(path) => {
                self.repo = None;
                self.branch = Some((Purpose::New(kind, path), String::new()));
                self.branch_keys(rest);
            }
        }
    }

    /// Alt+w。映しているエージェントを worktree へ移すため、ブランチの名前を聞く
    fn ask_move(&mut self) {
        let Some(agent) = self.agents.get(self.active) else {
            return;
        };
        let refusal = if agent.status == Status::Working {
            Some("wait until the agent finishes before moving it")
        } else if agent.session.is_none() {
            // 会話の ID はフックの報告で分かる。分からないまま移すと会話を続けられない
            Some("send the agent a prompt first, so that its conversation can be resumed")
        } else if agent.moving.is_some() {
            Some("the agent is already moving")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.notice = Some(refusal.to_owned());
            return;
        }
        self.menu = None;
        self.resume = None;
        self.branch = Some((Purpose::Move(agent.term.id), String::new()));
    }

    /// エージェントを止めてから、worktree を用意し、変更と会話を移す。済んだら Event::Moved で起動し直す
    fn move_agent(&mut self, id: u32, branch: String) {
        let Some(agent) = self.agents.iter_mut().find(|a| a.term.id == id) else {
            return;
        };
        // 会話のファイルを移す前に、書いているエージェントを止める
        agent.moving = Some(branch.clone());
        agent.term.kill();
        let (cwd, session, events) = (
            agent.cwd.clone(),
            agent.session.clone(),
            self.events.clone(),
        );
        thread::spawn(move || {
            let moved = worktree::move_to(&cwd, &branch, session.as_deref());
            let _ = events.send(Event::Moved(id, branch, moved));
        });
    }

    /// 移す支度が済んだエージェントを、worktree で会話の続きから起動し直す。
    /// 支度ができなかったら、元のフォルダで続きから起動し直す
    fn moved(&mut self, id: u32, branch: String, moved: Result<worktree::Moved>) {
        let Some(index) = self.agents.iter().position(|a| a.term.id == id) else {
            return;
        };
        let agent = &mut self.agents[index];
        let (cwd, name) = match moved {
            Ok(moved) => {
                self.notice = moved.warning;
                // 何も送っていない会話は保存されていないので、新しい会話として始める
                if !moved.resumable {
                    agent.session = None;
                }
                (moved.path, branch)
            }
            Err(e) => {
                self.notice = Some(e);
                (agent.cwd.clone(), agent.name.clone())
            }
        };
        let agent = &self.agents[index];
        let new_id = self.next_term;
        self.next_term += 1;
        let (rows, cols) = term_size(self.size);
        let command = agent.kind.command(&self.claude, agent.session.as_deref());
        match Term::spawn(new_id, &command, &cwd, rows, cols, self.events.clone()) {
            Ok(term) => {
                let agent = &mut self.agents[index];
                agent.term = term;
                agent.cwd = cwd;
                agent.name = name;
                agent.moving = None;
                agent.started = Instant::now();
                agent.read_branch();
                // diff を出していたら、移った先の diff に替える
                if self.diff.as_ref().is_some_and(|d| d.agent == id) {
                    self.open_diff();
                }
                self.save();
            }
            Err(e) => {
                self.notice = Some(e);
                let mut agent = self.agents.remove(index);
                self.lost.push(agent.saved());
                agent.moving = None;
                if self.active >= self.agents.len() {
                    self.active = self.agents.len().saturating_sub(1);
                }
                self.save();
                if self.agents.is_empty() {
                    self.exit();
                }
            }
        }
    }

    fn open_resume(&mut self) {
        self.menu = None;
        self.branch = None;
        self.repo = None;
        self.diff = None;
        self.resume = Some(Resume::default());
        let events = self.events.clone();
        thread::spawn(move || {
            let _ = events.send(Event::History(resume::load()));
        });
    }

    fn resume_keys(&mut self, bytes: &[u8]) {
        let Some(resume) = &mut self.resume else {
            return;
        };
        match resume.keys(bytes) {
            Action::None => {}
            Action::Close => self.resume = None,
            Action::Open(c) => {
                self.resume = None;
                self.start(c.kind, c.name(), c.cwd, Some(c.session));
            }
        }
    }

    fn report(&mut self, report: proto::Report) {
        let viewing = self.client.is_some();
        let active = self.active;
        let Some((index, agent)) = self
            .agents
            .iter_mut()
            .enumerate()
            .find(|(_, a)| a.term.id == report.agent)
        else {
            return;
        };
        agent.status = agent
            .status
            .after(&report.state, viewing && index == active);
        agent
            .log
            .record(&report.state, &report.time, &report.file, &report.summary);
        agent.read_branch();
        let id = agent.term.id;
        if !report.session.is_empty() && agent.session.as_deref() != Some(&report.session) {
            agent.session = Some(report.session);
            self.save();
        }
        // ひと区切りついたら、出している diff を新しくする
        if report.state == "stop" && self.diff.as_ref().is_some_and(|d| d.agent == id) {
            self.load_diff();
        }
    }

    /// エージェントの並びを書き出す。デーモンが落ちても、次に起動したときに会話の続きから戻せる
    fn save(&mut self) {
        let Some(path) = &self.saved_path else {
            return;
        };
        let agents: Vec<Saved> = self
            .agents
            .iter()
            .map(Agent::saved)
            .chain(self.lost.iter().cloned())
            .collect();
        let saved = agents::save(&agents);
        if saved == self.saved {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        // 書いている途中で落ちても前の中身が残るよう、別のファイルに書いてから置き換える
        let temporary = path.with_extension("tmp");
        match fs::write(&temporary, &saved).and_then(|()| fs::rename(&temporary, path)) {
            Ok(()) => self.saved = saved,
            Err(e) => eprintln!("flock: {}: {e}", path.display()),
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        self.size = (rows, cols);
        let (term_rows, term_cols) = term_size(self.size);
        for agent in &mut self.agents {
            agent.term.resize(term_rows, term_cols);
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
        let Some(index) = self.agents.iter().position(|a| a.term.id == id) else {
            return;
        };
        // worktree へ移すために止めたものは、移した後に起動し直すので一覧に残す
        if self.agents[index].moving.is_some() {
            self.agents[index].term.wait_exit();
            return;
        }
        let mut agent = self.agents.remove(index);
        let exited = agent.term.wait_exit();
        // 終わったのを確かめた子は回収済みで、番号が別のプロセスに使い回されているかもしれないので止めない
        if exited.is_none() {
            agent.term.kill();
        }
        // 正常に終えたものは戻さない。落ちたものや、OS の終了で止められたものは次に起動したときに戻す
        if exited != Some(true) {
            let message = if agent.started.elapsed() < QUICK_EXIT {
                format!("{} exited right after starting", agent.name)
            } else {
                self.lost.push(agent.saved());
                format!("{} exited unexpectedly", agent.name)
            };
            self.notice = Some(message);
        }
        self.log_scroll = None;
        if index < self.active || self.active >= self.agents.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.seen();
        self.save();
        // 終わったエージェントの diff を出していたら、映す先のエージェントの diff に替える
        if self.diff.as_ref().is_some_and(|d| d.agent == id) {
            self.diff = None;
            if !self.agents.is_empty() {
                self.open_diff();
            }
        }
        if self.agents.is_empty() {
            match self.notice.take() {
                Some(message) if exited != Some(true) => self.fail(message),
                _ => self.exit(),
            }
        }
    }

    fn exit(&mut self) {
        if let Some(mut client) = self.client.take() {
            let _ = Reply::Exited.write(&mut client.stream);
        }
        self.done = true;
    }

    /// 続けられないので、理由をクライアントに伝えて終える
    fn fail(&mut self, message: String) {
        if let Some(mut client) = self.client.take() {
            let _ = Reply::Error(message).write(&mut client.stream);
        }
        self.done = true;
    }

    fn render(&mut self) {
        if self.client.as_ref().is_none_or(|c| c.screen.is_none()) {
            return;
        }
        let width = list_width(self.size.1);
        let (rows, cols) = term_size(self.size);
        let term_area = Rect::new(width, 0, cols, rows);
        // 遡っている間の描画は vt100 の画面を書き換えるので、借りる前に描いておく
        let mut term_buf = self
            .agents
            .get_mut(self.active)
            .map(|a| a.term.render(term_area));
        self.shown = term_buf.clone();
        self.flashed = self.flashed.filter(|(_, at)| at.elapsed() < FLASH);
        let flash = self.flashed.map(|(row, _)| row);
        self.copies = match (&mut term_buf, self.agents.get(self.active)) {
            (Some(buf), Some(agent)) if self.resume.is_none() && self.diff.is_none() => {
                let found = copy::find(buf, agent.log.blocks());
                copy::mark(buf, &found, flash);
                found
            }
            _ => Vec::new(),
        };
        if let (Some(selection), Some(buf)) = (&self.selection, &mut term_buf) {
            selection.highlight(buf);
        }
        let Some(client) = &mut self.client else {
            return;
        };
        let Some(screen) = &mut client.screen else {
            return;
        };
        let term = self.agents.get(self.active).map(|a| &a.term);
        let mut out = std::mem::take(&mut self.clipboard);
        if let Some(term) = term {
            let modes = Modes::of(term.screen());
            if screen.modes != Some(modes) {
                out.extend(modes.sequence());
                screen.modes = Some(modes);
            }
        }
        let resume = self.resume.as_ref();
        let diff = self.diff.as_mut().map(|d| {
            let name = self
                .agents
                .iter()
                .find(|a| a.term.id == d.agent)
                .map(|a| a.label())
                .unwrap_or_default();
            (d, name)
        });
        let list = List {
            agents: &self.agents,
            active: self.active,
            menu: self.menu,
            branch: self.branch.as_ref(),
            repo: self.repo.as_ref(),
            notice: self.notice.as_deref(),
            creating: &self.creating,
            show_log: self.show_log,
            log_scroll: self.log_scroll,
            frame: (self.started.elapsed().as_millis() / SPIN.as_millis()) as usize,
        };
        let mut layout = Layout::default();
        let drawn = screen.terminal.draw(|frame| {
            let area = frame.area();
            layout = list.draw(frame, Rect::new(0, 0, width, area.height));
            let (Some(term), Some(term_buf)) = (term, &term_buf) else {
                return;
            };
            if let Some(resume) = resume {
                return resume.draw(frame, term_area);
            }
            if let Some((diff, name)) = diff {
                return diff.draw(frame, term_area, name);
            }
            frame.buffer_mut().merge(term_buf);
            let area = term_area;
            let vt = term.screen();
            // 選択肢を開いている間はキーが選択肢に行くので、エージェントのカーソルは出さない
            if self.menu.is_none()
                && self.branch.is_none()
                && self.repo.is_none()
                && !vt.hide_cursor()
                && vt.scrollback() == 0
            {
                let (row, col) = vt.cursor_position();
                frame.set_cursor_position(Position::new(area.x + col, area.y + row));
            }
        });
        self.layout = layout;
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
        for agent in &mut self.agents {
            agent.term.kill();
        }
    }
}

/// 左の一覧。上から、エージェント、空き行、＋ new とその選択肢、起動できなかったときの文言
struct List<'a> {
    agents: &'a [Agent],
    active: usize,
    menu: Option<usize>,
    branch: Option<&'a (Purpose, String)>,
    repo: Option<&'a (Kind, Picker)>,
    notice: Option<&'a str>,
    creating: &'a [String],
    show_log: bool,
    log_scroll: Option<usize>,
    /// working のアイコンの何コマ目か
    frame: usize,
}

/// ブランチの名前を何のために聞いているか
#[derive(Clone)]
enum Purpose {
    /// ＋ new で選んだ種類のエージェントを、その worktree で起動する
    New(Kind, PathBuf),
    /// 動いているエージェントを、その worktree へ移す
    Move(u32),
}

/// 左の列のどこに何を描いたか
#[derive(Default)]
struct Layout {
    width: u16,
    /// ログの枠の一番上の行。ログを出していなければ None
    log: Option<u16>,
    /// ログを遡れる行数
    log_max: usize,
    /// 押せる行と、押したときにすること
    clicks: Vec<(u16, Click)>,
}

#[derive(Clone, Copy)]
enum Click {
    Agent(usize),
    New,
    /// ＋ new の選択肢の何番目か
    Choice(usize),
}

impl List<'_> {
    fn draw(&self, frame: &mut Frame, area: Rect) -> Layout {
        let mut layout = Layout {
            width: area.width,
            ..Layout::default()
        };
        if area.width == 0 || area.height == 0 {
            return layout;
        }
        // 選んでいる行の背景。lazygit の既定と同じ青
        let selected = Style::new().bg(Color::Blue);
        let mut rows: Vec<(Line, Style)> = Vec::new();
        let mut targets: Vec<Option<Click>> = Vec::new();
        for (i, agent) in self.agents.iter().enumerate() {
            let (icon, color) = match agent.status {
                Status::Working => (SPINNER[self.frame % SPINNER.len()], Color::Cyan),
                Status::Blocked => ("●", Color::Red),
                Status::Done => ("✓", Color::Green),
                Status::Idle => ("○", Color::DarkGray),
            };
            let line = Line::from(vec![
                Span::raw(format!(" {:>2} ", i + 1)),
                Span::styled(icon, color),
                Span::raw(" "),
                Span::styled(agent.label(), Modifier::BOLD),
                Span::raw("  "),
                Span::styled(agent.topic(), Modifier::DIM),
            ]);
            let style = if i == self.active {
                selected
            } else {
                Style::new()
            };
            rows.push((line, style));
            targets.push(Some(Click::Agent(i)));
        }
        rows.push((Line::default(), Style::new()));
        rows.push((Line::from(NEW_LABEL.bold()), Style::new()));
        targets.extend([None, Some(Click::New)]);
        // 入りきらないときに見えるところまで送る行。選択肢を開いていればその最後
        let mut target = self.active;
        if let Some(chosen) = self.menu {
            let labels = Kind::ALL.iter().map(|k| k.label()).chain([RESUME_LABEL]);
            for (i, label) in labels.enumerate() {
                let style = if i == chosen { selected } else { Style::new() };
                rows.push((Line::raw(format!("    {label}")), style));
                targets.push(Some(Click::Choice(i)));
            }
            target = rows.len() - 1;
        }
        if let Some((kind, picker)) = self.repo {
            rows.push((Line::raw(format!("    {}", kind.label())), selected));
            rows.push((
                Line::from(vec![
                    Span::raw("    repo: "),
                    Span::raw(tail(&picker.query, area.width.saturating_sub(15) as usize)),
                    Span::styled("▏", Modifier::DIM),
                ]),
                Style::new(),
            ));
            targets.extend([None, None]);
            // 選んでいる候補のまわりを、多くても REPO_ROWS 行だけ出す
            let filtered = picker.filtered();
            let skip = (picker.selected() + 1).saturating_sub(REPO_ROWS);
            for (i, path) in filtered.iter().enumerate().skip(skip).take(REPO_ROWS) {
                let style = if i == picker.selected() {
                    selected
                } else {
                    Style::new()
                };
                let label = picker.label(path);
                let (name, host) = label.split_once("  ").unwrap_or((&label, ""));
                rows.push((
                    Line::from(vec![
                        Span::raw(format!("     {name}  ")),
                        Span::styled(host.to_owned(), Modifier::DIM),
                    ]),
                    style,
                ));
                targets.push(None);
            }
            if picker.is_loading() {
                rows.push((Line::from("     loading…".dim()), Style::new()));
                targets.push(None);
            }
            target = rows.len() - 1;
        }
        if let Some((purpose, branch)) = self.branch {
            let (title, empty) = match purpose {
                Purpose::New(kind, _) => (kind.label().to_owned(), "empty: no new branch"),
                Purpose::Move(id) => {
                    let agent = self.agents.iter().find(|a| a.term.id == *id);
                    let label = agent.map(Agent::label).unwrap_or_default();
                    (format!("move {label} to a worktree"), "empty: cancel")
                }
            };
            rows.push((Line::raw(format!("    {title}")), selected));
            rows.push((
                Line::from(vec![
                    Span::raw("    branch: "),
                    // 入りきらないときは、打っている末尾の側を見せる
                    Span::raw(tail(branch, area.width.saturating_sub(17) as usize)),
                    Span::styled("▏", Modifier::DIM),
                ]),
                Style::new(),
            ));
            rows.push((Line::from(format!("    {empty}").dim()), Style::new()));
            targets.extend([None, None, None]);
            target = rows.len() - 1;
        }
        for branch in self.creating {
            rows.push((
                Line::from(format!(" creating {branch}…").dim()),
                Style::new(),
            ));
        }
        if let Some(notice) = self.notice {
            rows.push((Line::from(format!(" {notice}").red()), Style::new()));
        }

        // ログを出すときは、一覧は要る行数だけ（多くても半分）にして、残りをログに回す
        let height = area.height.saturating_sub(HINT.len() as u16);
        let list_height = if self.show_log {
            (rows.len() as u16 + 2)
                .clamp(5, (height / 2).max(5))
                .min(height)
        } else {
            height
        };
        let boxed = Rect::new(area.x, area.y, area.width, list_height);
        if self.show_log {
            let log = Rect::new(
                area.x,
                area.y + list_height,
                area.width,
                height - list_height,
            );
            layout.log = Some(log.y);
            layout.log_max = self.draw_log(frame, log);
        }
        let block = Block::bordered()
            .title(" Agents ".bold())
            .border_style(Color::Green);
        let inner = block.inner(boxed);
        frame.render_widget(block, boxed);
        // 入りきらないときは、選んでいる行（選択肢を開いていれば選択肢の最後）が見えるところまで送る
        let skip = (target + 1).saturating_sub(inner.height as usize);
        let visible = rows.into_iter().skip(skip).take(inner.height as usize);
        for (i, (line, style)) in visible.enumerate() {
            let row = Rect::new(inner.x, inner.y + i as u16, inner.width, 1);
            frame.render_widget(Paragraph::new(line).style(style), row);
            if let Some(Some(click)) = targets.get(skip + i) {
                layout.clicks.push((row.y, *click));
            }
        }
        for (i, hint) in HINT.iter().enumerate() {
            let y = area.y + height + i as u16;
            if y < area.bottom() {
                let row = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(format!(" {hint}").dim()), row);
            }
        }
        layout
    }

    /// 映しているエージェントのログ。新しいものを下に出す。遡れる行数を返す
    fn draw_log(&self, frame: &mut Frame, area: Rect) -> usize {
        if area.height < 3 {
            return 0;
        }
        let agent = self.agents.get(self.active);
        let title = match agent {
            Some(agent) => format!(" Log: {} ", agent.label()),
            None => " Log ".to_owned(),
        };
        let block = Block::bordered().title(title.bold());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let Some(agent) = agent else {
            return 0;
        };
        let (width, height) = (inner.width as usize, inner.height as usize);
        let max = agent.log.len(width).saturating_sub(height);
        let skip = self.log_scroll.unwrap_or(max).min(max);
        frame.render_widget(Paragraph::new(agent.log.slice(width, skip, height)), inner);
        max
    }
}

/// マウスを使うエージェントへ渡す、マウスの報告。エージェントがマウスを使っていなければ None
fn encode_mouse(screen: &vt100::Screen, mouse: Mouse) -> Option<Vec<u8>> {
    use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};
    match screen.mouse_protocol_mode() {
        Mode::None => return None,
        // 押したときだけ知らせる形では、離したことは知らせない
        Mode::Press if !mouse.press => return Some(Vec::new()),
        // 押したまま動かしたことは、それを求めたエージェントにだけ知らせる
        Mode::Press | Mode::PressRelease if mouse.button & 32 != 0 => return Some(Vec::new()),
        _ => {}
    }
    let (col, row) = (mouse.col + 1, mouse.row + 1);
    Some(match screen.mouse_protocol_encoding() {
        Encoding::Sgr => {
            let end = if mouse.press { 'M' } else { 'm' };
            format!("\x1b[<{};{col};{row}{end}", mouse.button).into_bytes()
        }
        // 古い形は1バイトずつで送るので、223 を超える位置は表せない。離したときはボタンを 3 にする
        _ => {
            let button = if mouse.press {
                mouse.button
            } else {
                3 | (mouse.button & !3)
            };
            let byte = |n: u16| (32 + n.min(223)) as u8;
            vec![0x1b, b'[', b'M', byte(button), byte(col), byte(row)]
        }
    })
}

/// 表示幅が width に収まるよう、s の末尾の側を取る
fn tail(s: &str, width: usize) -> String {
    let mut used = 0;
    let mut chars: Vec<char> = s
        .chars()
        .rev()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn list_width(cols: u16) -> u16 {
    LIST_WIDTH.min(cols / 3)
}

/// エージェントの端末の大きさ。クライアントの端末から左の一覧を除いた分
fn term_size((rows, cols): (u16, u16)) -> (u16, u16) {
    (rows, cols - list_width(cols))
}

fn name_of(cwd: &Path) -> String {
    cwd.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".into())
}

/// Claude Code を起動するコマンド。FLOCK_CLAUDE_COMMAND があればそれを空白で区切って使う
fn claude() -> Vec<String> {
    match env::var("FLOCK_CLAUDE_COMMAND") {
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
        let mut daemon = Daemon::new(events, vec!["sleep".into(), "5".into()], None);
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

    #[test]
    fn 選択肢には一度に届いた複数のキーを順に効かせる() {
        let (events, _received) = sync_channel(EVENTS);
        let mut daemon = Daemon::new(events, vec!["sleep".into(), "5".into()], None);
        let (a, _a_peer) = UnixStream::pair().unwrap();
        daemon.handle(Event::Attach(a));
        daemon.handle(Event::Request(1, hello()));
        daemon.handle(Event::Request(1, Request::Alt('n')));
        daemon.handle(Event::Request(
            1,
            Request::Input(b"\x1b[B\x1b[A\r\r\r".to_vec()),
        ));
        // 種類、リポジトリ（先頭は今のフォルダ）、ブランチの名前の順に聞き、ブランチが空ならそのまま起動する
        assert_eq!((daemon.menu, daemon.branch.is_none()), (None, true));
        assert_eq!(daemon.agents.len(), 2);
        assert_eq!(daemon.active, 1);
    }

    fn daemon_with(names: &[&str], saved_path: Option<PathBuf>) -> (Daemon, UnixStream) {
        let (events, _received) = sync_channel(EVENTS);
        let mut daemon = Daemon::new(events, vec!["sleep".into(), "5".into()], saved_path);
        for name in names {
            daemon
                .spawn(Kind::Claude, (*name).into(), "/".into(), None)
                .unwrap();
        }
        let (a, peer) = UnixStream::pair().unwrap();
        daemon.handle(Event::Attach(a));
        daemon.promote(1);
        (daemon, peer)
    }

    fn report(agent: u32, state: &str, session: &str) -> Request {
        Request::Report(proto::Report {
            agent,
            state: state.into(),
            session: session.into(),
            ..proto::Report::default()
        })
    }

    #[test]
    fn 映している間の完了はidle_映していなければdoneで_映すとidleに戻る() {
        let (mut daemon, _peer) = daemon_with(&["a", "b"], None);
        let ids: Vec<u32> = daemon.agents.iter().map(|a| a.term.id).collect();
        daemon.handle(Event::Request(9, report(ids[0], "stop", "")));
        daemon.handle(Event::Request(9, report(ids[1], "stop", "")));
        assert_eq!(daemon.agents[0].status, Status::Idle);
        assert_eq!(daemon.agents[1].status, Status::Done);
        daemon.handle(Event::Request(1, Request::Alt('j')));
        assert_eq!(daemon.agents[1].status, Status::Idle);
    }

    #[test]
    fn 前のエージェントが閉じても選んでいるエージェントは変わらない() {
        let (mut daemon, _peer) = daemon_with(&["a", "b", "c"], None);
        daemon.select(2);
        let first = daemon.agents[0].term.id;
        daemon.close(first);
        assert_eq!(daemon.agents[daemon.active].name, "c");
    }

    #[test]
    fn 起動してすぐ落ちたものは戻さず_しばらく動いてから落ちたものは戻す() {
        let (mut daemon, _peer) = daemon_with(&["quick", "long", "rest"], None);
        let quick = daemon.agents[0].term.id;
        daemon.close(quick);
        daemon.agents[0].started -= QUICK_EXIT;
        let long = daemon.agents[0].term.id;
        daemon.close(long);
        let lost: Vec<&str> = daemon.lost.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(lost, ["long"]);
        assert_eq!(daemon.notice.as_deref(), Some("long exited unexpectedly"));
    }

    #[test]
    fn マウスを使うエージェントにはその形式で渡す() {
        let mut p = vt100::Parser::default();
        let wheel = Mouse {
            button: 64,
            col: 2,
            row: 0,
            press: true,
        };
        assert_eq!(encode_mouse(p.screen(), wheel), None);
        p.process(b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(encode_mouse(p.screen(), wheel).unwrap(), b"\x1b[<64;3;1M");
        p.process(b"\x1b[?1006l");
        let release = Mouse {
            button: 0,
            col: 0,
            row: 0,
            press: false,
        };
        assert_eq!(encode_mouse(p.screen(), release).unwrap(), b"\x1b[M#!!");
    }

    #[test]
    fn 右の画面をドラッグして離すと選んだ文字をクライアントのクリップボードへ送る() {
        let (mut daemon, mut peer) = daemon_with(&["a"], None);
        daemon.handle(Event::Request(1, hello()));
        let id = daemon.agents[0].term.id;
        daemon.handle(Event::Output(id, b"hello".to_vec()));
        daemon.render();
        // 一覧の幅は 3 なので、右の画面は 4 列目から
        let drag = b"\x1b[<0;4;1M\x1b[<32;8;1M\x1b[<0;8;1m".to_vec();
        daemon.handle(Event::Request(1, Request::Input(drag)));
        assert!(daemon.selection.is_some_and(|s| s.dragged));
        daemon.render();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let expected = b"\x1b]52;c;aGVsbG8=\x07";
        let copied = (0..10).any(|_| match Reply::read(&mut peer) {
            Ok(Reply::Output(out)) => out.windows(expected.len()).any(|w| w == expected),
            _ => false,
        });
        assert!(copied);
    }

    #[test]
    fn ブランチ欄のenterの後に続けて打った分はエージェントへ渡す() {
        let (mut daemon, _peer) = daemon_with(&["a"], None);
        daemon.handle(Event::Request(1, Request::Alt('n')));
        daemon.handle(Event::Request(1, Request::Input(b"\r\r\rhello".to_vec())));
        assert!(daemon.branch.is_none() && daemon.creating.is_empty());
        assert_eq!(daemon.agents.len(), 2);
    }

    #[test]
    fn resumeを開くとブランチ欄は閉じる() {
        let (mut daemon, _peer) = daemon_with(&["a"], None);
        daemon.handle(Event::Request(1, Request::Alt('n')));
        daemon.handle(Event::Request(1, Request::Input(b"\r\rfeat".to_vec())));
        assert_eq!(daemon.branch.as_ref().map(|b| b.1.as_str()), Some("feat"));
        daemon.handle(Event::Request(1, Request::Alt('r')));
        assert!(daemon.branch.is_none());
    }

    #[test]
    fn worktreeを待つ間に打っていたら映す先は変えない() {
        let (mut daemon, _peer) = daemon_with(&["a"], None);
        let requested = Instant::now();
        daemon.handle(Event::Request(1, Request::Input(b"x".to_vec())));
        let worktree = Event::Worktree(Kind::Claude, "b".into(), Ok("/".into()), requested);
        daemon.handle(worktree);
        assert_eq!((daemon.agents.len(), daemon.active), (2, 0));
    }

    #[test]
    fn 末尾の側を表示幅に収める() {
        assert_eq!(tail("feature/ログ", 6), "e/ログ");
        assert_eq!(tail("ab", 6), "ab");
    }

    #[test]
    fn 書き出した会話の続きから起動し直す() {
        let path = env::temp_dir().join(format!("flock-test-{}.agents", std::process::id()));
        let (mut daemon, _peer) = daemon_with(&["a"], Some(path.clone()));
        let id = daemon.agents[0].term.id;
        daemon.handle(Event::Request(9, report(id, "working", "s1")));
        drop(daemon);
        let (mut restored, _peer) = daemon_with(&[], Some(path.clone()));
        restored.restore();
        let _ = fs::remove_file(&path);
        assert_eq!(restored.agents.len(), 1);
        assert_eq!(restored.agents[0].session.as_deref(), Some("s1"));
    }
}
