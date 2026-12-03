//! 端末とデーモンの間を取り次ぐ。キー入力をそのまま送り、届いた画面をそのまま書く
use std::{
    env, fs,
    io::{self, IsTerminal, Read, Write},
    net::Shutdown,
    os::unix::{net::UnixStream, process::CommandExt},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use ratatui::crossterm::terminal;

use super::{
    create_socket_dir,
    input::{self, Input},
    proto::{Reply, Request},
    saved_path, socket_path,
};
use crate::{state_dir, Result};

/// 終えるときに端末を元に戻す。エージェントが変えたモードもここで戻す
const RESTORE: &[u8] =
    b"\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1l\x1b>\x1b[0m\x1b[?25h\x1b[?1049l";

/// raw モードに入る前の端末の設定。シグナルを受けたときにも戻せるよう、静的に持つ
static ORIGINAL: OnceLock<libc::termios> = OnceLock::new();

/// 端末を元に戻したか。戻すのは1回だけにする。2回目の代替画面の解除でカーソルが動く端末がある
static LEFT: AtomicBool = AtomicBool::new(false);

/// Alt+q で切り離した。デーモンからの返事を待たずに読み取りを止めるので、接続が切れたのと見分けるために使う
static DETACHED: AtomicBool = AtomicBool::new(false);

/// fresh なら、前回のエージェントを戻さずに1体だけで始める
pub fn run(fresh: bool) -> Result {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("flock tui must be run in a terminal".into());
    }
    if fresh {
        if UnixStream::connect(socket_path()).is_ok() {
            return Err("flock tui is running; quit all its agents before starting fresh".into());
        }
        let saved = saved_path();
        if saved.exists() {
            fs::remove_file(&saved).map_err(|e| format!("{}: {e}", saved.display()))?;
        }
    }
    let (cols, rows) =
        terminal::size().map_err(|e| format!("cannot get the terminal size: {e}"))?;
    let cwd = env::current_dir().map_err(|e| format!("cannot get the current folder: {e}"))?;
    let stream = connect()?;
    // デーモンが読まなくても入力のスレッドが止まらず、Alt+q に気づけるようにする
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let clone = || {
        stream
            .try_clone()
            .map_err(|e| format!("cannot use the connection to the flock daemon: {e}"))
    };
    // 入力と大きさの変更を別々のスレッドから送るので、1件ずつ書くようまとめる
    let writer = Arc::new(Mutex::new(clone()?));
    let mut reader = clone()?;
    let closer = clone()?;

    let _raw = RawMode::enter()?;
    send(
        &writer,
        &Request::Hello {
            rows,
            cols,
            cwd: cwd.display().to_string(),
        },
    )
    .map_err(|e| format!("cannot talk to the flock daemon: {e}"))?;

    let input = Arc::clone(&writer);
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            for key in input::split(&buf[..n]) {
                match key {
                    // デーモンが詰まっていても抜けられるよう、切り離しはここで受け持つ
                    Input::Alt('q') => {
                        DETACHED.store(true, Ordering::SeqCst);
                        let _ = closer.shutdown(Shutdown::Both);
                        return;
                    }
                    Input::Alt(c) => {
                        let _ = send(&input, &Request::Alt(c));
                    }
                    // 送れなかった入力は捨てる。接続が切れていれば読み取り側が終える
                    Input::Bytes(bytes) => {
                        let _ = send(&input, &Request::Input(bytes));
                    }
                }
            }
        }
    });
    // 端末の大きさが変わったことを知らせる。シグナルを受けずに定期的に見る
    thread::spawn(move || {
        let mut last = (cols, rows);
        loop {
            thread::sleep(Duration::from_millis(100));
            let Ok(size) = terminal::size() else {
                continue;
            };
            if size != last {
                last = size;
                let resize = Request::Resize {
                    rows: size.1,
                    cols: size.0,
                };
                if send(&writer, &resize).is_err() {
                    return;
                }
            }
        }
    });

    let mut stdout = io::stdout();
    loop {
        match Reply::read(&mut reader) {
            Ok(Reply::Output(bytes)) => {
                let _ = stdout.write_all(&bytes);
                let _ = stdout.flush();
            }
            Ok(Reply::Detached) => return detached(),
            Ok(Reply::Exited) => return Ok(()),
            Ok(Reply::Error(message)) => return Err(message),
            Err(_) if DETACHED.load(Ordering::SeqCst) => return detached(),
            Err(_) => return Err("lost the connection to the flock daemon".into()),
        }
    }
}

fn send(writer: &Mutex<UnixStream>, request: &Request) -> io::Result<()> {
    let mut stream = writer.lock().unwrap_or_else(|e| e.into_inner());
    request.write(&mut *stream)
}

fn detached() -> Result {
    // 画面を戻してから出す
    RawMode::leave();
    eprintln!("flock: detached; run flock tui to reattach");
    Ok(())
}

/// raw モードと代替画面。抜けるとき（Drop・シグナル）に端末を元に戻す
struct RawMode;

impl RawMode {
    fn enter() -> Result<RawMode> {
        let mut termios = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut termios) } != 0 {
            return Err(format!(
                "cannot read the terminal settings: {}",
                io::Error::last_os_error()
            ));
        }
        let _ = ORIGINAL.set(termios);
        let mut raw = termios;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err(format!(
                "cannot change the terminal settings: {}",
                io::Error::last_os_error()
            ));
        }
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            unsafe {
                libc::signal(
                    signal,
                    on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
                )
            };
        }
        let mut stdout = io::stdout();
        // ホイールで遡れるよう、マウスの操作を SGR 形式で報告させる。
        // 押したまま動かした分も報告させ、マウスを使うエージェント（既定の Claude Code）のドラッグ選択に渡す
        let _ = stdout.write_all(b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        let _ = stdout.flush();
        Ok(RawMode)
    }

    /// 何度呼んでもよい。シグナルの中からも呼ぶので、使うのは write と tcsetattr だけにする
    fn leave() {
        if LEFT.swap(true, Ordering::SeqCst) {
            return;
        }
        unsafe {
            libc::write(libc::STDOUT_FILENO, RESTORE.as_ptr().cast(), RESTORE.len());
            if let Some(original) = ORIGINAL.get() {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, original);
            }
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        RawMode::leave();
    }
}

extern "C" fn on_signal(signal: libc::c_int) {
    RawMode::leave();
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// デーモンにつなぐ。動いていなければ起動して、つなげるようになるまで待つ
fn connect() -> Result<UnixStream> {
    // 他のユーザーが用意したソケットにつないで、キー入力を渡してしまわないよう、先にフォルダを確かめる
    create_socket_dir()?;
    let path = socket_path();
    if let Ok(stream) = UnixStream::connect(&path) {
        return Ok(stream);
    }
    let dir = state_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))
        .map_err(|e| format!("{}: {e}", dir.join("daemon.log").display()))?;
    let exe = env::current_exe().map_err(|e| format!("cannot find the flock command: {e}"))?;
    let mut command = Command::new(exe);
    command
        .arg("tui-daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    // 端末を閉じてもデーモンが止まらないよう、端末から切り離す
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .map_err(|e| format!("cannot start the flock daemon: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(&path) {
            return Ok(stream);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "the flock daemon did not start; see {}",
        dir.join("daemon.log").display()
    ))
}
