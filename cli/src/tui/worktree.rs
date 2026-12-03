//! 新しいエージェントのための git worktree。リポジトリの隣の `<リポジトリ名>-worktrees/<ブランチ>` に置く
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::Result;

/// cwd のリポジトリに branch の worktree を用意して、そのフォルダを返す。
/// すでにあればそのまま使う。ブランチがなければ今の HEAD から作る
pub fn prepare(cwd: &Path, branch: &str) -> Result<PathBuf> {
    git(cwd, &["check-ref-format", "--branch", branch])
        .map_err(|_| format!("{branch}: not a valid branch name"))?;
    // worktree の中から作っても同じ置き場所になるよう、本体のリポジトリを基準にする
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(|_| format!("{}: not in a git repository", cwd.display()))?;
    let main = Path::new(&common)
        .parent()
        .ok_or("cannot find the repository folder")?;
    let path = path_for(main, branch).ok_or("cannot find the repository folder")?;
    if path.is_dir() {
        return Ok(path);
    }
    let path_arg = path.to_string_lossy();
    let exists = git(
        main,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();
    if exists {
        git(main, &["worktree", "add", &path_arg, branch])?;
    } else {
        git(main, &["worktree", "add", "-b", branch, &path_arg])?;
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

/// git を動かし、標準出力の1行目を返す。失敗したら標準エラーの1行目
fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let first = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    if out.status.success() {
        Ok(first(&out.stdout))
    } else {
        Err(first(&out.stderr))
    }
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
        assert_eq!(git(&a, &["branch", "--show-current"]).unwrap(), "feature/a");
        assert_eq!(prepare(&a, "feature/a").unwrap(), a);
        let b = prepare(&a, "b").unwrap();
        assert_eq!(b, root.join("repo-worktrees/b").canonicalize().unwrap());
        assert!(prepare(&repo, "bad..name").is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
