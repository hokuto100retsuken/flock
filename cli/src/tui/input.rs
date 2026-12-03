//! キーボードからのバイト列から、flock が受け持つ Alt キーを取り出す。
//! それ以外はエージェントへそのまま渡す
#[derive(Debug, PartialEq)]
pub enum Input {
    Bytes(Vec<u8>),
    Alt(char),
}

/// flock が受け持つ Alt キー。端末は Alt+文字 を ESC と文字の2バイトで送る
const KEYS: &[u8] = b"qjknrg";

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

#[cfg(test)]
mod tests {
    use super::*;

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
