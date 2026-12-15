//! Lexer: SQL text to tokens.

use crate::error::{Error, Result};

/// One token.
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// Identifier or keyword (keywords are matched case-insensitively by the
    /// parser; the original spelling is kept for identifiers).
    Ident(String),
    /// Integer literal.
    Int(i64),
    /// Floating point literal.
    Float(f64),
    /// String literal `'...'` (with `''` as an escaped quote).
    Str(String),
    /// Punctuation or operator, e.g. `(`, `,`, `<=`, `<>`.
    Sym(&'static str),
}

const SYMS: [&str; 16] = [
    "<=", ">=", "<>", "!=", "(", ")", ",", ";", "*", "+", "-", "/", "=", "<", ">", ".",
];

/// Split `sql` into tokens.
pub fn lex(sql: &str) -> Result<Vec<Token>> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1; // line comment
            }
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Token::Ident(sql[start..i].to_string()));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let is_float = i + 1 < b.len() && b[i] == b'.' && b[i + 1].is_ascii_digit();
            if is_float {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                let v = sql[start..i]
                    .parse()
                    .map_err(|_| Error::Parse(format!("bad number {}", &sql[start..i])))?;
                out.push(Token::Float(v));
            } else {
                let v = sql[start..i]
                    .parse()
                    .map_err(|_| Error::Parse(format!("integer too large: {}", &sql[start..i])))?;
                out.push(Token::Int(v));
            }
        } else if c == b'\'' {
            let mut s = String::new();
            i += 1;
            loop {
                match sql[i..].find('\'') {
                    None => return Err(Error::Parse("unterminated string".into())),
                    Some(j) => {
                        s.push_str(&sql[i..i + j]);
                        i += j + 1;
                        if b.get(i) == Some(&b'\'') {
                            s.push('\'');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            out.push(Token::Str(s));
        } else if c == b'"' {
            // Quoted identifier.
            let end = sql[i + 1..]
                .find('"')
                .ok_or_else(|| Error::Parse("unterminated quoted identifier".into()))?;
            out.push(Token::Ident(sql[i + 1..i + 1 + end].to_string()));
            i += end + 2;
        } else if let Some(sym) = SYMS.iter().find(|s| sql[i..].starts_with(**s)) {
            out.push(Token::Sym(sym));
            i += sym.len();
        } else {
            return Err(Error::Parse(format!(
                "unexpected character {:?} at byte {i}",
                sql[i..].chars().next().unwrap()
            )));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let t = lex("SELECT a.b, 'it''s', 1.5, 42 FROM t WHERE x<>3 -- hi\n;").unwrap();
        assert_eq!(
            t,
            vec![
                Token::Ident("SELECT".into()),
                Token::Ident("a".into()),
                Token::Sym("."),
                Token::Ident("b".into()),
                Token::Sym(","),
                Token::Str("it's".into()),
                Token::Sym(","),
                Token::Float(1.5),
                Token::Sym(","),
                Token::Int(42),
                Token::Ident("FROM".into()),
                Token::Ident("t".into()),
                Token::Ident("WHERE".into()),
                Token::Ident("x".into()),
                Token::Sym("<>"),
                Token::Int(3),
                Token::Sym(";"),
            ]
        );
    }

    #[test]
    fn errors() {
        assert!(lex("'abc").is_err());
        assert!(lex("a # b").is_err());
    }
}
