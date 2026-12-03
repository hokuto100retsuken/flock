//! エージェントの種類と状態、デーモンを起動し直したときに戻すための書き出し
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Claude,
    Antigravity,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Claude, Kind::Antigravity];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Claude => "Claude Code",
            Kind::Antigravity => "Antigravity",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Kind::Claude => "claude",
            Kind::Antigravity => "agy",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// 起動するコマンド。会話の ID があればその続きから始める。
    /// Antigravity CLI の会話の ID には、フックが `agy:` を付けている
    pub fn command(self, claude: &[String], session: Option<&str>) -> Vec<String> {
        let mut command = match self {
            Kind::Claude => claude.to_vec(),
            Kind::Antigravity => vec!["agy".into()],
        };
        if let Some(session) = session {
            match self {
                Kind::Claude => command.extend(["--resume".into(), session.into()]),
                Kind::Antigravity => command.extend([
                    "--conversation".into(),
                    session.strip_prefix("agy:").unwrap_or(session).into(),
                ]),
            }
        }
        command
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Working,
    Blocked,
    /// 見ていない間に終わった
    Done,
    Idle,
}

impl Status {
    /// フックの報告を受けた後の状態。viewing は今その画面を映しているか
    pub fn after(self, report: &str, viewing: bool) -> Status {
        match report {
            "working" => Status::Working,
            "blocked" => Status::Blocked,
            "idle" => Status::Idle,
            // 見ている最中に終わったものは「見ていない間に終わった」にしない
            "stop" if viewing => Status::Idle,
            "stop" => Status::Done,
            // end は /clear でも届き、その後も同じエージェントが動き続ける
            _ => self,
        }
    }
}

/// 起動し直したときに戻すエージェント1体分
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub name: String,
    pub cwd: PathBuf,
    pub kind: Kind,
    pub session: Option<String>,
}

/// 1行に1体「名前 タブ フォルダ タブ 種類 タブ 会話の ID」
pub fn save(agents: &[Saved]) -> String {
    agents
        .iter()
        .map(|a| {
            format!(
                "{}\t{}\t{}\t{}\n",
                a.name.replace(['\t', '\n', '\r'], " "),
                a.cwd.display(),
                a.kind.as_str(),
                a.session.as_deref().unwrap_or_default()
            )
        })
        .collect()
}

pub fn load(saved: &str) -> Vec<Saved> {
    saved
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let (name, cwd, kind) = (fields.next()?, fields.next()?, fields.next()?);
            let session = fields.next().filter(|s| !s.is_empty());
            Some(Saved {
                name: name.to_owned(),
                cwd: PathBuf::from(cwd),
                kind: Kind::parse(kind)?,
                session: session.map(str::to_owned),
            })
        })
        .collect()
}

/// cwd が属するリポジトリで今チェックアウトしているブランチ。ブランチでなければコミットの頭7桁。
/// 描き直しのたびに呼べるよう、git を起動せず .git/HEAD を読む
pub fn branch_of(cwd: &Path) -> Option<String> {
    let dot_git = cwd
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|g| g.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        // worktree や submodule では .git は「gitdir: 本当の置き場所」と書かれたファイル
        let pointer = fs::read_to_string(&dot_git).ok()?;
        let dir = pointer.strip_prefix("gitdir:")?.trim();
        dot_git.parent()?.join(dir)
    };
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref: refs/heads/") {
        Some(branch) => Some(branch.to_owned()),
        None => Some(head.chars().take(7).collect()),
    }
}

/// エージェントが端末に付けたタイトルから、先頭の状態の印（Claude Code の ✳ やスピナー）を除いた題
pub fn topic(title: &str) -> &str {
    let title = title.trim();
    match title.split_once(' ') {
        Some((mark, rest))
            if mark.chars().count() == 1 && !mark.chars().all(char::is_alphanumeric) =>
        {
            rest.trim()
        }
        _ => title,
    }
}

/// len 体の並びで、current から step 個先。端まで行ったら反対側に回る
pub fn neighbor(len: usize, current: usize, step: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (current as isize + step).rem_euclid(len as isize) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 書き出した並びを読み戻せる() {
        let agents = vec![
            Saved {
                name: "flock".into(),
                cwd: "/src/flock".into(),
                kind: Kind::Claude,
                session: Some("abc".into()),
            },
            Saved {
                name: "web".into(),
                cwd: "/src/web".into(),
                kind: Kind::Antigravity,
                session: None,
            },
        ];
        assert_eq!(load(&save(&agents)), agents);
    }

    #[test]
    fn 会話があれば続きから起動する() {
        let claude = ["claude".to_owned()];
        assert_eq!(
            Kind::Claude.command(&claude, Some("abc")),
            ["claude", "--resume", "abc"]
        );
        assert_eq!(
            Kind::Antigravity.command(&claude, Some("agy:c1")),
            ["agy", "--conversation", "c1"]
        );
        assert_eq!(Kind::Claude.command(&claude, None), ["claude"]);
    }

    #[test]
    fn 見ている最中に終わったものはdoneにしない() {
        assert_eq!(Status::Working.after("stop", true), Status::Idle);
        assert_eq!(Status::Working.after("stop", false), Status::Done);
        assert_eq!(Status::Blocked.after("end", false), Status::Blocked);
    }

    #[test]
    fn 題は先頭の状態の印を除く() {
        assert_eq!(topic("✳ Fix login"), "Fix login");
        assert_eq!(topic("⠐ ログを直す"), "ログを直す");
        assert_eq!(topic("Claude Code"), "Claude Code");
        assert_eq!(topic("a b"), "a b");
    }

    #[test]
    fn ブランチはworktreeの中でも読める() {
        let root = std::env::temp_dir().join(format!("flock-branch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("repo/.git")).unwrap();
        fs::create_dir_all(root.join("repo/sub")).unwrap();
        fs::write(root.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(root.join("repo/.git/worktrees/wt")).unwrap();
        fs::write(
            root.join("repo/.git/worktrees/wt/HEAD"),
            "0123456789abcdef\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("wt")).unwrap();
        fs::write(root.join("wt/.git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
        let main = branch_of(&root.join("repo/sub"));
        let wt = branch_of(&root.join("wt"));
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            (main.as_deref(), wt.as_deref()),
            (Some("main"), Some("0123456"))
        );
    }

    #[test]
    fn 次と前は端で反対側に回る() {
        assert_eq!(neighbor(3, 2, 1), 0);
        assert_eq!(neighbor(3, 0, -1), 2);
        assert_eq!(neighbor(0, 0, 1), 0);
    }
}
