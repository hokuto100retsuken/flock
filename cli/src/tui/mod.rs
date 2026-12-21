//! デーモンがエージェントの端末を持ち、クライアントが画面を映す
mod agents;
mod client;
mod copy;
mod daemon;
mod diff;
mod input;
mod log;
mod proto;
mod repos;
mod resume;
mod select;
mod term;
mod worktree;

use std::{
    env, fs,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::UnixStream,
    },
    path::PathBuf,
    time::Duration,
};

pub use client::run as client;
pub use daemon::run as daemon;
pub use proto::Report;

/// エージェントのフックから、デーモンへ状態を報告する。フックを止めないよう、失敗は無視する
pub fn report(report: Report) {
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = proto::Request::Report(report).write(&mut stream);
}

/// エージェントの並びの書き出し先。デーモンを起動し直したときに、この並びで会話の続きから戻す
fn saved_path() -> PathBuf {
    crate::state_dir().join("tui.agents")
}

/// ソケットのパスは 104 バイトほどまでしか使えないので、XDG の置き場所ではなく /tmp に置く。
/// FLOCK_SOCKET で差し替えられる
fn socket_path() -> PathBuf {
    if let Some(path) = env::var_os("FLOCK_SOCKET") {
        return PathBuf::from(path);
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/flock-{uid}/daemon.sock"))
}

/// ソケットを置くフォルダを、自分だけが読み書きできるように作る
fn create_socket_dir() -> crate::Result {
    let path = socket_path();
    // フォルダのないパスを渡されたときは、今いるフォルダに置く
    let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(());
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    // /tmp は誰でも書けるので、他のユーザーが先に作ったフォルダに偽のソケットを置かれていないか確かめる
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let uid = unsafe { libc::getuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a folder only you can access",
            dir.display()
        ));
    }
    Ok(())
}
