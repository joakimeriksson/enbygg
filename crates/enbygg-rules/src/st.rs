//! IEC 61131-3 Structured Text: lexer and parser.
//!
//! Covers POUs (`PROGRAM`, `FUNCTION_BLOCK`, `FUNCTION`), variable blocks with `CONSTANT`,
//! `RETAIN` and `NON_RETAIN`, the elementary types, one-dimensional arrays, all ST statements,
//! the standard's operator precedence, typed, based, duration and time-of-day literals, and
//! `CONFIGURATION`/`RESOURCE`/`TASK`/`PROGRAM ... WITH` declarations. Keywords are
//! case-insensitive. Pragmas (`{...}`) attach to the declaration they follow on the same line
//! or precede.

use crate::ast::*;
use crate::value::DAY_US;

#[derive(Clone, Debug, PartialEq)]
pub struct ParseError {
    pub span: Span,
    pub message: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.span, self.message)
    }
}

impl std::error::Error for ParseError {}

fn err<T>(span: Span, message: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError {
        span,
        message: message.into(),
    })
}

// ---------------------------------------------------------------------------------------------
// Lexer

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Lit(Literal),
    /// Raw pragma text between the braces.
    Pragma(String),
    /// A direct address after `AT`, as written: `%IX0.3`, `%QW1`.
    Direct(String),
    Assign,    // :=
    Arrow,     // =>
    Range,     // ..
    Pow,       // **
    Le,        // <=
    Ge,        // >=
    Ne,        // <>
    Sym(char), // ( ) [ ] , ; : . = < > + - * / & #
    Eof,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    span: Span,
}

struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn peek(&self, ahead: usize) -> u8 {
        self.src.get(self.pos + ahead).copied().unwrap_or(0)
    }

    fn bump(&mut self) -> u8 {
        let c = self.peek(0);
        self.pos += 1;
        if c == b'\n' {
            self.line += 1;
            self.col = 1;
        } else if c & 0xC0 != 0x80 {
            self.col += 1;
        }
        c
    }

    fn span(&self) -> Span {
        Span {
            line: self.line,
            col: self.col,
        }
    }

    fn tokens(mut self) -> Result<Vec<Token>, ParseError> {
        let mut out = Vec::new();
        loop {
            self.skip_space_and_comments()?;
            let span = self.span();
            let c = self.peek(0);
            let tok = match c {
                0 => {
                    out.push(Token {
                        tok: Tok::Eof,
                        span,
                    });
                    return Ok(out);
                }
                b'{' => {
                    self.bump();
                    let start = self.pos;
                    while self.peek(0) != b'}' {
                        if self.peek(0) == 0 {
                            return err(span, "unterminated pragma: missing `}`");
                        }
                        self.bump();
                    }
                    let text = String::from_utf8_lossy(&self.src[start..self.pos]).into_owned();
                    self.bump();
                    Tok::Pragma(text)
                }
                b'\'' | b'"' => Tok::Lit(Literal::Str(self.string(span)?)),
                b'0'..=b'9' => Tok::Lit(self.number(span, None)?),
                c if c.is_ascii_alphabetic() || c == b'_' => {
                    let word = self.word();
                    if self.peek(0) == b'#' {
                        self.bump();
                        self.typed_literal(&word, span)?
                    } else {
                        Tok::Ident(word)
                    }
                }
                _ => {
                    self.bump();
                    let two = |l: &mut Self, next: u8, tok: Tok, single: Tok| {
                        if l.peek(0) == next {
                            l.bump();
                            tok
                        } else {
                            single
                        }
                    };
                    match c {
                        b':' => two(&mut self, b'=', Tok::Assign, Tok::Sym(':')),
                        b'=' => two(&mut self, b'>', Tok::Arrow, Tok::Sym('=')),
                        b'.' => two(&mut self, b'.', Tok::Range, Tok::Sym('.')),
                        b'*' => two(&mut self, b'*', Tok::Pow, Tok::Sym('*')),
                        b'>' => two(&mut self, b'=', Tok::Ge, Tok::Sym('>')),
                        b'<' => {
                            if self.peek(0) == b'=' {
                                self.bump();
                                Tok::Le
                            } else if self.peek(0) == b'>' {
                                self.bump();
                                Tok::Ne
                            } else {
                                Tok::Sym('<')
                            }
                        }
                        b'(' | b')' | b'[' | b']' | b',' | b';' | b'+' | b'-' | b'/' | b'&'
                        | b'#' => Tok::Sym(c as char),
                        b'%' => {
                            let start = self.pos;
                            while self.peek(0).is_ascii_alphanumeric() || self.peek(0) == b'.' {
                                self.bump();
                            }
                            let text = String::from_utf8_lossy(&self.src[start..self.pos]);
                            Tok::Direct(format!("%{}", text.to_ascii_uppercase()))
                        }
                        _ => {
                            return err(span, format!("unexpected character `{}`", c as char));
                        }
                    }
                }
            };
            out.push(Token { tok, span });
        }
    }

    fn skip_space_and_comments(&mut self) -> Result<(), ParseError> {
        loop {
            match (self.peek(0), self.peek(1)) {
                (c, _) if c.is_ascii_whitespace() => {
                    self.bump();
                }
                (b'/', b'/') => {
                    while !matches!(self.peek(0), b'\n' | 0) {
                        self.bump();
                    }
                }
                (b'(', b'*') | (b'/', b'*') => {
                    let span = self.span();
                    let close = if self.peek(0) == b'(' { b')' } else { b'/' };
                    self.bump();
                    self.bump();
                    let mut depth = 1;
                    while depth > 0 {
                        match (self.peek(0), self.peek(1)) {
                            (0, _) => return err(span, "unterminated comment"),
                            (b'*', c) if c == close => {
                                self.bump();
                                self.bump();
                                depth -= 1;
                            }
                            (b'(', b'*') if close == b')' => {
                                self.bump();
                                self.bump();
                                depth += 1;
                            }
                            _ => {
                                self.bump();
                            }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn word(&mut self) -> String {
        let start = self.pos;
        while self.peek(0).is_ascii_alphanumeric() || self.peek(0) == b'_' {
            self.bump();
        }
        String::from_utf8_lossy(&self.src[start..self.pos]).into_owned()
    }

    fn string(&mut self, span: Span) -> Result<String, ParseError> {
        let quote = self.bump();
        let mut bytes = Vec::new();
        loop {
            match self.bump() {
                0 => return err(span, "unterminated string"),
                c if c == quote => break,
                b'$' => {
                    let e = self.bump();
                    match e.to_ascii_uppercase() {
                        b'$' => bytes.push(b'$'),
                        b'\'' => bytes.push(b'\''),
                        b'"' => bytes.push(b'"'),
                        b'L' | b'N' => bytes.push(b'\n'),
                        b'P' => bytes.push(0x0C),
                        b'R' => bytes.push(b'\r'),
                        b'T' => bytes.push(b'\t'),
                        h1 if h1.is_ascii_hexdigit() => {
                            let h2 = self.bump();
                            let hex = [h1, h2];
                            let s = std::str::from_utf8(&hex).unwrap_or("0");
                            bytes.push(u8::from_str_radix(s, 16).unwrap_or(b'?'));
                        }
                        _ => return err(self.span(), "invalid `$` escape in string"),
                    }
                }
                c => bytes.push(c),
            }
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Digits with `_` separators, in `radix`.
    fn digits(&mut self, radix: u32) -> String {
        let mut s = String::new();
        while (self.peek(0) as char).is_digit(radix) || self.peek(0) == b'_' {
            let c = self.bump();
            if c != b'_' {
                s.push(c as char);
            }
        }
        s
    }

    /// An integer, based integer (`16#FF`) or real; `ty` is the type prefix, if any.
    fn number(&mut self, span: Span, ty: Option<String>) -> Result<Literal, ParseError> {
        let int = self.digits(10);
        if self.peek(0) == b'#' {
            let radix: u32 = int.parse().unwrap_or(0);
            if !matches!(radix, 2 | 8 | 16) {
                return err(span, format!("invalid base {radix}: use 2#, 8# or 16#"));
            }
            self.bump();
            let digits = self.digits(radix);
            return match u64::from_str_radix(&digits, radix) {
                Ok(v) => Ok(Literal::Int(v as i64, ty)),
                Err(_) => err(span, "invalid based number"),
            };
        }
        let mut text = int;
        let mut real = false;
        if self.peek(0) == b'.' && self.peek(1).is_ascii_digit() {
            self.bump();
            text.push('.');
            text.push_str(&self.digits(10));
            real = true;
        }
        if matches!(self.peek(0), b'e' | b'E')
            && (self.peek(1).is_ascii_digit()
                || (matches!(self.peek(1), b'+' | b'-') && self.peek(2).is_ascii_digit()))
        {
            text.push(self.bump() as char);
            if matches!(self.peek(0), b'+' | b'-') {
                text.push(self.bump() as char);
            }
            text.push_str(&self.digits(10));
            real = true;
        }
        if real {
            match text.parse::<f64>() {
                Ok(r) => Ok(Literal::Real(r, ty)),
                Err(_) => err(span, "invalid real number"),
            }
        } else {
            match text.parse::<i64>() {
                Ok(i) => Ok(Literal::Int(i, ty)),
                Err(_) => err(span, "integer too large"),
            }
        }
    }

    /// After `PREFIX#`: durations, times of day, typed literals.
    fn typed_literal(&mut self, prefix: &str, span: Span) -> Result<Tok, ParseError> {
        let upper = prefix.to_ascii_uppercase();
        match upper.as_str() {
            "T" | "TIME" | "LT" | "LTIME" => Ok(Tok::Lit(Literal::Time(self.duration(span)?))),
            "TOD" | "TIME_OF_DAY" | "LTOD" | "LTIME_OF_DAY" => {
                Ok(Tok::Lit(Literal::Tod(self.time_of_day(span)?)))
            }
            "BOOL" => {
                let w = if self.peek(0).is_ascii_digit() {
                    self.digits(10)
                } else {
                    self.word()
                };
                match w.to_ascii_uppercase().as_str() {
                    "TRUE" | "1" => Ok(Tok::Lit(Literal::Bool(true))),
                    "FALSE" | "0" => Ok(Tok::Lit(Literal::Bool(false))),
                    _ => err(span, "invalid BOOL literal"),
                }
            }
            "STRING" | "WSTRING" => Ok(Tok::Lit(Literal::Str(self.string(span)?))),
            "D" | "DATE" | "DT" | "DATE_AND_TIME" | "LDT" => err(
                span,
                "DATE and DATE_AND_TIME are not supported yet; use TOD#",
            ),
            _ if crate::value::Ty::parse(&upper).is_some_and(|t| t.is_num()) => {
                let neg = if self.peek(0) == b'-' {
                    self.bump();
                    true
                } else {
                    false
                };
                if !self.peek(0).is_ascii_digit() {
                    return err(span, format!("expected a number after {prefix}#"));
                }
                let lit = self.number(span, Some(upper))?;
                Ok(Tok::Lit(match (lit, neg) {
                    (Literal::Int(i, t), true) => Literal::Int(-i, t),
                    (Literal::Real(r, t), true) => Literal::Real(-r, t),
                    (l, _) => l,
                }))
            }
            _ => err(span, format!("unknown literal prefix `{prefix}#`")),
        }
    }

    /// `1d2h30m10s500ms`, `1.5s`, `-5s`; returns microseconds.
    fn duration(&mut self, span: Span) -> Result<i64, ParseError> {
        let neg = if self.peek(0) == b'-' {
            self.bump();
            true
        } else {
            false
        };
        let mut total: f64 = 0.0;
        let mut any = false;
        loop {
            if !self.peek(0).is_ascii_digit() {
                break;
            }
            let mut num = self.digits(10);
            if self.peek(0) == b'.' && self.peek(1).is_ascii_digit() {
                self.bump();
                num.push('.');
                num.push_str(&self.digits(10));
            }
            let value: f64 = num.parse().unwrap_or(0.0);
            let start = self.pos;
            while self.peek(0).is_ascii_alphabetic() {
                self.bump();
            }
            let unit = String::from_utf8_lossy(&self.src[start..self.pos]).to_ascii_lowercase();
            let scale = match unit.as_str() {
                "d" => 86_400e6,
                "h" => 3_600e6,
                "m" => 60e6,
                "s" => 1e6,
                "ms" => 1e3,
                "us" => 1.0,
                "ns" => 1e-3,
                "" => return err(span, "duration needs a unit: d, h, m, s, ms, us or ns"),
                u => return err(span, format!("unknown duration unit `{u}`")),
            };
            total += value * scale;
            any = true;
            if self.peek(0) == b'_' {
                self.bump();
            }
        }
        if !any {
            return err(span, "invalid duration literal, e.g. T#5m or T#1h30m");
        }
        let us = total.round() as i64;
        Ok(if neg { -us } else { us })
    }

    /// `hh:mm[:ss[.frac]]`; returns microseconds since midnight.
    fn time_of_day(&mut self, span: Span) -> Result<i64, ParseError> {
        let mut parts = Vec::new();
        loop {
            let d = self.digits(10);
            if d.is_empty() {
                return err(span, "invalid time of day, e.g. TOD#07:30 or TOD#22:15:00");
            }
            let mut frac: f64 = 0.0;
            if parts.len() == 2 && self.peek(0) == b'.' {
                self.bump();
                let f = self.digits(10);
                frac = format!("0.{f}").parse().unwrap_or(0.0);
            }
            parts.push((d.parse::<i64>().unwrap_or(99), frac));
            if self.peek(0) == b':' && parts.len() < 3 {
                self.bump();
            } else {
                break;
            }
        }
        let (h, m, s) = match parts.as_slice() {
            [(h, _), (m, _)] => (*h, *m, (0, 0.0)),
            [(h, _), (m, _), s] => (*h, *m, *s),
            _ => return err(span, "invalid time of day, e.g. TOD#07:30"),
        };
        if h > 23 || m > 59 || s.0 > 59 {
            return err(span, "time of day out of range");
        }
        let us = ((h * 3600 + m * 60 + s.0) * 1_000_000) + (s.1 * 1e6_f64).round() as i64;
        Ok(us.rem_euclid(DAY_US))
    }
}

// ---------------------------------------------------------------------------------------------
// Parser

/// Parse a Structured Text source file.
pub fn parse(src: &str) -> Result<Unit, ParseError> {
    let tokens = Lexer::new(src).tokens()?;
    Parser { tokens, pos: 0 }.unit()
}

/// The node-local entity a direct address binds to: `%IX0.3` is `io.ix0_3`, `%QW1` is `io.qw1`.
/// A PLC node maps these to its pins; the server has none. Bit addresses (`X`, or no size) need
/// a BOOL, word addresses (`W`) a number.
pub fn direct_entity(addr: &str, ty: &TypeRef) -> Result<String, String> {
    let usage = "a direct address is %I (input) or %Q (output), then X for a bit or W for a word, \
                 then its number: %IX0.3, %QX1.0, %IW2";
    let rest = addr.strip_prefix('%').unwrap_or(addr);
    let mut chars = rest.chars();
    let area = chars.next().ok_or_else(|| usage.to_string())?;
    if area == 'M' {
        return Err("memory addresses (%M) are not supported: use a VAR RETAIN variable".into());
    }
    if area != 'I' && area != 'Q' {
        return Err(usage.into());
    }
    let tail: String = chars.collect();
    let (size, number) = match tail.chars().next() {
        Some(c) if c.is_ascii_digit() => ('X', tail.as_str()),
        Some(c @ ('X' | 'W')) => (c, &tail[1..]),
        Some('B' | 'D' | 'L') => {
            return Err("only bit (X) and word (W) addresses are supported".into());
        }
        _ => return Err(usage.into()),
    };
    let parts: Vec<&str> = number.split('.').collect();
    let valid = |p: &&str| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit());
    let ok = match size {
        'X' => parts.len() <= 2 && parts.iter().all(valid),
        _ => parts.len() == 1 && parts.iter().all(valid),
    };
    if !ok {
        return Err(usage.into());
    }
    let ty_name = match ty {
        TypeRef::Named(n) => n.to_ascii_uppercase(),
        TypeRef::Array { .. } => {
            return Err("a direct address needs a single value, not an array".into());
        }
    };
    let numeric = [
        "INT", "UINT", "DINT", "UDINT", "SINT", "USINT", "WORD", "REAL", "LREAL",
    ];
    match size {
        'X' if ty_name != "BOOL" => {
            return Err(format!("{addr} is a bit: declare it BOOL, not {ty_name}"));
        }
        'W' if !numeric.contains(&ty_name.as_str()) => {
            return Err(format!(
                "{addr} is a word: declare it INT, WORD or REAL, not {ty_name}"
            ));
        }
        _ => {}
    }
    Ok(format!(
        "io.{}{}{}",
        area.to_ascii_lowercase(),
        size.to_ascii_lowercase(),
        parts.join("_")
    ))
}

/// Parse a single ST expression (used by `{expr ...}` pragmas and tests).
pub fn parse_expr(src: &str) -> Result<Expr, ParseError> {
    let tokens = Lexer::new(src).tokens()?;
    let mut p = Parser { tokens, pos: 0 };
    let e = p.expr()?;
    p.expect_eof()?;
    Ok(e)
}

/// Parse the text inside a pragma's braces.
pub fn parse_pragma(text: &str, span: Span) -> Result<Pragma, ParseError> {
    let tokens = Lexer::new(text)
        .tokens()
        .map_err(|e| ParseError { span, ..e })?;
    let mut p = Parser { tokens, pos: 0 };
    let name = match p.next().tok {
        Tok::Ident(n) => n,
        _ => {
            return err(
                span,
                "a pragma starts with a name, e.g. {entity 'light.hallway'}",
            );
        }
    };
    let mut args = Vec::new();
    loop {
        match p.peek().clone() {
            Tok::Eof => break,
            Tok::Sym(',') => {
                p.next();
            }
            Tok::Ident(key) if p.peek_at(1) == &Tok::Assign => {
                p.next();
                p.next();
                args.push(PragmaArg::Named(key, p.pragma_literal(span)?));
            }
            // `key 'value'` reads as `key := 'value'`.
            Tok::Ident(key)
                if !key.eq_ignore_ascii_case("TRUE")
                    && !key.eq_ignore_ascii_case("FALSE")
                    && matches!(p.peek_at(1), Tok::Lit(_)) =>
            {
                p.next();
                args.push(PragmaArg::Named(key, p.pragma_literal(span)?));
            }
            _ => args.push(PragmaArg::Value(p.pragma_literal(span)?)),
        }
    }
    Ok(Pragma { name, args, span })
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

const RESERVED: &[&str] = &[
    "IF",
    "THEN",
    "ELSIF",
    "ELSE",
    "END_IF",
    "CASE",
    "OF",
    "END_CASE",
    "FOR",
    "TO",
    "BY",
    "DO",
    "END_FOR",
    "WHILE",
    "END_WHILE",
    "REPEAT",
    "UNTIL",
    "END_REPEAT",
    "EXIT",
    "CONTINUE",
    "RETURN",
    "AND",
    "OR",
    "XOR",
    "NOT",
    "MOD",
    "VAR",
    "END_VAR",
    "TRUE",
    "FALSE",
];

impl Parser {
    fn peek(&self) -> &Tok {
        self.peek_at(0)
    }

    fn peek_at(&self, ahead: usize) -> &Tok {
        let i = (self.pos + ahead).min(self.tokens.len() - 1);
        &self.tokens[i].tok
    }

    fn span(&self) -> Span {
        self.tokens[self.pos.min(self.tokens.len() - 1)].span
    }

    fn next(&mut self) -> Token {
        let t = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Ident(w) if w.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<(), ParseError> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            err(
                self.span(),
                format!("expected `{kw}`, found {}", self.describe()),
            )
        }
    }

    fn eat_sym(&mut self, c: char) -> bool {
        if self.peek() == &Tok::Sym(c) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_sym(&mut self, c: char) -> Result<(), ParseError> {
        if self.eat_sym(c) {
            Ok(())
        } else {
            err(
                self.span(),
                format!("expected `{c}`, found {}", self.describe()),
            )
        }
    }

    fn expect_tok(&mut self, tok: Tok, what: &str) -> Result<(), ParseError> {
        if *self.peek() == tok {
            self.next();
            Ok(())
        } else {
            err(
                self.span(),
                format!("expected `{what}`, found {}", self.describe()),
            )
        }
    }

    fn expect_eof(&mut self) -> Result<(), ParseError> {
        if *self.peek() == Tok::Eof {
            Ok(())
        } else {
            err(self.span(), format!("unexpected {}", self.describe()))
        }
    }

    fn describe(&self) -> String {
        match self.peek() {
            Tok::Ident(w) => format!("`{w}`"),
            Tok::Lit(l) => format!("`{}`", l.as_text()),
            Tok::Pragma(_) => "a pragma".into(),
            Tok::Direct(a) => format!("`{a}`"),
            Tok::Assign => "`:=`".into(),
            Tok::Arrow => "`=>`".into(),
            Tok::Range => "`..`".into(),
            Tok::Pow => "`**`".into(),
            Tok::Le => "`<=`".into(),
            Tok::Ge => "`>=`".into(),
            Tok::Ne => "`<>`".into(),
            Tok::Sym(c) => format!("`{c}`"),
            Tok::Eof => "the end of the file".into(),
        }
    }

    fn ident(&mut self) -> Result<String, ParseError> {
        match self.peek().clone() {
            Tok::Ident(w) if !RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r)) => {
                self.next();
                Ok(w)
            }
            _ => err(
                self.span(),
                format!("expected a name, found {}", self.describe()),
            ),
        }
    }

    fn pragmas(&mut self) -> Result<Vec<Pragma>, ParseError> {
        let mut out = Vec::new();
        while let Tok::Pragma(text) = self.peek().clone() {
            let span = self.span();
            self.next();
            out.push(parse_pragma(&text, span)?);
        }
        Ok(out)
    }

    fn pragma_literal(&mut self, span: Span) -> Result<Literal, ParseError> {
        let neg = self.eat_sym('-');
        match self.next().tok {
            Tok::Lit(Literal::Int(i, t)) => Ok(Literal::Int(if neg { -i } else { i }, t)),
            Tok::Lit(Literal::Real(r, t)) => Ok(Literal::Real(if neg { -r } else { r }, t)),
            Tok::Lit(l) if !neg => Ok(l),
            Tok::Ident(w) if w.eq_ignore_ascii_case("TRUE") => Ok(Literal::Bool(true)),
            Tok::Ident(w) if w.eq_ignore_ascii_case("FALSE") => Ok(Literal::Bool(false)),
            Tok::Ident(w) if !neg => Ok(Literal::Str(w)),
            _ => err(
                span,
                "invalid pragma argument: use 'text', a number or name := value",
            ),
        }
    }

    // --- top level ---

    fn unit(&mut self) -> Result<Unit, ParseError> {
        let mut unit = Unit::default();
        loop {
            let pragmas = self.pragmas()?;
            if *self.peek() == Tok::Eof {
                return Ok(unit);
            }
            let span = self.span();
            if self.eat_kw("PROGRAM") {
                unit.pous
                    .push(self.pou(PouKind::Program, "END_PROGRAM", span, pragmas)?);
            } else if self.eat_kw("FUNCTION_BLOCK") {
                unit.pous.push(self.pou(
                    PouKind::FunctionBlock,
                    "END_FUNCTION_BLOCK",
                    span,
                    pragmas,
                )?);
            } else if self.eat_kw("FUNCTION") {
                let placeholder = PouKind::Function(TypeRef::Named(String::new()));
                unit.pous
                    .push(self.pou(placeholder, "END_FUNCTION", span, pragmas)?);
            } else if self.is_kw("VAR_GLOBAL") {
                unit.globals.push(self.var_block()?);
            } else if self.eat_kw("CONFIGURATION") {
                if unit.config.is_some() {
                    return err(span, "only one CONFIGURATION per file");
                }
                let (config, globals) = self.configuration()?;
                unit.globals.extend(globals);
                unit.config = Some(config);
            } else if self.is_kw("TYPE") {
                return err(span, "TYPE declarations are not supported yet");
            } else {
                return err(
                    span,
                    format!(
                        "expected PROGRAM, FUNCTION_BLOCK, FUNCTION, VAR_GLOBAL or CONFIGURATION, \
                         found {}",
                        self.describe()
                    ),
                );
            }
        }
    }

    fn pou(
        &mut self,
        kind: PouKind,
        end: &str,
        span: Span,
        pragmas: Vec<Pragma>,
    ) -> Result<Pou, ParseError> {
        let name = self.ident()?;
        let mut kind = kind;
        if matches!(kind, PouKind::Function(_)) {
            self.expect_sym(':')?;
            kind = PouKind::Function(self.type_ref()?);
        }
        let mut vars = Vec::new();
        loop {
            self.pragmas()?;
            if self.is_var_kw() {
                vars.push(self.var_block()?);
            } else {
                break;
            }
        }
        let body = self.stmts(&[end])?;
        self.expect_kw(end)?;
        Ok(Pou {
            name,
            kind,
            vars,
            body,
            span,
            pragmas,
        })
    }

    fn is_var_kw(&self) -> bool {
        [
            "VAR",
            "VAR_INPUT",
            "VAR_OUTPUT",
            "VAR_IN_OUT",
            "VAR_TEMP",
            "VAR_EXTERNAL",
            "VAR_GLOBAL",
        ]
        .iter()
        .any(|k| self.is_kw(k))
    }

    fn var_block(&mut self) -> Result<VarBlock, ParseError> {
        let span = self.span();
        let Tok::Ident(kw) = self.next().tok else {
            return err(span, "expected a VAR block");
        };
        let class = match kw.to_ascii_uppercase().as_str() {
            "VAR" => VarClass::Local,
            "VAR_INPUT" => VarClass::Input,
            "VAR_OUTPUT" => VarClass::Output,
            "VAR_IN_OUT" => VarClass::InOut,
            "VAR_TEMP" => VarClass::Temp,
            "VAR_EXTERNAL" => VarClass::External,
            "VAR_GLOBAL" => VarClass::Global,
            _ => return err(span, "expected a VAR block"),
        };
        let mut block = VarBlock {
            class,
            retain: Retain::Unspecified,
            constant: false,
            vars: Vec::new(),
        };
        loop {
            if self.eat_kw("CONSTANT") {
                block.constant = true;
            } else if self.eat_kw("RETAIN") {
                block.retain = Retain::Retain;
            } else if self.eat_kw("NON_RETAIN") {
                block.retain = Retain::NonRetain;
            } else if self.eat_kw("PERSISTENT") {
                block.retain = Retain::Retain;
            } else {
                break;
            }
        }
        let mut pending = Vec::new();
        loop {
            pending.extend(self.pragmas()?);
            if self.eat_kw("END_VAR") {
                break;
            }
            let span = self.span();
            let mut names = vec![self.ident()?];
            while self.eat_sym(',') {
                names.push(self.ident()?);
            }
            let mut at = None;
            if self.eat_kw("AT") {
                let aspan = self.span();
                let Tok::Direct(addr) = self.peek().clone() else {
                    return err(aspan, "write a direct address after AT, e.g. AT %IX0.0");
                };
                self.next();
                if names.len() > 1 {
                    return err(
                        aspan,
                        "AT gives one variable an address: declare them one by one",
                    );
                }
                at = Some((addr, aspan));
            }
            self.expect_sym(':')?;
            let ty = self.type_ref()?;
            let mut pragmas = std::mem::take(&mut pending);
            if let Some((addr, aspan)) = at {
                let entity = direct_entity(&addr, &ty).map_err(|m| ParseError {
                    span: aspan,
                    message: m,
                })?;
                pragmas.push(Pragma {
                    name: "entity".into(),
                    args: vec![PragmaArg::Value(Literal::Str(entity))],
                    span: aspan,
                });
            }
            pragmas.extend(self.pragmas()?);
            let init = if self.peek() == &Tok::Assign {
                self.next();
                Some(self.initializer()?)
            } else {
                None
            };
            pragmas.extend(self.pragmas()?);
            let semi_line = self.span().line;
            self.expect_sym(';')?;
            // Pragmas after `;` on the same line belong to this declaration.
            while let Tok::Pragma(text) = self.peek().clone() {
                let pspan = self.span();
                if pspan.line != semi_line {
                    break;
                }
                self.next();
                pragmas.push(parse_pragma(&text, pspan)?);
            }
            for name in names {
                block.vars.push(VarDecl {
                    name,
                    ty: ty.clone(),
                    init: init.clone(),
                    pragmas: pragmas.clone(),
                    span,
                });
            }
        }
        Ok(block)
    }

    fn type_ref(&mut self) -> Result<TypeRef, ParseError> {
        let span = self.span();
        if self.eat_kw("ARRAY") {
            self.expect_sym('[')?;
            let lo = self.const_int()?;
            self.expect_tok(Tok::Range, "..")?;
            let hi = self.const_int()?;
            if self.eat_sym(',') {
                return err(span, "multi-dimensional arrays are not supported yet");
            }
            self.expect_sym(']')?;
            self.expect_kw("OF")?;
            let elem = self.type_ref()?;
            if hi < lo {
                return err(span, "array upper bound is below its lower bound");
            }
            if hi - lo >= 65_536 {
                return err(span, "arrays are limited to 65536 elements");
            }
            return Ok(TypeRef::Array {
                lo,
                hi,
                elem: Box::new(elem),
            });
        }
        let name = self.ident()?;
        if name.eq_ignore_ascii_case("STRING") || name.eq_ignore_ascii_case("WSTRING") {
            // Length limits are accepted and ignored.
            if self.eat_sym('[') {
                self.const_int()?;
                self.expect_sym(']')?;
            } else if self.peek() == &Tok::Sym('(') && matches!(self.peek_at(1), Tok::Lit(_)) {
                self.next();
                self.const_int()?;
                self.expect_sym(')')?;
            }
        }
        Ok(TypeRef::Named(name))
    }

    fn const_int(&mut self) -> Result<i64, ParseError> {
        let neg = self.eat_sym('-');
        match self.next() {
            Token {
                tok: Tok::Lit(Literal::Int(i, _)),
                ..
            } => Ok(if neg { -i } else { i }),
            t => err(t.span, "expected an integer constant"),
        }
    }

    /// An initial value: an expression, or `[1, 2, 3(0)]` for arrays.
    fn initializer(&mut self) -> Result<Expr, ParseError> {
        let span = self.span();
        if self.eat_sym('[') {
            let mut items = Vec::new();
            loop {
                // `n(value)` repeats value n times.
                if let (Tok::Lit(Literal::Int(n, None)), Tok::Sym('(')) =
                    (self.peek().clone(), self.peek_at(1).clone())
                {
                    self.next();
                    self.next();
                    let v = self.expr()?;
                    self.expect_sym(')')?;
                    for _ in 0..n.clamp(0, 65_536) {
                        items.push(Arg {
                            name: None,
                            value: v.clone(),
                            output: false,
                            negate: false,
                        });
                    }
                } else {
                    items.push(Arg {
                        name: None,
                        value: self.expr()?,
                        output: false,
                        negate: false,
                    });
                }
                if !self.eat_sym(',') {
                    break;
                }
            }
            self.expect_sym(']')?;
            // Represented as a call to the pseudo-function `__ARRAY`.
            return Ok(Expr::Call("__ARRAY".into(), items, span));
        }
        self.expr()
    }

    fn configuration(&mut self) -> Result<(Configuration, Vec<VarBlock>), ParseError> {
        let mut config = Configuration {
            name: self.ident()?,
            ..Default::default()
        };
        let mut globals = Vec::new();
        let mut in_resource = false;
        loop {
            self.pragmas()?;
            let span = self.span();
            if self.is_kw("VAR_GLOBAL") {
                globals.push(self.var_block()?);
            } else if self.eat_kw("RESOURCE") {
                self.ident()?;
                if self.eat_kw("ON") {
                    self.ident()?;
                }
                in_resource = true;
            } else if self.eat_kw("END_RESOURCE") {
                if !in_resource {
                    return err(span, "END_RESOURCE without RESOURCE");
                }
                in_resource = false;
            } else if self.eat_kw("TASK") {
                config.tasks.push(self.task(span)?);
            } else if self.eat_kw("PROGRAM") {
                let name = self.ident()?;
                let task = if self.eat_kw("WITH") {
                    Some(self.ident()?)
                } else {
                    None
                };
                self.expect_sym(':')?;
                let ty = self.ident()?;
                if self.peek() == &Tok::Sym('(') {
                    return err(
                        self.span(),
                        "program instance parameters are not supported: use VAR_GLOBAL",
                    );
                }
                self.expect_sym(';')?;
                config.programs.push(ProgramInstance {
                    name,
                    task,
                    ty,
                    span,
                });
            } else if self.eat_kw("END_CONFIGURATION") {
                if in_resource {
                    return err(span, "missing END_RESOURCE");
                }
                return Ok((config, globals));
            } else {
                return err(
                    span,
                    format!(
                        "expected RESOURCE, TASK, PROGRAM, VAR_GLOBAL or END_CONFIGURATION, \
                         found {}",
                        self.describe()
                    ),
                );
            }
        }
    }

    fn task(&mut self, span: Span) -> Result<TaskDecl, ParseError> {
        let mut task = TaskDecl {
            name: self.ident()?,
            interval: None,
            single: None,
            priority: None,
            span,
        };
        self.expect_sym('(')?;
        loop {
            let pspan = self.span();
            let key = self.ident()?;
            self.expect_tok(Tok::Assign, ":=")?;
            let value = self.expr()?;
            match key.to_ascii_uppercase().as_str() {
                "INTERVAL" => task.interval = Some(value),
                "SINGLE" => task.single = Some(value),
                "PRIORITY" => task.priority = Some(value),
                _ => return err(pspan, format!("unknown task parameter `{key}`")),
            }
            if !self.eat_sym(',') {
                break;
            }
        }
        self.expect_sym(')')?;
        self.expect_sym(';')?;
        Ok(task)
    }

    // --- statements ---

    /// Statements until one of the `end` keywords (not consumed).
    fn stmts(&mut self, end: &[&str]) -> Result<Vec<Stmt>, ParseError> {
        let mut out = Vec::new();
        loop {
            self.pragmas()?;
            if end.iter().any(|k| self.is_kw(k)) {
                return Ok(out);
            }
            let other_end =
                matches!(self.peek(), Tok::Ident(w) if w.to_ascii_uppercase().starts_with("END_"));
            if *self.peek() == Tok::Eof || other_end {
                let open = end.last().copied().unwrap_or("END");
                return err(
                    self.span(),
                    format!("expected `{open}`, found {}", self.describe()),
                );
            }
            if self.eat_sym(';') {
                continue;
            }
            out.push(self.stmt()?);
        }
    }

    fn stmt(&mut self) -> Result<Stmt, ParseError> {
        let span = self.span();
        let s = if self.eat_kw("IF") {
            let mut branches = Vec::new();
            let cond = self.expr()?;
            self.expect_kw("THEN")?;
            branches.push((cond, self.stmts(&["ELSIF", "ELSE", "END_IF"])?));
            let mut otherwise = Vec::new();
            loop {
                if self.eat_kw("ELSIF") {
                    let cond = self.expr()?;
                    self.expect_kw("THEN")?;
                    branches.push((cond, self.stmts(&["ELSIF", "ELSE", "END_IF"])?));
                } else if self.eat_kw("ELSE") {
                    otherwise = self.stmts(&["END_IF"])?;
                } else {
                    self.expect_kw("END_IF")?;
                    break;
                }
            }
            Stmt::If {
                branches,
                otherwise,
                span,
            }
        } else if self.eat_kw("CASE") {
            let selector = self.expr()?;
            self.expect_kw("OF")?;
            let mut arms = Vec::new();
            let mut otherwise = Vec::new();
            loop {
                if self.eat_kw("ELSE") {
                    otherwise = self.stmts(&["END_CASE"])?;
                    self.expect_kw("END_CASE")?;
                    break;
                }
                if self.eat_kw("END_CASE") {
                    break;
                }
                let mut labels = Vec::new();
                loop {
                    let a = self.expr()?;
                    if self.peek() == &Tok::Range {
                        self.next();
                        labels.push(CaseLabel::Range(a, self.expr()?));
                    } else {
                        labels.push(CaseLabel::Value(a));
                    }
                    if !self.eat_sym(',') {
                        break;
                    }
                }
                self.expect_sym(':')?;
                let body = self.case_body()?;
                arms.push((labels, body));
            }
            Stmt::Case {
                selector,
                arms,
                otherwise,
                span,
            }
        } else if self.eat_kw("FOR") {
            let var = self.ident()?;
            self.expect_tok(Tok::Assign, ":=")?;
            let from = self.expr()?;
            self.expect_kw("TO")?;
            let to = self.expr()?;
            let by = if self.eat_kw("BY") {
                Some(self.expr()?)
            } else {
                None
            };
            self.expect_kw("DO")?;
            let body = self.stmts(&["END_FOR"])?;
            self.expect_kw("END_FOR")?;
            Stmt::For {
                var,
                from,
                to,
                by,
                body,
                span,
            }
        } else if self.eat_kw("WHILE") {
            let cond = self.expr()?;
            self.expect_kw("DO")?;
            let body = self.stmts(&["END_WHILE"])?;
            self.expect_kw("END_WHILE")?;
            Stmt::While { cond, body, span }
        } else if self.eat_kw("REPEAT") {
            let body = self.stmts(&["UNTIL"])?;
            self.expect_kw("UNTIL")?;
            let until = self.expr()?;
            self.expect_kw("END_REPEAT")?;
            Stmt::Repeat { body, until, span }
        } else if self.eat_kw("EXIT") {
            Stmt::Exit(span)
        } else if self.eat_kw("CONTINUE") {
            Stmt::Continue(span)
        } else if self.eat_kw("RETURN") {
            Stmt::Return(span)
        } else {
            let target = self.postfix()?;
            if self.peek() == &Tok::Assign {
                self.next();
                let value = self.expr()?;
                Stmt::Assign {
                    target,
                    value,
                    span,
                }
            } else if let Expr::Call(name, args, cspan) = target {
                Stmt::Call {
                    target: Expr::Name(name, cspan),
                    args,
                    span,
                }
            } else if self.peek() == &Tok::Sym('=') {
                return err(self.span(), "use `:=` to assign; `=` compares");
            } else {
                return err(
                    self.span(),
                    format!("expected `:=` or a call, found {}", self.describe()),
                );
            }
        };
        if !matches!(
            s,
            Stmt::If { .. }
                | Stmt::Case { .. }
                | Stmt::For { .. }
                | Stmt::While { .. }
                | Stmt::Repeat { .. }
        ) || self.peek() == &Tok::Sym(';')
        {
            self.expect_sym(';')?;
        }
        Ok(s)
    }

    /// The statements of one CASE arm: up to the next label (`expr :` / `expr ..`), `ELSE` or
    /// `END_CASE`.
    fn case_body(&mut self) -> Result<Vec<Stmt>, ParseError> {
        let mut out = Vec::new();
        loop {
            self.pragmas()?;
            if self.is_kw("ELSE") || self.is_kw("END_CASE") || self.at_case_label() {
                return Ok(out);
            }
            if *self.peek() == Tok::Eof {
                return err(self.span(), "expected `END_CASE`");
            }
            if self.eat_sym(';') {
                continue;
            }
            out.push(self.stmt()?);
        }
    }

    /// Whether the tokens ahead form a CASE label: constants separated by `,`/`..`, then `:`.
    fn at_case_label(&self) -> bool {
        let mut i = 0;
        loop {
            if let Tok::Sym('-') = self.peek_at(i) {
                i += 1
            }
            match self.peek_at(i) {
                Tok::Lit(_) => {}
                Tok::Ident(w) if !RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r)) => {
                    // An identifier label (a constant) is followed directly by `:`, `,` or `..`.
                }
                _ => return false,
            }
            i += 1;
            match self.peek_at(i) {
                Tok::Sym(':') => return true,
                Tok::Sym(',') | Tok::Range => i += 1,
                _ => return false,
            }
        }
    }

    // --- expressions, by precedence (IEC 61131-3 table 71) ---

    pub fn expr(&mut self) -> Result<Expr, ParseError> {
        self.binary(0)
    }

    fn binop(&self, level: u8) -> Option<BinOp> {
        let t = self.peek();
        let kw = |k: &str| matches!(t, Tok::Ident(w) if w.eq_ignore_ascii_case(k));
        match level {
            0 if kw("OR") => Some(BinOp::Or),
            1 if kw("XOR") => Some(BinOp::Xor),
            2 if kw("AND") || *t == Tok::Sym('&') => Some(BinOp::And),
            3 if *t == Tok::Sym('=') => Some(BinOp::Eq),
            3 if *t == Tok::Ne => Some(BinOp::Ne),
            4 if *t == Tok::Sym('<') => Some(BinOp::Lt),
            4 if *t == Tok::Le => Some(BinOp::Le),
            4 if *t == Tok::Sym('>') => Some(BinOp::Gt),
            4 if *t == Tok::Ge => Some(BinOp::Ge),
            5 if *t == Tok::Sym('+') => Some(BinOp::Add),
            5 if *t == Tok::Sym('-') => Some(BinOp::Sub),
            6 if *t == Tok::Sym('*') => Some(BinOp::Mul),
            6 if *t == Tok::Sym('/') => Some(BinOp::Div),
            6 if kw("MOD") => Some(BinOp::Mod),
            _ => None,
        }
    }

    fn binary(&mut self, level: u8) -> Result<Expr, ParseError> {
        if level == 7 {
            return self.power();
        }
        let mut lhs = self.binary(level + 1)?;
        while let Some(op) = self.binop(level) {
            let span = self.span();
            self.next();
            let rhs = self.binary(level + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs), span);
        }
        Ok(lhs)
    }

    /// `**` is left-associative in IEC 61131-3 and binds looser than unary operators.
    fn power(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.unary()?;
        while self.peek() == &Tok::Pow {
            let span = self.span();
            self.next();
            let rhs = self.unary()?;
            lhs = Expr::Binary(BinOp::Pow, Box::new(lhs), Box::new(rhs), span);
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, ParseError> {
        let span = self.span();
        if self.eat_sym('-') {
            let e = self.unary()?;
            return Ok(match e {
                Expr::Lit(Literal::Int(i, t), _) => Expr::Lit(Literal::Int(-i, t), span),
                Expr::Lit(Literal::Real(r, t), _) => Expr::Lit(Literal::Real(-r, t), span),
                Expr::Lit(Literal::Time(t), _) => Expr::Lit(Literal::Time(-t), span),
                e => Expr::Unary(UnOp::Neg, Box::new(e), span),
            });
        }
        if self.eat_sym('+') {
            return self.unary();
        }
        if self.eat_kw("NOT") {
            return Ok(Expr::Unary(UnOp::Not, Box::new(self.unary()?), span));
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.primary()?;
        loop {
            let span = self.span();
            if self.eat_sym('.') {
                let field = self.ident()?;
                e = Expr::Field(Box::new(e), field, span);
            } else if self.eat_sym('[') {
                let idx = self.expr()?;
                if self.eat_sym(',') {
                    return err(span, "multi-dimensional arrays are not supported yet");
                }
                self.expect_sym(']')?;
                e = Expr::Index(Box::new(e), Box::new(idx), span);
            } else if self.peek() == &Tok::Sym('(') {
                let Expr::Name(name, nspan) = e else {
                    return err(span, "only names can be called");
                };
                self.next();
                let args = self.args()?;
                e = Expr::Call(name, args, nspan);
            } else {
                return Ok(e);
            }
        }
    }

    fn args(&mut self) -> Result<Vec<Arg>, ParseError> {
        let mut args = Vec::new();
        if self.eat_sym(')') {
            return Ok(args);
        }
        loop {
            let negate = self.is_kw("NOT")
                && matches!(self.peek_at(1), Tok::Ident(_))
                && self.peek_at(2) == &Tok::Arrow;
            if negate {
                self.next();
            }
            if let (Tok::Ident(name), Tok::Assign | Tok::Arrow) =
                (self.peek().clone(), self.peek_at(1).clone())
            {
                self.next();
                let output = self.next().tok == Tok::Arrow;
                let value = if output && matches!(self.peek(), Tok::Sym(',' | ')')) {
                    // `Q =>` with no target: ignore the output.
                    Expr::Lit(Literal::Bool(false), self.span())
                } else {
                    self.expr()?
                };
                args.push(Arg {
                    name: Some(name),
                    value,
                    output,
                    negate,
                });
            } else {
                args.push(Arg {
                    name: None,
                    value: self.expr()?,
                    output: false,
                    negate: false,
                });
            }
            if self.eat_sym(')') {
                return Ok(args);
            }
            self.expect_sym(',')?;
        }
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        let t = self.next();
        match t.tok {
            Tok::Lit(l) => Ok(Expr::Lit(l, t.span)),
            Tok::Sym('(') => {
                let e = self.expr()?;
                self.expect_sym(')')?;
                Ok(e)
            }
            Tok::Ident(w) if w.eq_ignore_ascii_case("TRUE") => {
                Ok(Expr::Lit(Literal::Bool(true), t.span))
            }
            Tok::Ident(w) if w.eq_ignore_ascii_case("FALSE") => {
                Ok(Expr::Lit(Literal::Bool(false), t.span))
            }
            Tok::Ident(w) if !RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r)) => {
                Ok(Expr::Name(w, t.span))
            }
            _ => {
                self.pos -= 1;
                err(
                    t.span,
                    format!("expected a value, found {}", self.describe()),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals() {
        let lit = |s: &str| match parse_expr(s).unwrap() {
            Expr::Lit(l, _) => l,
            e => panic!("{e:?}"),
        };
        assert_eq!(lit("T#1h30m"), Literal::Time(5_400_000_000));
        assert_eq!(lit("t#1.5s"), Literal::Time(1_500_000));
        assert_eq!(lit("TIME#5m_10s"), Literal::Time(310_000_000));
        assert_eq!(lit("T#-250ms"), Literal::Time(-250_000));
        assert_eq!(lit("TOD#07:30"), Literal::Tod(27_000_000_000));
        assert_eq!(lit("16#FF"), Literal::Int(255, None));
        assert_eq!(lit("2#1010_1010"), Literal::Int(170, None));
        assert_eq!(lit("INT#-5"), Literal::Int(-5, Some("INT".into())));
        assert_eq!(lit("1_000"), Literal::Int(1000, None));
        assert_eq!(lit("1.5E3"), Literal::Real(1500.0, None));
        assert_eq!(lit("'it$'s $N'"), Literal::Str("it's \n".into()));
        assert_eq!(lit("BOOL#1"), Literal::Bool(true));
    }

    #[test]
    fn precedence() {
        // a OR b AND NOT c = 1 + 2 * 3  parses as  a OR (b AND ((NOT c) = (1 + (2 * 3))))
        let e = parse_expr("a OR b AND NOT c = 1 + 2 * 3").unwrap();
        let Expr::Binary(BinOp::Or, _, rhs, _) = e else {
            panic!()
        };
        let Expr::Binary(BinOp::And, _, rhs, _) = *rhs else {
            panic!()
        };
        let Expr::Binary(BinOp::Eq, lhs, rhs, _) = *rhs else {
            panic!()
        };
        assert!(matches!(*lhs, Expr::Unary(UnOp::Not, ..)));
        assert!(matches!(*rhs, Expr::Binary(BinOp::Add, ..)));
        // Unary minus binds tighter than **.
        let e = parse_expr("-2 ** 2").unwrap();
        assert!(matches!(e, Expr::Binary(BinOp::Pow, ..)));
    }

    #[test]
    fn program_with_pragmas_and_config() {
        let src = r#"
            (* Hallway light (* nested *) *)
            {title 'Hallway light'}
            PROGRAM HallwayLight
            VAR_INPUT
              motion   : BOOL; {entity 'binary_sensor.hallway_motion'}
              {entity 'sun.sun' is 'below_horizon'}
              sun_down : BOOL;
            END_VAR
            VAR_OUTPUT
              lamp : BOOL; {entity 'light.hallway' brightness_pct := 60}
            END_VAR
            VAR RETAIN
              count : INT := 0;
              table : ARRAY[1..3] OF INT := [1, 2(7)];
            END_VAR
            VAR
              off_delay : TOF;
            END_VAR
            off_delay(IN := motion AND sun_down, PT := T#5m, Q => lamp);
            IF off_delay.Q AND NOT lamp THEN count := count + 1; END_IF;
            CASE count OF
              1, 2: lamp := TRUE;
              3..5: lamp := FALSE;
            ELSE
              count := 0;
            END_CASE
            FOR i := 1 TO 3 BY 1 DO table[i] := i; END_FOR
            END_PROGRAM

            CONFIGURATION Home
              RESOURCE Main ON PLC
                TASK fast (INTERVAL := T#100ms, PRIORITY := 1);
                PROGRAM hall WITH fast : HallwayLight;
              END_RESOURCE
            END_CONFIGURATION
        "#;
        let unit = parse(src).unwrap();
        let p = &unit.pous[0];
        assert_eq!(p.name, "HallwayLight");
        assert_eq!(p.pragmas[0].name, "title");
        let inputs = &p.vars[0].vars;
        assert_eq!(
            inputs[0].pragmas[0].first().unwrap(),
            "binary_sensor.hallway_motion"
        );
        assert_eq!(inputs[1].pragmas[0].first().unwrap(), "sun.sun");
        let lamp = &p.vars[1].vars[0];
        let (k, v) = lamp.pragmas[0].named().next().unwrap();
        assert_eq!((k, v), ("brightness_pct", &Literal::Int(60, None)));
        assert_eq!(p.vars[2].retain, Retain::Retain);
        assert_eq!(p.body.len(), 4);
        let config = unit.config.unwrap();
        assert_eq!(config.tasks[0].name, "fast");
        assert_eq!(config.programs[0].task.as_deref(), Some("fast"));
    }

    #[test]
    fn helpful_errors() {
        let e = parse("PROGRAM p VAR x : INT; END_VAR x = 1; END_PROGRAM").unwrap_err();
        assert!(e.message.contains(":="), "{e}");
        let e = parse("PROGRAM p VAR x AT %IW0 : BOOL; END_VAR END_PROGRAM").unwrap_err();
        assert!(e.message.contains("is a word"), "{e}");
        let e = parse("PROGRAM p\n IF x THEN y := 1; END_PROGRAM").unwrap_err();
        assert!(e.message.contains("END_IF"), "{e}");
        assert_eq!(e.span.line, 2);
    }

    #[test]
    fn direct_addresses_bind_to_node_io() {
        let unit = parse(
            "PROGRAM p VAR door AT %IX0.3 : BOOL; heater AT %qx1.0 : BOOL; level AT %IW2 : INT;
             bit AT %I5 : BOOL; END_VAR END_PROGRAM",
        )
        .unwrap();
        let vars = &unit.pous[0].vars[0].vars;
        let entity = |i: usize| vars[i].pragmas[0].first().unwrap();
        assert_eq!(entity(0), "io.ix0_3");
        assert_eq!(entity(1), "io.qx1_0");
        assert_eq!(entity(2), "io.iw2");
        assert_eq!(entity(3), "io.ix5");
        for (src, want) in [
            ("a AT %IX0.0 : INT", "is a bit"),
            ("a AT %MW1 : INT", "VAR RETAIN"),
            ("a AT %IB1 : INT", "only bit"),
            ("a AT %X1 : BOOL", "%I (input)"),
            ("a AT %IX0.1.2 : BOOL", "%I (input)"),
            ("a, b AT %IX0.0 : BOOL", "one by one"),
            ("a AT : BOOL", "direct address after AT"),
        ] {
            let e = parse(&format!("PROGRAM p VAR {src}; END_VAR END_PROGRAM")).unwrap_err();
            assert!(e.message.contains(want), "{src}: {e}");
        }
    }

    #[test]
    fn function_and_fb() {
        let src = "FUNCTION Clamp : REAL VAR_INPUT x, lo, hi : REAL; END_VAR \
                   Clamp := MIN(MAX(x, lo), hi); END_FUNCTION \
                   FUNCTION_BLOCK Blink VAR_INPUT en : BOOL; END_VAR VAR_OUTPUT q : BOOL; END_VAR \
                   q := en AND NOT q; END_FUNCTION_BLOCK";
        let unit = parse(src).unwrap();
        assert_eq!(
            unit.pous[0].kind,
            PouKind::Function(TypeRef::Named("REAL".into()))
        );
        assert_eq!(unit.pous[0].vars[0].vars.len(), 3);
        assert_eq!(unit.pous[1].kind, PouKind::FunctionBlock);
    }
}
