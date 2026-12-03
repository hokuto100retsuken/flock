//! キーボードからのバイト列から、flock が受け持つ Alt キーを取り出す。
//! それ以外はエージェントへそのまま渡す
#[derive(Debug, PartialEq)]
pub enum Input {
    Bytes(Vec<u8>),
    Alt(char),
}

/// flock が受け持つ Alt キー。端末は Alt+文字 を ESC と文字の2バイトで送る
const KEYS: &[u8] = b"qjknrgdw";

pub fn split(bytes: &[u8]) -> Vec<Input> {
    let mut inputs = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1).is_some_and(|b| KEYS.contains(b)) {
            if start < i {
                inputs.push(Input::Bytes(bytes[start..i].to_vec()));
            }
            inputs.push(Input::Alt(bytes[i + 1] as char));
            i += 2;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        inputs.push(Input::Bytes(bytes[start..].to_vec()));
    }
    inputs
}

/// 1行の入力欄で、文字の追加と削除のほかに受け持つキー
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Up,
    Down,
    Enter,
    /// Esc か Ctrl+C
    Cancel,
}

/// 1行の入力欄のキーを、先頭から1つずつ読む。文字と Backspace は text に反映し、
/// それ以外のキーが来たらそこで止めて、そのキーと残りを返す。最後まで読んだら None。
/// 速く打つと Enter の後の文字まで一度に届くので、Enter より後は呼び出し側で扱う
pub fn edit_line<'a>(text: &mut String, mut bytes: &'a [u8]) -> (Option<Key>, &'a [u8]) {
    while !bytes.is_empty() {
        let (key, len) = match bytes {
            [0x1b, b'[' | b'O', b'A', ..] => (Some(Key::Up), 3),
            [0x1b, b'[' | b'O', b'B', ..] => (Some(Key::Down), 3),
            // 矢印以外のキーの並び（貼り付けの印や Delete など）は読み飛ばす
            [0x1b, b'[' | b'O', ..] => (None, escape_len(bytes)),
            [0x1b, ..] | [0x03, ..] => (Some(Key::Cancel), 1),
            [b'\r' | b'\n', ..] => (Some(Key::Enter), 1),
            [0x7f | 0x08, ..] => {
                text.pop();
                (None, 1)
            }
            [] | [0x00..=0x1f, ..] => (None, 1),
            [first, ..] => {
                let len = utf8_len(*first).min(bytes.len());
                if let Ok(s) = std::str::from_utf8(&bytes[..len]) {
                    text.push_str(s);
                }
                (None, len)
            }
        };
        bytes = &bytes[len..];
        if key.is_some() {
            return (key, bytes);
        }
    }
    (None, bytes)
}

fn utf8_len(first: u8) -> usize {
    match first {
        0xf0.. => 4,
        0xe0.. => 3,
        0xc0.. => 2,
        _ => 1,
    }
}

/// ESC [ や ESC O で始まるキーの並びの長さ。途中で切れていれば残り全部
pub fn escape_len(bytes: &[u8]) -> usize {
    match bytes {
        [0x1b, b'O', _, ..] => 3,
        [0x1b, b'[', rest @ ..] => rest
            .iter()
            .position(|b| (0x40..=0x7e).contains(b))
            .map_or(bytes.len(), |end| end + 3),
        _ => 1,
    }
}

/// マウスの操作1つ。クライアントの端末に SGR 形式で報告させている
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mouse {
    /// ボタンの番号。64 と 65 はホイール。Shift などを押していれば 4・8・16 が足される
    pub button: u16,
    /// 0 始まりの位置
    pub col: u16,
    pub row: u16,
    /// 離したときは false
    pub press: bool,
}

impl Mouse {
    /// Shift などを除いたボタンの番号
    pub fn base(self) -> u16 {
        self.button & !(4 | 8 | 16)
    }

    /// ホイールなら上が -1、下が 1
    pub fn wheel(self) -> Option<isize> {
        match self.base() {
            64 => Some(-1),
            65 => Some(1),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Piece<'a> {
    Bytes(&'a [u8]),
    Mouse(Mouse),
}

/// キー入力からマウスの報告（`ESC [ < ボタン ; 列 ; 行 M`、離したときは末尾が m）を切り出す
pub fn mice(bytes: &[u8]) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match parse_mouse(&bytes[i..]) {
            Some((mouse, len)) => {
                if start < i {
                    pieces.push(Piece::Bytes(&bytes[start..i]));
                }
                pieces.push(Piece::Mouse(mouse));
                i += len;
                start = i;
            }
            None => i += 1,
        }
    }
    if start < bytes.len() {
        pieces.push(Piece::Bytes(&bytes[start..]));
    }
    pieces
}

fn parse_mouse(bytes: &[u8]) -> Option<(Mouse, usize)> {
    let rest = bytes.strip_prefix(b"\x1b[<")?;
    let end = rest.iter().position(|b| *b == b'M' || *b == b'm')?;
    let mut numbers = std::str::from_utf8(&rest[..end])
        .ok()?
        .split(';')
        .map(|n| n.parse::<u16>().ok());
    let (button, col, row) = (numbers.next()??, numbers.next()??, numbers.next()??);
    let mouse = Mouse {
        button,
        col: col.checked_sub(1)?,
        row: row.checked_sub(1)?,
        press: rest[end] == b'M',
    };
    Some((mouse, 3 + end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn マウスの報告をキー入力から切り出す() {
        let wheel = Mouse {
            button: 65,
            col: 9,
            row: 4,
            press: true,
        };
        assert_eq!(
            mice(b"a\x1b[<65;10;5Mb\x1b[<0;1;1m"),
            vec![
                Piece::Bytes(b"a"),
                Piece::Mouse(wheel),
                Piece::Bytes(b"b"),
                Piece::Mouse(Mouse {
                    button: 0,
                    col: 0,
                    row: 0,
                    press: false
                }),
            ]
        );
        assert_eq!(wheel.wheel(), Some(1));
        assert_eq!(mice(b"\x1b[<1;2"), vec![Piece::Bytes(b"\x1b[<1;2")]);
    }

    #[test]
    fn 入力欄はenterで止まり残りを返す() {
        let mut text = String::new();
        let (key, rest) = edit_line(&mut text, b"ab\x7fc\x1b[3~\rhello");
        assert_eq!(
            (text.as_str(), key, rest),
            ("ac", Some(Key::Enter), &b"hello"[..])
        );
    }

    #[test]
    fn キーの並びは終わりの文字までを1つと数える() {
        assert_eq!(escape_len(b"\x1b[200~abc"), 6);
        assert_eq!(escape_len(b"\x1b[1;5Cx"), 6);
        assert_eq!(escape_len(b"\x1bOP"), 3);
        assert_eq!(escape_len(b"\x1b[1;5"), 5);
    }

    #[test]
    fn 受け持つaltキーだけを取り出し前後はそのまま渡す() {
        assert_eq!(
            split(b"ab\x1bqcd"),
            vec![
                Input::Bytes(b"ab".to_vec()),
                Input::Alt('q'),
                Input::Bytes(b"cd".to_vec())
            ]
        );
    }

    #[test]
    fn 末尾のescは次の文字が分からないのでそのまま渡す() {
        assert_eq!(split(b"a\x1b"), vec![Input::Bytes(b"a\x1b".to_vec())]);
    }

    #[test]
    fn 矢印キーや受け持たないaltキーはそのまま渡す() {
        assert_eq!(
            split(b"\x1b[A\x1bOq\x1bx"),
            vec![Input::Bytes(b"\x1b[A\x1bOq\x1bx".to_vec())]
        );
    }
}
