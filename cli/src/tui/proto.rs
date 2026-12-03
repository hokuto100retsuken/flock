//! クライアントとデーモンがソケットでやりとりするメッセージ。
//! 1件は「種類 1バイト・長さ 4バイト（ビッグエンディアン）・中身」で送る
use std::io::{self, Read, Write};

/// クライアントからデーモンへ
#[derive(Debug, PartialEq)]
pub enum Request {
    /// つないだ直後に1回だけ送る。cwd は新しいエージェントを起動するフォルダ
    Hello {
        rows: u16,
        cols: u16,
        cwd: String,
    },
    /// キーボードから読んだバイト列。そのまま送る
    Input(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
    },
    /// flock が受け持つ Alt キー（Alt+q はクライアントが受け持つので来ない）
    Alt(char),
    /// エージェントのフックからの報告。agent は起動時に FLOCK_PANE_ID で渡した番号
    Report(Report),
}

#[derive(Debug, PartialEq, Default)]
pub struct Report {
    pub agent: u32,
    /// working / blocked / stop / idle / end
    pub state: String,
    /// 会話の ID。分からなければ空
    pub session: String,
    pub time: String,
    /// ログの行の詳細を書いたファイル。なければ空
    pub file: String,
    /// ログの1行
    pub summary: String,
}

/// デーモンからクライアントへ
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// 端末にそのまま書くバイト列
    Output(Vec<u8>),
    /// 別のクライアントがつないだので切り離した。エージェントは動き続ける
    Detached,
    /// エージェントがすべて終わり、デーモンも終わった
    Exited,
    /// エージェントを起動できなかった。デーモンも終わった
    Error(String),
}

/// 1件の大きさの上限。壊れた長さを読んで巨大な領域を確保しないため
const MAX_LEN: usize = 64 * 1024 * 1024;

fn write_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(tag);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)?;
    w.flush()
}

fn read_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_LEN {
        return Err(invalid("frame too large"));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn size_bytes(rows: u16, cols: u16) -> [u8; 4] {
    let [r0, r1] = rows.to_be_bytes();
    let [c0, c1] = cols.to_be_bytes();
    [r0, r1, c0, c1]
}

fn parse_size(payload: &[u8]) -> io::Result<(u16, u16)> {
    match payload {
        [r0, r1, c0, c1, ..] => Ok((
            u16::from_be_bytes([*r0, *r1]),
            u16::from_be_bytes([*c0, *c1]),
        )),
        _ => Err(invalid("size too short")),
    }
}

impl Request {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        match self {
            Request::Hello { rows, cols, cwd } => {
                let mut payload = size_bytes(*rows, *cols).to_vec();
                payload.extend_from_slice(cwd.as_bytes());
                write_frame(w, 1, &payload)
            }
            Request::Input(bytes) => write_frame(w, 2, bytes),
            Request::Resize { rows, cols } => write_frame(w, 3, &size_bytes(*rows, *cols)),
            Request::Alt(c) => write_frame(w, 4, c.to_string().as_bytes()),
            Request::Report(r) => {
                // 文字列はどれもタブを含まない。ログの1行はフックがタブを空白に置き換えている
                let mut payload = r.agent.to_be_bytes().to_vec();
                let fields = [&r.state, &r.session, &r.time, &r.file, &r.summary];
                payload.extend_from_slice(fields.map(String::as_str).join("\t").as_bytes());
                write_frame(w, 5, &payload)
            }
        }
    }

    pub fn read(r: &mut impl Read) -> io::Result<Request> {
        let (tag, payload) = read_frame(r)?;
        match tag {
            1 => {
                let (rows, cols) = parse_size(&payload)?;
                let cwd = String::from_utf8_lossy(&payload[4..]).into_owned();
                Ok(Request::Hello { rows, cols, cwd })
            }
            2 => Ok(Request::Input(payload)),
            3 => {
                let (rows, cols) = parse_size(&payload)?;
                Ok(Request::Resize { rows, cols })
            }
            4 => String::from_utf8_lossy(&payload)
                .chars()
                .next()
                .map(Request::Alt)
                .ok_or_else(|| invalid("no key")),
            5 => {
                let [a0, a1, a2, a3, ref rest @ ..] = payload[..] else {
                    return Err(invalid("report too short"));
                };
                let rest = String::from_utf8_lossy(rest);
                let mut fields = rest.splitn(5, '\t').map(str::to_owned);
                let mut field = || fields.next().unwrap_or_default();
                Ok(Request::Report(Report {
                    agent: u32::from_be_bytes([a0, a1, a2, a3]),
                    state: field(),
                    session: field(),
                    time: field(),
                    file: field(),
                    summary: field(),
                }))
            }
            _ => Err(invalid("unknown request")),
        }
    }
}

impl Reply {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        match self {
            Reply::Output(bytes) => write_frame(w, 1, bytes),
            Reply::Detached => write_frame(w, 2, &[]),
            Reply::Exited => write_frame(w, 3, &[]),
            Reply::Error(message) => write_frame(w, 4, message.as_bytes()),
        }
    }

    pub fn read(r: &mut impl Read) -> io::Result<Reply> {
        let (tag, payload) = read_frame(r)?;
        match tag {
            1 => Ok(Reply::Output(payload)),
            2 => Ok(Reply::Detached),
            3 => Ok(Reply::Exited),
            4 => Ok(Reply::Error(String::from_utf8_lossy(&payload).into_owned())),
            _ => Err(invalid("unknown reply")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 書いたメッセージを同じ順に読み戻せる() {
        let mut buf = Vec::new();
        let requests = [
            Request::Hello {
                rows: 40,
                cols: 120,
                cwd: "/tmp/日本語".into(),
            },
            Request::Input(b"\x1b[A".to_vec()),
            Request::Resize { rows: 300, cols: 2 },
            Request::Alt('j'),
            Request::Report(Report {
                agent: 3,
                state: "working".into(),
                session: "abc".into(),
                time: "12:03".into(),
                file: String::new(),
                summary: "Edit main.rs".into(),
            }),
        ];
        for r in &requests {
            r.write(&mut buf).unwrap();
        }
        let mut reader = buf.as_slice();
        for r in &requests {
            assert_eq!(&Request::read(&mut reader).unwrap(), r);
        }
    }

    #[test]
    fn 返事も種類ごとに読み戻せる() {
        let mut buf = Vec::new();
        let replies = [
            Reply::Output(b"\x1b[2J".to_vec()),
            Reply::Detached,
            Reply::Exited,
            Reply::Error("claude: not found".into()),
        ];
        for r in &replies {
            r.write(&mut buf).unwrap();
        }
        let mut reader = buf.as_slice();
        for r in &replies {
            assert_eq!(&Reply::read(&mut reader).unwrap(), r);
        }
    }

    #[test]
    fn 大きさの足りないhelloや知らない種類や大きすぎる長さは読まない() {
        let mut short = Vec::new();
        write_frame(&mut short, 1, &[0, 1]).unwrap();
        assert!(Request::read(&mut short.as_slice()).is_err());
        let mut unknown = Vec::new();
        write_frame(&mut unknown, 9, &[]).unwrap();
        assert!(Request::read(&mut unknown.as_slice()).is_err());
        let huge = [2, 0xff, 0xff, 0xff, 0xff];
        assert!(Request::read(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn 途中で切れたメッセージは読めない() {
        let mut buf = Vec::new();
        Reply::Output(b"hello".to_vec()).write(&mut buf).unwrap();
        buf.truncate(buf.len() - 1);
        assert!(Reply::read(&mut buf.as_slice()).is_err());
    }
}
