//! Claude Code と Antigravity CLI のフックから呼び、エージェントの状態を flock のデーモンへ送る。
//! flock の外で動いているエージェントでは何もしない。フックを止めないよう、失敗はすべて無視する
use std::{
    env, fs,
    io::{self, Read},
    path::PathBuf,
    process,
    time::{Duration, SystemTime},
};

use serde_json::{json, Value};

use crate::{state_dir, tui};

/// 詳細のファイルを残す期間
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

pub fn run(state: &str) {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);
    let input: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let input = if input.get("conversationId").is_some() {
        // Antigravity CLI はフックの出力を JSON として読む
        println!("{{}}");
        from_antigravity(&input)
    } else {
        input
    };
    // デーモンがエージェントを起動するときに渡す番号
    let Some(agent) = env::var("FLOCK_PANE_ID").ok().and_then(|v| v.parse().ok()) else {
        return;
    };
    let now = Local::now();
    let summary = summary(&input);
    let content = match &summary {
        Some(_) => Some(detail(&input)),
        // 応答が終わったら、ユーザーに打ってもらうコマンドをログでコピーできるよう書き出す
        None if state == "stop" => {
            let blocks = commands(&last_reply(&input));
            (!blocks.is_empty()).then(|| json!(blocks).to_string())
        }
        None => None,
    };
    let file = content
        .and_then(|content| write_detail(&content, &now))
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    tui::report(tui::Report {
        agent,
        state: state.to_owned(),
        // 会話の ID。flock を起動し直したときに、この会話の続きから起動する
        session: str(&input["session_id"]).to_owned(),
        time: now.clock(),
        file,
        summary: summary.unwrap_or_default(),
    });
}

/// Antigravity CLI のフックの入力を Claude Code の形に読み替える。
/// 会話の ID は、復元のときにどちらで開くか分かるよう `agy:` を付ける
fn from_antigravity(input: &Value) -> Value {
    let mut out = json!({ "session_id": format!("agy:{}", str(&input["conversationId"])) });
    if let Some(tool) = input.get("toolCall") {
        out["hook_event_name"] = json!("PostToolUse");
        out["tool_name"] = tool["name"].clone();
        out["tool_input"] = tool["args"].clone();
    } else if input["invocationNum"].as_u64() == Some(0) {
        // 指示を受けて最初にモデルを呼ぶとき
        out["hook_event_name"] = json!("UserPromptSubmit");
        out["prompt"] = input["lastUserInput"].clone();
    }
    out
}

/// ログに出す1行。指示なら1行目、ツールなら名前と対象（ファイル名やコマンド）、許可待ちならその文言
fn summary(input: &Value) -> Option<String> {
    match input["hook_event_name"].as_str()? {
        "UserPromptSubmit" => Some(format!("> {}", line(str(&input["prompt"])))),
        "PostToolUse" => {
            let tool_input = &input["tool_input"];
            let target = match ["file_path", "notebook_path", "Path", "AbsolutePath", "TargetFile"]
                .iter()
                .find_map(|key| tool_input[key].as_str())
            {
                Some(path) => path.rsplit('/').next().unwrap_or(path).to_owned(),
                None => ["command", "pattern", "url", "description", "CommandLine", "Query", "Url"]
                    .iter()
                    .find_map(|key| tool_input[key].as_str())
                    .map(line)
                    .unwrap_or_default(),
            };
            Some(format!("{} {target}", str(&input["tool_name"])).trim_end().to_owned())
        }
        "Notification" => Some(line(str(&input["message"]))),
        _ => None,
    }
}

/// ログに展開して出す詳細。指示は全文、ツールは入力のすべてと結果の先頭
fn detail(input: &Value) -> String {
    match input["hook_event_name"].as_str() {
        Some("UserPromptSubmit") => str(&input["prompt"]).to_owned(),
        Some("PostToolUse") => {
            let mut out = format!("{}\n\n", str(&input["tool_name"]));
            for (key, value) in input["tool_input"].as_object().into_iter().flatten() {
                out += &format!("[{key}]\n{}\n\n", text(value));
            }
            let response: String = result(&input["tool_response"]).chars().take(4000).collect();
            out + &response
        }
        _ => str(&input["message"]).to_owned(),
    }
}

/// 最後の応答の本文。Stop の入力に無ければ、会話の記録の末尾から最後の指示やツールの結果より後の本文を集める
fn last_reply(input: &Value) -> String {
    if let Some(text) = input["last_assistant_message"].as_str() {
        return text.to_owned();
    }
    let Ok(transcript) = fs::read_to_string(str(&input["transcript_path"])) else {
        return String::new();
    };
    let mut texts = Vec::new();
    for line in transcript.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match entry["type"].as_str() {
            Some("user") => break,
            Some("assistant") => {
                for part in entry["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .rev()
                {
                    if part["type"] == "text" {
                        texts.push(str(&part["text"]).to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    texts.reverse();
    texts.join("\n")
}

/// 本文のコードブロックのうち、シェルで打つもの（言語がシェルか書かれていないもの）の中身
fn commands(text: &str) -> Vec<String> {
    const SHELLS: [&str; 7] = ["", "sh", "bash", "zsh", "fish", "shell", "console"];
    let mut blocks = Vec::new();
    let mut open: Option<(usize, String, bool, Vec<&str>)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        match &mut open {
            None => {
                if let Some(info) = trimmed.strip_prefix("```") {
                    let fence = 3 + info.chars().take_while(|c| *c == '`').count();
                    let lang = info
                        .trim_start_matches('`')
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    open = Some((
                        indent,
                        "`".repeat(fence),
                        SHELLS.contains(&lang),
                        Vec::new(),
                    ));
                }
            }
            Some((fence_indent, fence, shell, lines)) => {
                if trimmed.starts_with(fence.as_str())
                    && trimmed.trim_end().chars().all(|c| c == '`')
                {
                    if *shell && lines.iter().any(|l| !l.trim().is_empty()) {
                        blocks.push(lines.join("\n"));
                    }
                    open = None;
                } else {
                    // リストの中のブロックは、柵と同じだけ字下げされているので外す
                    let cut = line.len() - line.trim_start().len();
                    lines.push(&line[cut.min(*fence_indent)..]);
                }
            }
        }
    }
    blocks
}

fn write_detail(content: &str, now: &Local) -> Option<PathBuf> {
    let dir = state_dir().join("events");
    fs::create_dir_all(&dir).ok()?;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
    let path = dir.join(format!("{}-{}.txt", now.stamp(), process::id()));
    fs::write(&path, content).ok()?;
    Some(path)
}

/// ツールの結果。Bash の stdout のように項目に分かれているものは、改行が読めるよう項目ごとに出す。
/// 空や false の項目は何も起きなかったことを表すので省く
fn result(value: &Value) -> String {
    let Some(fields) = value.as_object() else {
        return format!("[result]\n{}", text(value));
    };
    fields
        .iter()
        .filter(|(_, v)| !matches!(v, Value::Null | Value::Bool(false)) && *v != "")
        .map(|(key, v)| format!("[result.{key}]\n{}", text(v)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn str(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 1行目だけを、タブ区切りの邪魔にならない形で
fn line(s: &str) -> String {
    s.lines()
        .next()
        .unwrap_or_default()
        .replace('\t', " ")
        .chars()
        .take(200)
        .collect()
}

/// 端末のタイムゾーンでの時刻
pub struct Local(libc::tm);

impl Local {
    fn now() -> Local {
        // SAFETY: time は引数が null なら戻り値で返すだけ
        Local::at(unsafe { libc::time(std::ptr::null_mut()) })
    }

    /// UNIX 時刻（秒）から
    pub fn at(time: libc::time_t) -> Local {
        // SAFETY: localtime_r は渡した tm に書き込むだけ
        unsafe {
            let mut tm = std::mem::zeroed();
            libc::localtime_r(&time, &mut tm);
            Local(tm)
        }
    }

    fn clock(&self) -> String {
        format!("{:02}:{:02}", self.0.tm_hour, self.0.tm_min)
    }

    /// 月/日 時:分
    pub fn date_clock(&self) -> String {
        format!("{:02}/{:02} {}", self.0.tm_mon + 1, self.0.tm_mday, self.clock())
    }

    fn stamp(&self) -> String {
        let t = &self.0;
        format!(
            "{}{:02}{:02}{:02}{:02}{:02}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min,
            t.tm_sec
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ログの1行は指示の1行目とツールの対象() {
        let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": "直して\t欲しい\n2行目"});
        assert_eq!(summary(&prompt).unwrap(), "> 直して 欲しい");
        let edit = json!({"hook_event_name": "PostToolUse", "tool_name": "Edit", "tool_input": {"file_path": "/a/main.rs"}});
        assert_eq!(summary(&edit).unwrap(), "Edit main.rs");
        let bash = json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test\nls"}});
        assert_eq!(summary(&bash).unwrap(), "Bash cargo test");
        let todo = json!({"hook_event_name": "PostToolUse", "tool_name": "TodoWrite", "tool_input": {"todos": []}});
        assert_eq!(summary(&todo).unwrap(), "TodoWrite");
        assert_eq!(summary(&json!({"hook_event_name": "Stop"})), None);
    }

    #[test]
    fn コピーするのはシェルのコードブロックの中身だけ() {
        let text = "打ってください\n\n```sh\nbrew install a \\\n  --b\n```\n\n```rust\nfn main() {}\n```\n\n1. 次に\n   ```\n   ! gh auth login\n   ```";
        assert_eq!(
            commands(text),
            ["brew install a \\\n  --b", "! gh auth login"]
        );
        assert!(commands("```sh\n\n```").is_empty());
    }

    #[test]
    fn 最後の応答は会話の記録の最後の指示より後の本文() {
        let path = std::env::temp_dir().join(format!("flock-transcript-{}.jsonl", process::id()));
        let lines = [
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "前の応答"}]}}),
            json!({"type": "user", "message": {"content": "指示"}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "A"}, {"type": "tool_use"}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "B"}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "C"}]}}),
            json!({"type": "system"}),
        ];
        let body: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        fs::write(&path, body.join("\n")).unwrap();
        let reply = last_reply(&json!({"transcript_path": path}));
        let _ = fs::remove_file(&path);
        assert_eq!(reply, "B\nC");
        assert_eq!(last_reply(&json!({"last_assistant_message": "D"})), "D");
    }

    #[test]
    fn 詳細はツールの入力を順に並べ結果を続ける() {
        let edit = json!({
            "hook_event_name": "PostToolUse", "tool_name": "Edit",
            "tool_input": {"file_path": "/a/main.rs", "old_string": "a\nb"},
            "tool_response": {"stdout": "a\nb", "stderr": "", "interrupted": false}
        });
        assert_eq!(
            detail(&edit),
            "Edit\n\n[file_path]\n/a/main.rs\n\n[old_string]\na\nb\n\n[result.stdout]\na\nb"
        );
    }

    #[test]
    fn antigravity_の入力は指示とツールに読み替える() {
        let prompt = from_antigravity(&json!({"conversationId": "c1", "invocationNum": 0, "lastUserInput": "直して"}));
        assert_eq!(prompt["session_id"], "agy:c1");
        assert_eq!(summary(&prompt).unwrap(), "> 直して");
        let again = from_antigravity(&json!({"conversationId": "c1", "invocationNum": 1, "lastUserInput": "直して"}));
        assert_eq!(summary(&again), None);
        let read = from_antigravity(&json!({"conversationId": "c1", "toolCall": {"name": "read_file", "args": {"Path": "/a/main.rs"}}}));
        assert_eq!(summary(&read).unwrap(), "read_file main.rs");
    }
}
