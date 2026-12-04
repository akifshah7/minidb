//! Turns SQL text into tokens.

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// A bare word: a keyword or an unquoted name. The parser decides which.
    Ident(String),
    /// A quoted name: `"name"`, `` `name` `` or `[name]`. The flag is true
    /// for the double-quoted form, which SQLite also accepts as a string.
    Quoted(String, bool),
    /// A `'string'` literal, with the quotes removed.
    Str(String),
    /// A numeric literal, exactly as written.
    Number(String),
    /// An `x'ABCD'` literal, decoded.
    Blob(Vec<u8>),
    LParen,
    RParen,
    Comma,
    Semi,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Concat,
    /// Text that is not a token. Holds the error message to report if the
    /// parser ever reaches it.
    Illegal(String),
    Eof,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    /// Byte range of the token in the source text.
    pub start: usize,
    pub end: usize,
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_char(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit() || b == b'$'
}

pub fn tokenize(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let next = b.get(i + 1).copied();

        if is_space(c) {
            i += 1;
            continue;
        }
        if c == b'-' && next == Some(b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && next == Some(b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }

        let tok = match c {
            b'(' => single(&mut i, Tok::LParen),
            b')' => single(&mut i, Tok::RParen),
            b',' => single(&mut i, Tok::Comma),
            b';' => single(&mut i, Tok::Semi),
            b'*' => single(&mut i, Tok::Star),
            b'+' => single(&mut i, Tok::Plus),
            b'-' => single(&mut i, Tok::Minus),
            b'/' => single(&mut i, Tok::Slash),
            b'%' => single(&mut i, Tok::Percent),
            b'=' => {
                i += if next == Some(b'=') { 2 } else { 1 };
                Tok::Eq
            }
            b'!' if next == Some(b'=') => {
                i += 2;
                Tok::Ne
            }
            b'<' => match next {
                Some(b'=') => double(&mut i, Tok::Le),
                Some(b'>') => double(&mut i, Tok::Ne),
                Some(b'<') => {
                    i += 2;
                    Tok::Illegal("bitwise operators are not supported yet".into())
                }
                _ => single(&mut i, Tok::Lt),
            },
            b'>' => match next {
                Some(b'=') => double(&mut i, Tok::Ge),
                Some(b'>') => {
                    i += 2;
                    Tok::Illegal("bitwise operators are not supported yet".into())
                }
                _ => single(&mut i, Tok::Gt),
            },
            b'|' if next == Some(b'|') => double(&mut i, Tok::Concat),
            b'|' | b'&' | b'~' => {
                i += 1;
                Tok::Illegal("bitwise operators are not supported yet".into())
            }
            b'\'' => match quoted(src, i, b'\'') {
                Some((text, end)) => {
                    i = end;
                    Tok::Str(text)
                }
                None => unterminated(src, &mut i),
            },
            b'"' | b'`' => match quoted(src, i, c) {
                Some((text, end)) => {
                    i = end;
                    Tok::Quoted(text, c == b'"')
                }
                None => unterminated(src, &mut i),
            },
            b'[' => match src[i..].find(']') {
                Some(len) => {
                    let text = src[i + 1..i + len].to_string();
                    i += len + 1;
                    Tok::Quoted(text, false)
                }
                None => unterminated(src, &mut i),
            },
            b'.' if !next.is_some_and(|n| n.is_ascii_digit()) => single(&mut i, Tok::Dot),
            b'0'..=b'9' | b'.' => number(src, &mut i),
            b'x' | b'X' if next == Some(b'\'') => blob(src, &mut i),
            _ if is_ident_start(c) => {
                while i < b.len() && is_ident_char(b[i]) {
                    i += 1;
                }
                Tok::Ident(src[start..i].to_string())
            }
            _ => {
                // An unknown character. Step over the whole character so the
                // slice below stays on a UTF-8 boundary.
                i += 1;
                while i < b.len() && (b[i] & 0xc0) == 0x80 {
                    i += 1;
                }
                Tok::Illegal(format!("unrecognized token: \"{}\"", &src[start..i]))
            }
        };
        toks.push(Token { tok, start, end: i });
    }
    toks.push(Token { tok: Tok::Eof, start: b.len(), end: b.len() });
    toks
}

fn single(i: &mut usize, tok: Tok) -> Tok {
    *i += 1;
    tok
}

fn double(i: &mut usize, tok: Tok) -> Tok {
    *i += 2;
    tok
}

/// Read a quoted token starting at `start`. A doubled quote inside stands for
/// one quote. Returns the contents and the offset just past the closing
/// quote, or `None` if the quote never closes.
fn quoted(src: &str, start: usize, quote: u8) -> Option<(String, usize)> {
    let b = src.as_bytes();
    let mut text = String::new();
    let mut seg = start + 1;
    let mut i = seg;
    while i < b.len() {
        if b[i] == quote {
            text.push_str(&src[seg..i]);
            if b.get(i + 1) == Some(&quote) {
                text.push(quote as char);
                i += 2;
                seg = i;
            } else {
                return Some((text, i + 1));
            }
        } else {
            i += 1;
        }
    }
    None
}

fn unterminated(src: &str, i: &mut usize) -> Tok {
    let tok = Tok::Illegal(format!("unrecognized token: \"{}\"", &src[*i..]));
    *i = src.len();
    tok
}

fn number(src: &str, i: &mut usize) -> Tok {
    let b = src.as_bytes();
    let start = *i;
    let mut j = start;
    if b[j] == b'0' && matches!(b.get(j + 1), Some(b'x' | b'X')) {
        j += 2;
        while j < b.len() && b[j].is_ascii_hexdigit() {
            j += 1;
        }
    } else {
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j < b.len() && b[j] == b'.' {
            j += 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
        }
        if j < b.len() && (b[j] == b'e' || b[j] == b'E') {
            let mut k = j + 1;
            if matches!(b.get(k), Some(b'+' | b'-')) {
                k += 1;
            }
            if b.get(k).is_some_and(|d| d.is_ascii_digit()) {
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                j = k;
            }
        }
    }
    // A number running straight into letters (`12abc`, `0x`) is not a token.
    let bad_hex = j == start + 2 && matches!(b.get(start + 1), Some(b'x' | b'X'));
    if bad_hex || (j < b.len() && is_ident_char(b[j])) {
        while j < b.len() && is_ident_char(b[j]) {
            j += 1;
        }
        *i = j;
        return Tok::Illegal(format!("unrecognized token: \"{}\"", &src[start..j]));
    }
    *i = j;
    Tok::Number(src[start..j].to_string())
}

fn blob(src: &str, i: &mut usize) -> Tok {
    let start = *i;
    let Some((hex, end)) = quoted(src, start + 1, b'\'') else {
        return unterminated(src, i);
    };
    *i = end;
    let h = hex.as_bytes();
    if h.len() % 2 != 0 || !h.iter().all(|c| c.is_ascii_hexdigit()) {
        return Tok::Illegal(format!("unrecognized token: \"{}\"", &src[start..end]));
    }
    let nibble = |c: u8| (c as char).to_digit(16).unwrap() as u8;
    Tok::Blob(h.chunks(2).map(|p| nibble(p[0]) << 4 | nibble(p[1])).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(src: &str) -> Vec<Tok> {
        tokenize(src).into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn basic_statement() {
        assert_eq!(
            toks("SELECT a, 'it''s' FROM t WHERE x<>1.5e3;"),
            vec![
                Tok::Ident("SELECT".into()),
                Tok::Ident("a".into()),
                Tok::Comma,
                Tok::Str("it's".into()),
                Tok::Ident("FROM".into()),
                Tok::Ident("t".into()),
                Tok::Ident("WHERE".into()),
                Tok::Ident("x".into()),
                Tok::Ne,
                Tok::Number("1.5e3".into()),
                Tok::Semi,
                Tok::Eof,
            ]
        );
    }

    #[test]
    fn comments_and_quotes() {
        assert_eq!(
            toks("-- hi\n\"a b\" /* x */ [c d] `e` x'0aFF' .5"),
            vec![
                Tok::Quoted("a b".into(), true),
                Tok::Quoted("c d".into(), false),
                Tok::Quoted("e".into(), false),
                Tok::Blob(vec![0x0a, 0xff]),
                Tok::Number(".5".into()),
                Tok::Eof,
            ]
        );
    }

    #[test]
    fn illegal_tokens() {
        assert!(matches!(&toks("12abc")[0], Tok::Illegal(m) if m.contains("12abc")));
        assert!(matches!(&toks("'open")[0], Tok::Illegal(m) if m.contains("'open")));
        assert!(matches!(&toks("@")[0], Tok::Illegal(_)));
        assert!(matches!(&toks("é€")[0], Tok::Ident(_)));
        assert!(matches!(&toks("€")[0], Tok::Ident(_)));
    }
}
