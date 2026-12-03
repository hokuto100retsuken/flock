mod history;
mod hook;
mod setup;
mod tui;

use std::{env, path::PathBuf, process::ExitCode};

const USAGE: &str = "\
Usage:
  flock              start; reattach if running, or reopen the previous agents with their conversations
  flock --fresh      start with a single agent instead of reopening the previous agents
  flock history      list recent Claude Code and Antigravity conversations
  flock setup        add the hooks that report the agents' state to flock to your Claude Code and Antigravity CLI settings
  flock hook STATE   called from the agent's hooks (working|blocked|stop|idle|end)";

type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None => tui::client(false),
        Some("--fresh") => tui::client(true),
        Some("history") => history::run(),
        Some("setup") => setup::run(),
        // クライアントが裏で起動する
        Some("daemon") => tui::daemon(),
        Some("hook") => {
            hook::run(args.get(1).map(String::as_str).unwrap_or_default());
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("flock: {e}");
            ExitCode::FAILURE
        }
    }
}

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// エージェントの並び、フックが書くログの詳細、デーモンのログの置き場所。
/// XDG_STATE_HOME がなければ HOME からの既定
fn state_dir() -> PathBuf {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/state"))
        .join("flock")
}
