//! Hand-rolled lexer: every token carries its span. Keywords are reserved
//! upfront (including ones whose syntax lands later) so adding sugar never
//! breaks an existing query's identifiers. `"double quoted"` identifiers
//! escape the reserved list.

use super::span::{Diagnostic, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    // literals & names
    Number(f64, /*is_float literal*/ bool),
    Str(String),
    Ident(String),
    /// "quoted" identifier — never a keyword
    QuotedIdent(String),
    /// a parameter: `:name`, `@name`, `$name`, `?NNN` or `?` (numbered
    /// after the highest so far), by its name without the sigil; replaced by
    /// a literal before parsing (`bind_params`)
    Param(String),
    /// a number with an exponent, which is a DOUBLE: `1e6`
    Double(f64),
    // punctuation / operators
    LParen,
    RParen,
    Comma,
    Dot,
    Star,
    Slash,
    /// `//`
    SlashSlash,
    /// `::`
    ColonColon,
    Percent,
    Plus,
    Minus,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Concat, // ||
    // keywords (reserved set — some spellings are sugar, all reserved now)
    Select,
    With,
    Exists,
    Join,
    Inner,
    Left,
    Outer,
    On,
    Using,
    From,
    Where,
    Group,
    Order,
    By,
    Asc,
    Desc,
    Limit,
    Offset,
    As,
    And,
    Or,
    Not,
    In,
    Is,
    Null,
    Between,
    Like,
    Ilike,
    Having,
    True,
    False,
    Case,
    When,
    Then,
    Else,
    End,
    Cast,
    Distinct,
    Eof,
}

pub const KEYWORDS: &[(&str, Tok)] = &[
    ("select", Tok::Select),
    ("with", Tok::With),
    ("exists", Tok::Exists),
    ("join", Tok::Join),
    ("inner", Tok::Inner),
    ("left", Tok::Left),
    ("outer", Tok::Outer),
    ("on", Tok::On),
    ("using", Tok::Using),
    ("from", Tok::From),
    ("where", Tok::Where),
    ("group", Tok::Group),
    ("order", Tok::Order),
    ("by", Tok::By),
    ("asc", Tok::Asc),
    ("desc", Tok::Desc),
    ("limit", Tok::Limit),
    ("offset", Tok::Offset),
    ("as", Tok::As),
    ("and", Tok::And),
    ("or", Tok::Or),
    ("not", Tok::Not),
    ("in", Tok::In),
    ("is", Tok::Is),
    ("null", Tok::Null),
    ("between", Tok::Between),
    ("like", Tok::Like),
    ("ilike", Tok::Ilike),
    ("having", Tok::Having),
    ("true", Tok::True),
    ("false", Tok::False),
    ("case", Tok::Case),
    ("when", Tok::When),
    ("then", Tok::Then),
    ("else", Tok::Else),
    ("end", Tok::End),
    ("cast", Tok::Cast),
    ("distinct", Tok::Distinct),
];

#[derive(Debug, Clone)]
pub struct SpannedTok {
    pub tok: Tok,
    pub span: Span,
}

#[cfg_attr(feature = "small", optimize(size))]
pub fn lex(src: &str) -> Result<Vec<SpannedTok>, Diagnostic> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut last_param = 0u32;
    // a statement may end in `;` (SQLite's, pasted from elsewhere); where
    // the first one was, and how many tokens came before it
    let mut semi: Option<(usize, usize)> = None;
    while i < b.len() {
        let c = b[i];
        let start = i;
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
                continue;
            }
            b';' => {
                semi.get_or_insert((i, out.len()));
                i += 1;
                continue;
            }
            b'(' => push1(&mut out, Tok::LParen, &mut i),
            b')' => push1(&mut out, Tok::RParen, &mut i),
            b',' => push1(&mut out, Tok::Comma, &mut i),
            b'*' => push1(&mut out, Tok::Star, &mut i),
            b'/' if b.get(i + 1) == Some(&b'*') => {
                // they nest
                let (start, mut depth) = (i, 1);
                i += 2;
                while depth > 0 {
                    match b.get(i..i + 2) {
                        Some(b"*/") => (depth, i) = (depth - 1, i + 2),
                        Some(b"/*") => (depth, i) = (depth + 1, i + 2),
                        Some(_) => i += 1,
                        None => return Err(Diagnostic::new("unterminated comment", Span::new(start, src.len())).users()),
                    }
                }
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                out.push(SpannedTok { tok: Tok::SlashSlash, span: Span::new(i, i + 2) });
                i += 2;
            }
            b'/' => push1(&mut out, Tok::Slash, &mut i),
            b'%' => push1(&mut out, Tok::Percent, &mut i),
            b'+' => push1(&mut out, Tok::Plus, &mut i),
            b'-' => {
                // line comment `-- …`
                if b.get(i + 1) == Some(&b'-') {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                push1(&mut out, Tok::Minus, &mut i)
            }
            b'=' => {
                push1(&mut out, Tok::Eq, &mut i);
                i += (b.get(i) == Some(&b'=')) as usize; // `==`
            }
            b':' if b.get(i + 1) == Some(&b':') => {
                out.push(SpannedTok { tok: Tok::ColonColon, span: Span::new(i, i + 2) });
                i += 2;
            }
            b'?' | b':' | b'@' | b'$' => {
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                let name = &src[i + 1..j];
                let name = if c == b'?' {
                    if !name.bytes().all(|d| d.is_ascii_digit()) {
                        return Err(Diagnostic::new("a '?' parameter is '?' or '?' and a number", Span::new(i, j)));
                    }
                    let n = if name.is_empty() { last_param + 1 } else { name.parse().unwrap_or(u32::MAX) };
                    last_param = last_param.max(n);
                    n.to_string()
                } else if name.is_empty() {
                    return Err(Diagnostic::new(format!("expected a parameter name after '{}'", c as char), Span::new(i, j)));
                } else {
                    name.to_string()
                };
                out.push(SpannedTok { tok: Tok::Param(name), span: Span::new(i, j) });
                i = j;
            }
            b'|' => {
                if b.get(i + 1) == Some(&b'|') {
                    out.push(SpannedTok { tok: Tok::Concat, span: Span::new(i, i + 2) });
                    i += 2;
                } else {
                    return Err(Diagnostic::new(
                        "unexpected '|'",
                        Span::new(i, i + 1),
                    )
                    .with_hint("string concatenation is '||' (or concat(a, b))"));
                }
            }
            b'<' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(SpannedTok { tok: Tok::Le, span: Span::new(i, i + 2) });
                    i += 2;
                } else if b.get(i + 1) == Some(&b'>') {
                    out.push(SpannedTok { tok: Tok::Ne, span: Span::new(i, i + 2) });
                    i += 2;
                } else {
                    push1(&mut out, Tok::Lt, &mut i)
                }
            }
            b'>' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(SpannedTok { tok: Tok::Ge, span: Span::new(i, i + 2) });
                    i += 2;
                } else {
                    push1(&mut out, Tok::Gt, &mut i)
                }
            }
            b'!' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(SpannedTok { tok: Tok::Ne, span: Span::new(i, i + 2) });
                    i += 2;
                } else {
                    return Err(Diagnostic::new("unexpected '!'", Span::new(i, i + 1))
                        .with_hint("not-equals is '!=' or '<>'"));
                }
            }
            b'\'' => {
                // 'string' with '' as the escaped quote
                let mut s = String::new();
                i += 1;
                loop {
                    match b.get(i) {
                        None => {
                            return Err(Diagnostic::new(
                                "unterminated string literal",
                                Span::new(start, src.len()),
                            )
                            .with_hint("close it with ' (a literal quote inside is written '')")
                            .users())
                        }
                        Some(b'\'') if b.get(i + 1) == Some(&b'\'') => {
                            s.push('\'');
                            i += 2;
                        }
                        Some(b'\'') => {
                            i += 1;
                            break;
                        }
                        Some(_) => {
                            // consume one UTF-8 scalar
                            let ch_len = utf8_len(b[i]);
                            s.push_str(&src[i..i + ch_len]);
                            i += ch_len;
                        }
                    }
                }
                out.push(SpannedTok { tok: Tok::Str(s), span: Span::new(start, i) });
            }
            // "name" and `name`: a doubled quote stands for itself
            b'"' | b'`' => {
                let close = b[i];
                let mut s = String::new();
                i += 1;
                loop {
                    match b.get(i) {
                        None => {
                            return Err(Diagnostic::new(
                                "unterminated quoted identifier",
                                Span::new(start, src.len()),
                            ))
                        }
                        Some(&c) if c == close && b.get(i + 1) == Some(&close) => {
                            s.push(close as char);
                            i += 2;
                        }
                        Some(&c) if c == close => {
                            i += 1;
                            break;
                        }
                        Some(_) => {
                            let ch_len = utf8_len(b[i]);
                            s.push_str(&src[i..i + ch_len]);
                            i += ch_len;
                        }
                    }
                }
                out.push(SpannedTok { tok: Tok::QuotedIdent(s), span: Span::new(start, i) });
            }
            b'.' if !b.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                // a qualifier: `alias.column`
                out.push(SpannedTok { tok: Tok::Dot, span: Span::new(i, i + 1) });
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let mut j = i;
                while j < b.len() && (b[j].is_ascii_digit() || (b[j] == b'_' && j > i && b.get(j + 1).is_some_and(u8::is_ascii_digit))) {
                    j += 1;
                }
                let (mut is_float, mut exponent) = (false, false);
                if b.get(j) == Some(&b'.') {
                    is_float = true;
                    j += 1;
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                // exponent: `1e6`, `2.5E-3`, `1e+9` — only when digits follow,
                // so `1 else` style adjacency can never be swallowed
                if matches!(b.get(j), Some(b'e' | b'E')) {
                    let mut k = j + 1;
                    if matches!(b.get(k), Some(b'+' | b'-')) {
                        k += 1;
                    }
                    if b.get(k).is_some_and(|c| c.is_ascii_digit()) {
                        exponent = true;
                        j = k;
                        while j < b.len() && b[j].is_ascii_digit() {
                            j += 1;
                        }
                    }
                }
                // `0x1F`, `12abc`: never 0 or 12 under an alias
                if b.get(j).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_') {
                    return Err(Diagnostic::new(format!("'{}' is not a number", &src[i..j + 1]), Span::new(i, j + 1)));
                }
                let text = src[i..j].replace('_', "");
                let n: f64 = text.parse().map_err(|_| {
                    Diagnostic::new(format!("'{text}' is not a number"), Span::new(i, j))
                })?;
                // whole numbers are held as f64: past 2^53 one would be rounded
                if !is_float && !exponent && text.parse::<u64>().map_or(true, |n| n > 1 << 53) {
                    return Err(Diagnostic::new(format!("{text} is too big for a whole-number literal here"), Span::new(i, j)));
                }
                out.push(SpannedTok { tok: if exponent { Tok::Double(n) } else { Tok::Number(n, is_float) }, span: Span::new(i, j) });
                i = j;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let mut j = i;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                let word = &src[i..j];
                let lower = word.to_ascii_lowercase();
                let tok = KEYWORDS
                    .iter()
                    .find(|(k, _)| *k == lower)
                    .map(|(_, t)| t.clone())
                    .unwrap_or(Tok::Ident(lower));
                out.push(SpannedTok { tok, span: Span::new(i, j) });
                i = j;
            }
            _ => {
                let ch_len = utf8_len(c);
                return Err(Diagnostic::new(
                    format!("unexpected character '{}'", &src[i..i + ch_len]),
                    Span::new(i, i + ch_len),
                ));
            }
        }
    }
    if let Some((at, n)) = semi {
        if out.len() > n {
            return Err(Diagnostic::new("one statement at a time: this ';' ends the query", Span::new(at, at + 1))
                .with_hint("several statements go to a batch, one string each"));
        }
    }
    out.push(SpannedTok { tok: Tok::Eof, span: Span::new(src.len(), src.len()) });
    Ok(out)
}

#[cfg_attr(feature = "small", optimize(size))]
fn push1(out: &mut Vec<SpannedTok>, tok: Tok, i: &mut usize) {
    out.push(SpannedTok { tok, span: Span::new(*i, *i + 1) });
    *i += 1;
}

#[cfg_attr(feature = "small", optimize(size))]
fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}
