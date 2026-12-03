//! エージェントの種類と状態、デーモンを起動し直したときに戻すための書き出し
use std::path::PathBuf;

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
    fn 次と前は端で反対側に回る() {
        assert_eq!(neighbor(3, 2, 1), 0);
        assert_eq!(neighbor(3, 0, -1), 2);
        assert_eq!(neighbor(0, 0, 1), 0);
    }
}
