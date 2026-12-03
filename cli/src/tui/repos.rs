//! 新しいエージェントを起動するリポジトリを選ぶ。打った文字で絞り込み、上下で選ぶ
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use super::input::{self, Key};

/// 候補と、一覧で相対のパスで出す基準のフォルダを読む。ghq があればその一覧、なければ最近の会話のフォルダ。
/// ghq は時間がかかることがあるので別のスレッドから呼ぶ
pub fn load() -> (Option<PathBuf>, Vec<PathBuf>) {
    let ghq = |args: &[&str]| {
        Command::new("ghq")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    match ghq(&["list", "-p"]) {
        Some(list) => {
            let root = ghq(&["root"]).map(|r| PathBuf::from(r.trim()));
            (root, list.lines().map(PathBuf::from).collect())
        }
        None => {
            let repos = crate::history::recent()
                .into_iter()
                .map(|e| main_repo(Path::new(&e.cwd)))
                .collect();
            (None, repos)
        }
    }
}

/// worktree の中なら本体のリポジトリ、そうでなければそのまま。
/// worktree の .git は「gitdir: <本体>/.git/worktrees/<名前>」と書かれたファイル
pub fn main_repo(cwd: &Path) -> PathBuf {
    let main = fs::read_to_string(cwd.join(".git"))
        .ok()
        .and_then(|pointer| {
            let dir = PathBuf::from(pointer.strip_prefix("gitdir:")?.trim());
            let git = dir.parent()?.parent()?;
            (git.file_name()? == ".git").then(|| git.parent().map(Path::to_path_buf))?
        });
    main.unwrap_or_else(|| cwd.to_path_buf())
}

pub enum Action {
    None,
    Cancel,
    Choose(PathBuf),
}

pub struct Picker {
    /// 今のフォルダと動いているエージェントのリポジトリ。読み込みを待たずに出す
    first: Vec<PathBuf>,
    /// ghq などから読んだ候補。読み込み中は None
    loaded: Option<Vec<PathBuf>>,
    pub query: String,
    selected: usize,
    /// 一覧で短く見せるため、この下は相対のパスで出す
    root: Option<PathBuf>,
}

impl Picker {
    pub fn new(first: Vec<PathBuf>) -> Picker {
        Picker {
            first,
            loaded: None,
            query: String::new(),
            selected: 0,
            root: None,
        }
    }

    pub fn loaded(&mut self, root: Option<PathBuf>, repos: Vec<PathBuf>) {
        self.root = root;
        self.loaded = Some(repos);
    }

    pub fn is_loading(&self) -> bool {
        self.loaded.is_none()
    }

    /// 候補を表示する名前。ghq の下は「持ち主/名前  ホスト」と、見分けやすい方を先に出す
    pub fn label(&self, path: &Path) -> String {
        if let Some(relative) = self.root.as_ref().and_then(|r| path.strip_prefix(r).ok()) {
            let parts: Vec<String> = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            return match parts.split_first() {
                Some((host, rest)) if !rest.is_empty() => format!("{}  {host}", rest.join("/")),
                _ => relative.display().to_string(),
            };
        }
        let home = crate::home();
        match path.strip_prefix(&home) {
            Ok(relative) => format!("~/{}", relative.display()),
            Err(_) => path.display().to_string(),
        }
    }

    /// 絞り込んだ候補。重ねて出さない。打ったものがフォルダのパスなら、それを先頭に出す
    pub fn filtered(&self) -> Vec<PathBuf> {
        let query = self.query.to_lowercase();
        let mut out: Vec<PathBuf> = Vec::new();
        if let Some(path) = typed_path(&self.query) {
            out.push(path);
        }
        let all = self.first.iter().chain(self.loaded.iter().flatten());
        for path in all {
            if !out.contains(path) && self.label(path).to_lowercase().contains(&query) {
                out.push(path.clone());
            }
        }
        out
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// 決めるか閉じたら、その後に続けて届いた入力を一緒に返す
    pub fn keys<'a>(&mut self, mut bytes: &'a [u8]) -> (Action, &'a [u8]) {
        loop {
            let before = self.query.clone();
            let (key, rest) = input::edit_line(&mut self.query, bytes);
            if self.query != before {
                self.selected = 0;
            }
            match key {
                None => return (Action::None, rest),
                Some(Key::Up) => self.selected = self.selected.saturating_sub(1),
                Some(Key::Down) => {
                    let last = self.filtered().len().saturating_sub(1);
                    self.selected = (self.selected + 1).min(last);
                }
                Some(Key::Cancel) => return (Action::Cancel, rest),
                Some(Key::Enter) => {
                    let chosen = self.filtered().into_iter().nth(self.selected);
                    return match chosen {
                        Some(path) => (Action::Choose(path), rest),
                        None => (Action::None, rest),
                    };
                }
            }
            bytes = rest;
        }
    }
}

/// / や ~ で始まり、あるフォルダを指していればそのパス
fn typed_path(query: &str) -> Option<PathBuf> {
    let path = match query.strip_prefix("~/") {
        Some(rest) => crate::home().join(rest),
        None if query.starts_with('/') => PathBuf::from(query),
        None => return None,
    };
    path.is_dir().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker() -> Picker {
        let mut p = Picker::new(vec!["/src/github.com/me/flock".into()]);
        p.loaded(
            Some("/src".into()),
            vec![
                "/src/github.com/me/flock".into(),
                "/src/github.com/co/shop".into(),
                "/src/github.com/co/shop-api".into(),
            ],
        );
        p
    }

    #[test]
    fn 今のフォルダを先頭に_重ねずに出し_打った文字で絞り込む() {
        let mut p = picker();
        assert_eq!(p.filtered().len(), 3);
        assert_eq!(p.label(&p.filtered()[0]), "me/flock  github.com");
        p.keys(b"SHOP");
        let labels: Vec<String> = p.filtered().iter().map(|f| p.label(f)).collect();
        assert_eq!(labels, ["co/shop  github.com", "co/shop-api  github.com"]);
    }

    #[test]
    fn 上下で選んでenterで決め_残りの入力を返す() {
        let mut p = picker();
        let (action, rest) = p.keys(b"\x1b[B\x1b[B\x1b[A\rfeat");
        let Action::Choose(path) = action else {
            panic!("not chosen");
        };
        assert_eq!(
            (path, rest),
            (PathBuf::from("/src/github.com/co/shop"), &b"feat"[..])
        );
    }

    #[test]
    fn 打ったパスがフォルダならそれを選べる() {
        let mut p = picker();
        p.keys(b"/tmp");
        assert_eq!(p.filtered(), [PathBuf::from("/tmp")]);
    }

    #[test]
    fn worktreeの中なら本体のリポジトリ() {
        let root = std::env::temp_dir().join(format!("flock-repos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("wt")).unwrap();
        let gitdir = root.join("app/.git/worktrees/wt");
        fs::write(
            root.join("wt/.git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        let main = main_repo(&root.join("wt"));
        let plain = main_repo(&root.join("app"));
        let _ = fs::remove_dir_all(&root);
        assert_eq!((main, plain), (root.join("app"), root.join("app")));
    }
}
