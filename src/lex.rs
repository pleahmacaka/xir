//! Lexer. Newlines end statements (Go-style): a newline after a token that can
//! end an expression becomes `;`.

use crate::ast::Ty;
use crate::diag::{Diags, Span};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    Int(u128, Option<Ty>),
    Float(f64, Option<Ty>),
    Str(Vec<u8>),
    // keywords
    Fn,
    Ext,
    Let,
    Mut,
    Ret,
    If,
    Else,
    While,
    Break,
    Continue,
    True,
    False,
    As,
    Sync,
    Spawn,
    Use,
    // punctuation
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    Semi,
    Arrow,
    Dot,
    Question,
    Assign,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    EqEq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Amp,
    Pipe,
    Caret,
    Shl,
    Shr,
    AndAnd,
    OrOr,
    Bang,
    Eof,
}

impl Tok {
    pub fn describe(&self) -> String {
        match self {
            Tok::Ident(s) => format!("identifier `{s}`"),
            Tok::Int(..) | Tok::Float(..) => "number".into(),
            Tok::Str(_) => "string".into(),
            Tok::Semi => "end of statement".into(),
            Tok::Eof => "end of file".into(),
            t => format!("`{}`", t.text()),
        }
    }
    fn text(&self) -> &'static str {
        use Tok::*;
        match self {
            Fn => "fn",
            Ext => "ext",
            Let => "let",
            Mut => "mut",
            Ret => "ret",
            If => "if",
            Else => "else",
            While => "while",
            Break => "break",
            Continue => "continue",
            True => "true",
            False => "false",
            As => "as",
            Sync => "sync",
            Spawn => "spawn",
            Use => "use",
            LParen => "(",
            RParen => ")",
            LBrace => "{",
            RBrace => "}",
            LBracket => "[",
            RBracket => "]",
            Comma => ",",
            Colon => ":",
            Semi => ";",
            Arrow => "->",
            Dot => ".",
            Question => "?",
            Assign => "=",
            PlusEq => "+=",
            MinusEq => "-=",
            StarEq => "*=",
            SlashEq => "/=",
            PercentEq => "%=",
            EqEq => "==",
            Ne => "!=",
            Lt => "<",
            Le => "<=",
            Gt => ">",
            Ge => ">=",
            Plus => "+",
            Minus => "-",
            Star => "*",
            Slash => "/",
            Percent => "%",
            Amp => "&",
            Pipe => "|",
            Caret => "^",
            Shl => "<<",
            Shr => ">>",
            AndAnd => "&&",
            OrOr => "||",
            Bang => "!",
            _ => "?",
        }
    }
    fn ends_stmt(&self) -> bool {
        matches!(
            self,
            Tok::Ident(_)
                | Tok::Int(..)
                | Tok::Float(..)
                | Tok::Str(_)
                | Tok::Question
                | Tok::True
                | Tok::False
                | Tok::RParen
                | Tok::RBracket
                | Tok::RBrace
                | Tok::Ret
                | Tok::Break
                | Tok::Continue
        )
    }
}

pub fn lex(src: &str, diags: &mut Diags) -> Vec<(Tok, Span)> {
    let b = src.as_bytes();
    let mut out: Vec<(Tok, Span)> = Vec::new();
    let (mut i, mut line, mut line_start) = (0usize, 1u32, 0usize);
    // inside ( ) or [ ] newlines never end a statement
    let mut depth = 0i32;
    while i < b.len() {
        let c = b[i];
        let span = Span {
            line,
            col: (i - line_start + 1) as u32,
        };
        if c == b'\n' {
            if depth <= 0 && out.last().is_some_and(|(t, _)| t.ends_stmt()) {
                out.push((Tok::Semi, span));
            }
            i += 1;
            line += 1;
            line_start = i;
            continue;
        }
        if c == b' ' || c == b'\t' || c == b'\r' {
            i += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let w = &src[s..i];
            let t = match w {
                "fn" => Tok::Fn,
                "ext" => Tok::Ext,
                "let" => Tok::Let,
                "mut" => Tok::Mut,
                "ret" => Tok::Ret,
                "if" => Tok::If,
                "else" => Tok::Else,
                "while" => Tok::While,
                "break" => Tok::Break,
                "continue" => Tok::Continue,
                "true" => Tok::True,
                "false" => Tok::False,
                "as" => Tok::As,
                "sync" => Tok::Sync,
                "spawn" => Tok::Spawn,
                "use" => Tok::Use,
                _ => Tok::Ident(w.to_string()),
            };
            out.push((t, span));
            continue;
        }
        if c == b'"' {
            let mut bytes = Vec::new();
            i += 1;
            let mut closed = false;
            while i < b.len() && b[i] != b'\n' {
                match b[i] {
                    b'"' => {
                        closed = true;
                        i += 1;
                        break;
                    }
                    b'\\' if i + 1 < b.len() => {
                        let esc = b[i + 1];
                        i += 2;
                        match esc {
                            b'n' => bytes.push(b'\n'),
                            b't' => bytes.push(b'\t'),
                            b'r' => bytes.push(b'\r'),
                            b'0' => bytes.push(0),
                            b'\\' => bytes.push(b'\\'),
                            b'"' => bytes.push(b'"'),
                            b'x' if i + 2 <= b.len()
                                && u8::from_str_radix(&src[i..i + 2], 16).is_ok() =>
                            {
                                bytes.push(u8::from_str_radix(&src[i..i + 2], 16).unwrap());
                                i += 2;
                            }
                            _ => diags.err(
                                span,
                                "E0003",
                                "invalid escape; use \\n \\t \\r \\0 \\\\ \\\" \\xHH",
                            ),
                        }
                    }
                    ch => {
                        bytes.push(ch);
                        i += 1;
                    }
                }
            }
            if !closed {
                diags.err(span, "E0003", "unterminated string literal");
            }
            out.push((Tok::Str(bytes), span));
            continue;
        }
        if c.is_ascii_digit() {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.') {
                // `1..` is not valid syntax anyway; stop a '.' not followed by a digit.
                if b[i] == b'.' && !b.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
                    break;
                }
                // exponent sign: 1e-5
                if (b[i] == b'e' || b[i] == b'E')
                    && !src[s..i].starts_with("0x")
                    && matches!(b.get(i + 1), Some(b'+') | Some(b'-'))
                {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            match number(&src[s..i]) {
                Some(t) => out.push((t, span)),
                None => diags.err(
                    span,
                    "E0002",
                    format!("invalid number literal `{}`", &src[s..i]),
                ),
            }
            continue;
        }
        let two = if i + 1 < b.len() { &src[i..i + 2] } else { "" };
        let t2 = match two {
            "->" => Some(Tok::Arrow),
            "==" => Some(Tok::EqEq),
            "!=" => Some(Tok::Ne),
            "<=" => Some(Tok::Le),
            ">=" => Some(Tok::Ge),
            "<<" => Some(Tok::Shl),
            ">>" => Some(Tok::Shr),
            "&&" => Some(Tok::AndAnd),
            "||" => Some(Tok::OrOr),
            "+=" => Some(Tok::PlusEq),
            "-=" => Some(Tok::MinusEq),
            "*=" => Some(Tok::StarEq),
            "/=" => Some(Tok::SlashEq),
            "%=" => Some(Tok::PercentEq),
            _ => None,
        };
        if let Some(t) = t2 {
            out.push((t, span));
            i += 2;
            continue;
        }
        let t1 = match c {
            b'(' => Tok::LParen,
            b')' => Tok::RParen,
            b'{' => Tok::LBrace,
            b'}' => Tok::RBrace,
            b'[' => Tok::LBracket,
            b']' => Tok::RBracket,
            b',' => Tok::Comma,
            b':' => Tok::Colon,
            b';' => Tok::Semi,
            b'=' => Tok::Assign,
            b'<' => Tok::Lt,
            b'>' => Tok::Gt,
            b'+' => Tok::Plus,
            b'-' => Tok::Minus,
            b'*' => Tok::Star,
            b'/' => Tok::Slash,
            b'%' => Tok::Percent,
            b'&' => Tok::Amp,
            b'|' => Tok::Pipe,
            b'^' => Tok::Caret,
            b'!' => Tok::Bang,
            b'.' => Tok::Dot,
            b'?' => Tok::Question,
            _ => {
                let ch = src[i..].chars().next().unwrap();
                diags.err(span, "E0001", format!("unexpected character `{ch}`"));
                i += ch.len_utf8();
                continue;
            }
        };
        match t1 {
            Tok::LParen | Tok::LBracket => depth += 1,
            Tok::RParen | Tok::RBracket => depth -= 1,
            _ => {}
        }
        out.push((t1, span));
        i += 1;
    }
    let span = Span {
        line,
        col: (i - line_start + 1) as u32,
    };
    if out.last().is_some_and(|(t, _)| t.ends_stmt()) {
        out.push((Tok::Semi, span));
    }
    out.push((Tok::Eof, span));
    out
}

fn number(s: &str) -> Option<Tok> {
    let clean: String = s.chars().filter(|&c| c != '_').collect();
    // split a type suffix: first i/u/f that starts a valid type name
    let (body, suffix) = split_suffix(&clean);
    let suffix_ty = match suffix {
        Some(sfx) => Some(Ty::from_name(sfx)?),
        None => None,
    };
    let (radix, digits) = if let Some(h) = body.strip_prefix("0x") {
        (16, h)
    } else if let Some(bn) = body.strip_prefix("0b") {
        (2, bn)
    } else {
        (10, body)
    };
    if digits.is_empty() {
        return None;
    }
    let is_float =
        radix == 10 && (digits.contains('.') || digits.contains('e') || digits.contains('E'));
    if is_float || suffix_ty.as_ref().is_some_and(|t| t.is_float()) {
        if radix != 10 {
            return None;
        }
        if suffix_ty.as_ref().is_some_and(|t| !t.is_float()) {
            return None;
        }
        return digits.parse::<f64>().ok().map(|v| Tok::Float(v, suffix_ty));
    }
    u128::from_str_radix(digits, radix)
        .ok()
        .map(|v| Tok::Int(v, suffix_ty))
}

fn split_suffix(s: &str) -> (&str, Option<&str>) {
    let hex = s.starts_with("0x");
    for (idx, ch) in s.char_indices().skip(1) {
        let starts = ch == 'i' || ch == 'u' || (ch == 'f' && !hex);
        if starts && Ty::from_name(&s[idx..]).is_some() {
            return (&s[..idx], Some(&s[idx..]));
        }
    }
    (s, None)
}
