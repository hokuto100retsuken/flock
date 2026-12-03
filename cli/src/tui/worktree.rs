//! 新しいエージェントのための git worktree。リポジトリの隣の `<リポジトリ名>-worktrees/<ブランチ>` に置く
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::Result;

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
