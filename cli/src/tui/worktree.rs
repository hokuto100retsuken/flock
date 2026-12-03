//! 新しいエージェントのための git worktree。リポジトリの隣の `<リポジトリ名>-worktrees/<ブランチ>` に置く
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{history::project_dir, Result};

/// cwd のリポジトリに branch の worktree を用意して、そのフォルダを返す。
/// すでに worktree があればそのまま使う。ブランチがなければ cwd の HEAD から作る
pub fn prepare(cwd: &Path, branch: &str) -> Result<PathBuf> {
    // @ や @{-1} は check-ref-format を通るが、ブランチの名前として作れない
    if branch.contains('@') {
        return Err(format!("{branch}: not a valid branch name"));
    }
    git(cwd, &["check-ref-format", "--branch", branch])?;
    let worktrees = git(cwd, &["worktree", "list", "--porcelain"])?;
    // 先頭が本体。worktree や submodule の中から作っても、本体の隣に置く
    let main = worktrees
        .lines()
        .find_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
        .ok_or("cannot find the repository folder")?;
    let path = path_for(&main, branch).ok_or("cannot find the repository folder")?;
    let registered = worktrees
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|w| Path::new(w) == path);
    if registered {
        return Ok(path);
    }
    if path.exists() {
        return Err(format!("{} exists and is not a worktree", path.display()));
    }
    let path_arg = path.to_string_lossy();
    let local = format!("refs/heads/{branch}");
    if git(&main, &["rev-parse", "--verify", "--quiet", &local]).is_ok() {
        git(&main, &["worktree", "add", &path_arg, branch])?;
    } else {
        let head = git(cwd, &["rev-parse", "HEAD"])?;
        git(
            &main,
            &["worktree", "add", "-b", branch, &path_arg, head.trim()],
        )?;
    }
    Ok(path)
}

/// worktree へ移した結果
#[derive(Debug, PartialEq)]
pub struct Moved {
    pub path: PathBuf,
    /// 移せたが気をつけてほしいこと（変更を戻せなかったなど）
    pub warning: Option<String>,
    /// 会話を続きから再開できるか。Claude Code は何も送っていない会話を保存しないので、続けられないことがある
    pub resumable: bool,
}

/// 動いていたエージェントを branch の worktree へ移す。cwd のまだコミットしていない変更を持っていき、
/// Claude Code の会話を worktree の側から再開できるようにする
pub fn move_to(cwd: &Path, branch: &str, session: Option<&str>) -> Result<Moved> {
    let path = prepare(cwd, branch)?;
    let mut warning = None;
    if !git(cwd, &["status", "--porcelain"])?.trim().is_empty() {
        let message = format!("flock: move to {branch}");
        git(
            cwd,
            &["stash", "push", "--include-untracked", "-m", &message],
        )?;
        // stash はリポジトリで共有なので、worktree の側で取り出せる
        if let Err(e) = git(&path, &["stash", "pop"]) {
            warning = Some(format!("the changes are left in git stash: {e}"));
        }
    }
    let resumable = match session {
        None => false,
        Some(s) if s.starts_with("agy:") => true,
        Some(session) => {
            let config = std::env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| crate::home().join(".claude"));
            move_conversation(&config, cwd, &path, session)?
        }
    };
    Ok(Moved {
        path,
        warning,
        resumable,
    })
}

/// Claude Code は会話をフォルダごとに分けて置き、別のフォルダからは --resume で開けないので、
/// 会話のファイルを新しいフォルダの置き場所へ移す。写すと Resume の一覧に同じ会話が2つ並ぶ。
/// 会話のファイルがなければ false
fn move_conversation(config: &Path, from: &Path, to: &Path, session: &str) -> Result<bool> {
    let file = format!("{session}.jsonl");
    let source = [from.to_path_buf(), from.canonicalize().unwrap_or_default()]
        .iter()
        .map(|dir| {
            config
                .join("projects")
                .join(project_dir(&dir.to_string_lossy()))
                .join(&file)
        })
        .find(|f| f.is_file());
    let Some(source) = source else {
        return Ok(false);
    };
    let target = config
        .join("projects")
        .join(project_dir(&to.to_string_lossy()));
    std::fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    std::fs::rename(&source, target.join(&file))
        .map(|()| true)
        .map_err(|e| format!("{}: {e}", source.display()))
}

/// main のリポジトリに対する branch の worktree の置き場所
fn path_for(main: &Path, branch: &str) -> Option<PathBuf> {
    let name = main.file_name()?.to_string_lossy();
    Some(
        main.parent()?
            .join(format!("{name}-worktrees"))
            .join(branch),
    )
}

/// git を動かし、標準出力を返す。失敗したら、標準エラーのうち fatal: や error: の行
/// （なければ最後の行）。git は失敗の前に「Preparing worktree」のような経過を出す
fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let line = lines
        .iter()
        .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        .or(lines.last())
        .copied()
        .unwrap_or("git failed");
    Err(line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn 置き場所はリポジトリの隣のworktreesの下() {
        assert_eq!(
            path_for(Path::new("/src/flock"), "feature/a"),
            Some(PathBuf::from("/src/flock-worktrees/feature/a"))
        );
    }

    fn repo(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("flock-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        git(&repo, &[&commit[..], &["commit", "-qm", "a"]].concat()).unwrap();
        repo.canonicalize().unwrap()
    }

    #[test]
    fn まだコミットしていない変更を持って移る() {
        let repo = repo("move");
        fs::write(repo.join("a.txt"), "b\n").unwrap();
        fs::write(repo.join("new.txt"), "n\n").unwrap();
        let Moved { path, warning, .. } = move_to(&repo, "try", None).unwrap();
        let moved = (
            fs::read_to_string(path.join("a.txt")),
            path.join("new.txt").exists(),
        );
        let left = fs::read_to_string(repo.join("a.txt"));
        let _ = fs::remove_dir_all(repo.parent().unwrap());
        assert_eq!(warning, None);
        assert_eq!((moved.0.unwrap().as_str(), moved.1), ("b\n", true));
        assert_eq!(left.unwrap(), "a\n");
    }

    #[test]
    fn 会話のファイルを移した先の置き場所へ移す() {
        let root = std::env::temp_dir().join(format!("flock-conv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let from = root.join("projects").join(project_dir("/src/app"));
        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("s1.jsonl"), "{}\n").unwrap();
        move_conversation(
            &root,
            Path::new("/src/app"),
            Path::new("/src/app-worktrees/try"),
            "s1",
        )
        .unwrap();
        let moved = root
            .join("projects/-src-app-worktrees-try/s1.jsonl")
            .is_file();
        let left = from.join("s1.jsonl").exists();
        let _ = fs::remove_dir_all(&root);
        assert_eq!((moved, left), (true, false));
    }

    #[test]
    fn 会話の置き場所はclaude_codeと同じ名前にする() {
        assert_eq!(
            project_dir("/Users/me/src/my_app.v2"),
            "-Users-me-src-my-app-v2"
        );
    }

    #[test]
    fn ブランチがなければ作り_worktreeの中からでも同じ置き場所を使う() {
        let root = std::env::temp_dir().join(format!("flock-wt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "a",
            ],
        ] {
            git(&repo, args).unwrap();
        }
        let a = prepare(&repo, "feature/a").unwrap();
        assert_eq!(
            a,
            root.join("repo-worktrees/feature/a")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(
            git(&a, &["branch", "--show-current"]).unwrap().trim(),
            "feature/a"
        );
        assert_eq!(prepare(&a, "feature/a").unwrap(), a);
        let b = prepare(&a, "b").unwrap();
        assert_eq!(b, root.join("repo-worktrees/b").canonicalize().unwrap());
        assert!(prepare(&repo, "bad..name").is_err());
        assert!(prepare(&repo, "@").is_err());
        // feature/a の親のフォルダは worktree ではない
        assert!(prepare(&repo, "feature")
            .unwrap_err()
            .contains("is not a worktree"));
        // 本体のブランチと同じ名前は、git のエラーをそのまま伝える
        assert!(prepare(&a, "main").unwrap_err().starts_with("fatal:"));
        let _ = fs::remove_dir_all(&root);
    }
}
