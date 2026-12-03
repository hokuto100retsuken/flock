//! zellij を使わない flock。デーモンがエージェントの端末を持ち、クライアントが画面を映す
mod client;
mod daemon;
mod input;
mod proto;
mod term;

use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
};

pub use client::run as client;
pub use daemon::run as daemon;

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
