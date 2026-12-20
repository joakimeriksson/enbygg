//! The enbygg rules language: readable rules, translated to IEC 61131-3 Structured Text.
//!
//! ```text
//! rule "Hallway at night"
//! while motion in hallway and sun is down
//!   hallway light on at 60%
//!   keep 5 min after
//!
//! when front door opens and nobody home
//!   notify phone "Front door opened!"
//!
//! at 07:00 on weekdays
//!   kitchen ceiling on at 30%, warm
//!   coffee maker on for 20 min
//! ```
//!
//! Each rule becomes one `PROGRAM` with an on-change task. Edges ("opens", "turns on") use
//! enbygg's `RISING`, so nothing fires merely because enbygg (re)started; delays use the
//! standard TON/TOF/TP timers. Names are resolved against the home's entities when the file is
//! loaded, and the generated Structured Text can be shown to the user.

use std::collections::HashMap;
use std::fmt::Write as _;

use enbygg_rules::{Compiled, Options, SourceCompiler, SourceError, World, WorldEntity};

/// The `.rules` file compiler.
pub struct DslCompiler;

impl SourceCompiler for DslCompiler {
    fn extensions(&self) -> &[&str] {
        &["rules"]
    }

    fn compile(&self, src: &str, world: &World, opts: &Options) -> Result<Compiled, SourceError> {
        let (st, skipped) = translate_rules(src, world)?;
        let unit = enbygg_rules::compile_st(&st, opts).map_err(|e| SourceError {
            line: 0,
            col: 0,
            message: format!("internal error in generated code ({e}); please report this rule"),
        })?;
        Ok(Compiled {
            unit,
            structured_text: Some(st),
            skipped,
        })
    }
}

fn err<T>(line: u32, message: impl Into<String>) -> Result<T, SourceError> {
    Err(SourceError {
        line,
        col: 1,
        message: message.into(),
    })
}

// ---------------------------------------------------------------------------------------------
// Tokens

#[derive(Clone, Debug, PartialEq)]
enum T {
    Word(String),
    /// A number with an attached unit (`60%`, `2700k`, `5min`) or none.
    Num(f64, String),
    /// A time of day, `07:30`, in µs since midnight.
    Time(i64),
    Str(String),
    Sym(&'static str),
}

fn tokenize(line: &str, n: u32) -> Result<Vec<T>, SourceError> {
    let cs: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '#' {
            break;
        } else if c == '"' {
            let start = i + 1;
            let Some(len) = cs[start..].iter().position(|&x| x == '"') else {
                return err(n, "this text is missing its closing \"");
            };
            out.push(T::Str(cs[start..start + len].iter().collect()));
            i = start + len + 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < cs.len() && (cs[i].is_ascii_digit() || cs[i] == '.') {
                i += 1;
            }
            let num: String = cs[start..i].iter().collect();
            if i < cs.len() && cs[i] == ':' && i + 1 < cs.len() && cs[i + 1].is_ascii_digit() {
                // hh:mm[:ss]
                let mut parts = vec![num];
                while i < cs.len() && cs[i] == ':' {
                    i += 1;
                    let s = i;
                    while i < cs.len() && cs[i].is_ascii_digit() {
                        i += 1;
                    }
                    parts.push(cs[s..i].iter().collect());
                }
                let v: Vec<i64> = parts.iter().map(|p| p.parse().unwrap_or(99)).collect();
                let (h, m, s) = (
                    v[0],
                    v.get(1).copied().unwrap_or(0),
                    v.get(2).copied().unwrap_or(0),
                );
                if h > 23 || m > 59 || s > 59 || v.len() > 3 {
                    return err(n, format!("{} is not a time of day", parts.join(":")));
                }
                out.push(T::Time((h * 3600 + m * 60 + s) * 1_000_000));
                continue;
            }
            let value: f64 = match num.parse() {
                Ok(v) => v,
                Err(_) => return err(n, format!("`{num}` is not a number")),
            };
            let us = i;
            while i < cs.len() && (cs[i].is_alphabetic() || cs[i] == '%' || cs[i] == '°') {
                i += 1;
            }
            let unit: String = cs[us..i].iter().collect::<String>().to_lowercase();
            out.push(T::Num(value, unit));
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < cs.len()
                && (cs[i].is_alphanumeric() || matches!(cs[i], '_' | '.' | '-' | '\''))
            {
                i += 1;
            }
            let mut w: String = cs[start..i].iter().collect::<String>().to_lowercase();
            if w.ends_with('.') {
                w.pop();
            }
            out.push(T::Word(w));
        } else {
            let two: String = cs[i..(i + 2).min(cs.len())].iter().collect();
            let sym = match two.as_str() {
                ">=" => Some(">="),
                "<=" => Some("<="),
                _ => None,
            };
            if let Some(s) = sym {
                out.push(T::Sym(s));
                i += 2;
                continue;
            }
            let s = match c {
                '>' => ">",
                '<' => "<",
                '=' => "=",
                ',' => ",",
                '(' => "(",
                ')' => ")",
                ':' => ":",
                '%' => "%",
                _ => return err(n, format!("unexpected `{c}`")),
            };
            out.push(T::Sym(s));
            i += 1;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Syntax

#[derive(Clone, Debug)]
enum Header {
    When(Cond),
    While(Cond),
    At {
        times: Vec<AtTime>,
        days: Option<u8>,
    },
    Every(i64),
}

#[derive(Clone, Debug)]
enum AtTime {
    Tod(i64),
    Sunrise,
    Sunset,
}

#[derive(Clone, Debug)]
enum Cond {
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
    Not(Box<Cond>),
    Atom(Atom),
}

/// What a value word means for an entity's state.
#[derive(Clone, Debug, PartialEq)]
enum StateTest {
    /// on, open, detected, … (truthy)
    On,
    /// off, closed, clear, … (not truthy)
    Off,
    Is(String),
    IsNot(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CmpOp {
    Gt,
    Lt,
    Ge,
    Le,
    Eq,
}

#[derive(Clone, Debug)]
enum Atom {
    /// `<ref> is on`
    State(Phrase, StateTest),
    /// `<ref> is above 20`
    Cmp(Phrase, CmpOp, f64),
    /// `<ref> opens`, `<ref> turns off`, `<ref> becomes away`
    Becomes(Phrase, StateTest),
    /// `<ref> goes above 20`
    Crosses(Phrase, CmpOp, f64),
    /// `<ref> changes`
    Changes(Phrase),
    /// `<level> for 10 min`
    For(Box<Atom>, i64),
    /// `motion in hallway`, `water in badrum`, `smoke in kitchen`
    Detect(Detect, Phrase),
    SunUp(bool),
    /// `sun rises` (true) / `sun sets` (false)
    SunEdge(bool),
    /// `nobody home` (false) / `somebody home` (true)
    Home(bool),
    /// `everyone home`
    EveryoneHome,
    After(i64),
    Before(i64),
    Between(i64, i64),
    Days(u8),
}

impl Atom {
    fn is_edge(&self) -> bool {
        matches!(
            self,
            Atom::Becomes(..) | Atom::Crosses(..) | Atom::Changes(_) | Atom::SunEdge(_)
        )
    }
}

impl Cond {
    fn has_edge(&self) -> bool {
        match self {
            Cond::And(a, b) | Cond::Or(a, b) => a.has_edge() || b.has_edge(),
            Cond::Not(a) => a.has_edge(),
            Cond::Atom(a) => a.is_edge(),
        }
    }
}

/// The words naming an entity, as written.
#[derive(Clone, Debug)]
struct Phrase {
    words: Vec<String>,
    line: u32,
}

impl Phrase {
    fn text(&self) -> String {
        self.words.join(" ")
    }
}

#[derive(Clone, Debug)]
enum Action {
    /// `<ref> on [at N%] [, warm] [for D]`, `turn on <ref> ...`
    Switch {
        target: Phrase,
        on: Option<bool>,
        data: Vec<(String, serde_json::Value)>,
        hold: Option<i64>,
    },
    Notify {
        target: String,
        message: String,
        /// `urgent`, `high`, `low` or `min`: how insistently the phone alerts.
        priority: Option<String>,
    },
    Set {
        target: Phrase,
        value: SetValue,
    },
    Call {
        service: String,
        target: Option<Phrase>,
        data: Vec<(String, serde_json::Value)>,
    },
    Wait(i64),
    Keep(i64),
    OnlyIf(Cond),
}

#[derive(Clone, Debug)]
enum SetValue {
    /// A number and its unit (unused so far: units are implied by the target).
    Num(f64, #[allow(dead_code)] String),
    Text(String),
}

#[derive(Debug)]
struct Rule {
    title: String,
    line: u32,
    header: Header,
    actions: Vec<(u32, Action)>,
    /// One of its lines has a problem: it is left out.
    broken: bool,
}

struct Parser {
    toks: Vec<T>,
    pos: usize,
    line: u32,
}

const DAY_NAMES: [&[&str]; 7] = [
    &["monday", "mon", "mondays"],
    &["tuesday", "tue", "tues", "tuesdays"],
    &["wednesday", "wed", "wednesdays"],
    &["thursday", "thu", "thurs", "thursdays"],
    &["friday", "fri", "fridays"],
    &["saturday", "sat", "saturdays"],
    &["sunday", "sun", "sundays"],
];

/// Words that end an entity phrase.
const VERBS: &[&str] = &[
    "is", "are", "turns", "turn", "opens", "open", "closes", "close", "becomes", "become", "goes",
    "go", "has", "have", "changes", "change", "was",
];

impl Parser {
    fn new(toks: Vec<T>, line: u32) -> Self {
        Self { toks, pos: 0, line }
    }

    fn peek(&self) -> Option<&T> {
        self.toks.get(self.pos)
    }

    fn peek_word(&self) -> Option<&str> {
        match self.peek() {
            Some(T::Word(w)) => Some(w),
            _ => None,
        }
    }

    fn peek_word_at(&self, ahead: usize) -> Option<&str> {
        match self.toks.get(self.pos + ahead) {
            Some(T::Word(w)) => Some(w),
            _ => None,
        }
    }

    fn eat(&mut self, w: &str) -> bool {
        if self.peek_word() == Some(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        if self.peek()
            == Some(&T::Sym(match s {
                "," => ",",
                "(" => "(",
                ")" => ")",
                ":" => ":",
                _ => "",
            }))
        {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn done(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn rest(&self) -> String {
        self.toks[self.pos..]
            .iter()
            .map(|t| match t {
                T::Word(w) => w.clone(),
                T::Num(n, u) => format!("{n}{u}"),
                T::Time(t) => format!("{:02}:{:02}", t / 3_600_000_000, t / 60_000_000 % 60),
                T::Str(s) => format!("\"{s}\""),
                T::Sym(s) => s.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn expect_end(&self) -> Result<(), SourceError> {
        if self.done() {
            Ok(())
        } else {
            err(
                self.line,
                format!("I don't understand `{}` here", self.rest()),
            )
        }
    }

    fn time(&mut self) -> Result<i64, SourceError> {
        match self.peek() {
            Some(T::Time(t)) => {
                let t = *t;
                self.pos += 1;
                Ok(t)
            }
            _ => err(self.line, "expected a time of day such as 07:30"),
        }
    }

    fn number(&mut self) -> Result<(f64, String), SourceError> {
        let neg = self.eat("minus");
        match self.peek().cloned() {
            Some(T::Num(v, unit)) => {
                self.pos += 1;
                let mut unit = unit;
                if unit.is_empty()
                    && let Some(w) = self.peek_word()
                    && matches!(
                        w,
                        "percent"
                            | "degrees"
                            | "°c"
                            | "c"
                            | "°"
                            | "w"
                            | "kw"
                            | "lx"
                            | "k"
                            | "kelvin"
                    )
                {
                    unit = w.to_string();
                    self.pos += 1;
                }
                if self.eat_sym("%") {
                    unit = "%".into();
                }
                Ok((if neg { -v } else { v }, unit))
            }
            _ => err(self.line, "expected a number"),
        }
    }

    /// `5 min`, `1 h 30 min`, `90s`.
    fn duration(&mut self) -> Result<i64, SourceError> {
        let mut total = 0i64;
        let mut any = false;
        while let Some(T::Num(v, attached)) = self.peek().cloned() {
            self.pos += 1;
            let unit = if attached.is_empty() {
                match self.peek_word() {
                    Some(w) => {
                        let w = w.to_string();
                        self.pos += 1;
                        w
                    }
                    None => return err(self.line, "write the unit: s, min, h or days"),
                }
            } else {
                attached
            };
            let scale = match unit.as_str() {
                "ms" => 1e3,
                "s" | "sec" | "secs" | "second" | "seconds" => 1e6,
                "m" | "min" | "mins" | "minute" | "minutes" => 60e6,
                "h" | "hr" | "hrs" | "hour" | "hours" => 3600e6,
                "d" | "day" | "days" => 86_400e6,
                u => {
                    return err(
                        self.line,
                        format!("`{u}` is not a unit of time: use s, min, h or days"),
                    );
                }
            };
            total += (v * scale).round() as i64;
            any = true;
            self.eat("and");
        }
        if !any {
            return err(self.line, "expected a duration such as 5 min");
        }
        Ok(total)
    }

    /// `weekdays`, `weekends`, `monday and friday`, `mon, wed`.
    fn days(&mut self) -> Result<u8, SourceError> {
        let mut mask = 0u8;
        while let Some(w) = self.peek_word().map(str::to_string) {
            let m = match w.as_str() {
                "weekdays" | "weekday" => 0b0001_1111,
                "weekends" | "weekend" => 0b0110_0000,
                "every" if self.peek_word_at(1) == Some("day") => {
                    self.pos += 1;
                    0b0111_1111
                }
                _ => match DAY_NAMES
                    .iter()
                    .position(|names| names.contains(&w.as_str()))
                {
                    Some(i) => 1 << i,
                    None => break,
                },
            };
            mask |= m;
            self.pos += 1;
            // `monday and friday`: only continue if another day follows the separator.
            let sep = matches!(self.peek(), Some(T::Sym(",")))
                || matches!(self.peek_word(), Some("and" | "or"));
            let next_is_day = self.peek_word_at(1).is_some_and(|w| {
                matches!(w, "weekdays" | "weekday" | "weekends" | "weekend")
                    || DAY_NAMES.iter().any(|names| names.contains(&w))
            });
            if sep && next_is_day {
                self.pos += 1;
            } else {
                break;
            }
        }
        if mask == 0 {
            return err(
                self.line,
                "expected days such as weekdays, weekends or monday",
            );
        }
        Ok(mask)
    }

    fn cond(&mut self) -> Result<Cond, SourceError> {
        let mut c = self.cond_and()?;
        while self.eat("or") {
            c = Cond::Or(Box::new(c), Box::new(self.cond_and()?));
        }
        Ok(c)
    }

    fn cond_and(&mut self) -> Result<Cond, SourceError> {
        let mut c = self.cond_not()?;
        while self.peek_word() == Some("and") {
            self.pos += 1;
            c = Cond::And(Box::new(c), Box::new(self.cond_not()?));
        }
        Ok(c)
    }

    fn cond_not(&mut self) -> Result<Cond, SourceError> {
        if self.eat("not") {
            return Ok(Cond::Not(Box::new(self.cond_not()?)));
        }
        if self.eat_sym("(") {
            let c = self.cond()?;
            if !self.eat_sym(")") {
                return err(self.line, "missing `)`");
            }
            return Ok(c);
        }
        Ok(Cond::Atom(self.atom()?))
    }

    fn atom(&mut self) -> Result<Atom, SourceError> {
        let w = self.peek_word().map(str::to_string).unwrap_or_default();
        let w1 = self.peek_word_at(1).map(str::to_string).unwrap_or_default();
        let w2 = self.peek_word_at(2).map(str::to_string).unwrap_or_default();
        match (w.as_str(), w1.as_str(), w2.as_str()) {
            ("sun", "is", up @ ("up" | "down")) => {
                self.pos += 3;
                return Ok(Atom::SunUp(up == "up"));
            }
            ("sun", e @ ("rises" | "sets"), _) => {
                self.pos += 2;
                return Ok(Atom::SunEdge(e == "rises"));
            }
            ("it", "is", d @ ("dark" | "light" | "night" | "day" | "daytime")) => {
                self.pos += 3;
                return Ok(Atom::SunUp(matches!(d, "light" | "day" | "daytime")));
            }
            ("nobody" | "noone", _, _) | ("no", "one", _) => {
                self.pos += if w == "no" { 2 } else { 1 };
                self.eat("is");
                if !self.eat("home") {
                    return err(self.line, "write `nobody home`");
                }
                return Ok(Atom::Home(false));
            }
            ("somebody" | "someone" | "anyone" | "anybody", _, _) => {
                self.pos += 1;
                self.eat("is");
                if !self.eat("home") {
                    return err(self.line, "write `somebody home`");
                }
                return Ok(Atom::Home(true));
            }
            ("everyone" | "everybody", _, _) => {
                self.pos += 1;
                self.eat("is");
                if self.eat("home") {
                    return Ok(Atom::EveryoneHome);
                }
                if self.eat("away") {
                    return Ok(Atom::Home(false));
                }
                return err(self.line, "write `everyone home` or `everyone away`");
            }
            (kind, "in" | "at", _) if Detect::from_word(kind).is_some() => {
                let kind = Detect::from_word(kind).unwrap_or(Detect::Motion);
                let first = w.clone();
                self.pos += 2;
                let words = self.phrase_words(&[]);
                if words.is_empty() {
                    return err(self.line, format!("where? e.g. `{first} in hallway`"));
                }
                let p = Phrase {
                    words,
                    line: self.line,
                };
                return self.maybe_for(Atom::Detect(kind, p));
            }
            ("after", _, _) => {
                self.pos += 1;
                return Ok(Atom::After(self.time()?));
            }
            ("before", _, _) => {
                self.pos += 1;
                return Ok(Atom::Before(self.time()?));
            }
            ("between", _, _) => {
                self.pos += 1;
                let a = self.time()?;
                if !self.eat("and") {
                    return err(self.line, "write `between 22:00 and 06:00`");
                }
                return Ok(Atom::Between(a, self.time()?));
            }
            ("time", "is", "after" | "before") => {
                self.pos += 2;
                return self.atom();
            }
            ("on", _, _) => {
                self.pos += 1;
                return Ok(Atom::Days(self.days()?));
            }
            _ => {}
        }
        // `<entity phrase> <verb> ...`
        let words = self.phrase_words(VERBS);
        if words.is_empty() {
            return err(
                self.line,
                format!(
                    "expected a condition such as `front door opens`, found `{}`",
                    self.rest()
                ),
            );
        }
        let p = Phrase {
            words,
            line: self.line,
        };
        let Some(verb) = self.peek_word().map(str::to_string) else {
            if let Some(T::Sym(s)) = self.peek().cloned() {
                let op = match s {
                    ">" => CmpOp::Gt,
                    "<" => CmpOp::Lt,
                    ">=" => CmpOp::Ge,
                    "<=" => CmpOp::Le,
                    "=" => CmpOp::Eq,
                    _ => return err(self.line, format!("unexpected `{s}`")),
                };
                self.pos += 1;
                let (n, _) = self.number()?;
                return self.maybe_for(Atom::Cmp(p, op, n));
            }
            return err(
                self.line,
                format!(
                    "what about `{}`? e.g. `{} is on` or `{} opens`",
                    p.text(),
                    p.text(),
                    p.text()
                ),
            );
        };
        self.pos += 1;
        match verb.as_str() {
            "is" | "are" | "was" => {
                if let Some(op) = self.cmp_word() {
                    let (n, _) = self.number()?;
                    return self.maybe_for(Atom::Cmp(p, op, n));
                }
                let test = self.state_test()?;
                self.maybe_for(Atom::State(p, test))
            }
            "has" | "have" => {
                if !self.eat("been") {
                    return err(self.line, "write `has been off for 10 min`");
                }
                let test = self.state_test()?;
                let atom = Atom::State(p, test);
                if !self.eat("for") {
                    return err(self.line, "how long? e.g. `has been open for 10 min`");
                }
                Ok(Atom::For(Box::new(atom), self.duration()?))
            }
            "turns" | "turn" => match self.peek_word() {
                Some("on") => {
                    self.pos += 1;
                    Ok(Atom::Becomes(p, StateTest::On))
                }
                Some("off") => {
                    self.pos += 1;
                    Ok(Atom::Becomes(p, StateTest::Off))
                }
                _ => err(self.line, "write `turns on` or `turns off`"),
            },
            "opens" | "open" => Ok(Atom::Becomes(p, StateTest::On)),
            "closes" | "close" => Ok(Atom::Becomes(p, StateTest::Off)),
            "becomes" | "become" => Ok(Atom::Becomes(p.clone(), self.state_test()?)),
            "goes" | "go" => {
                let op = match self.peek_word() {
                    Some("above" | "over") => CmpOp::Gt,
                    Some("below" | "under") => CmpOp::Lt,
                    _ => return err(self.line, "write `goes above 25` or `goes below 0`"),
                };
                self.pos += 1;
                let (n, _) = self.number()?;
                Ok(Atom::Crosses(p, op, n))
            }
            "changes" | "change" => Ok(Atom::Changes(p)),
            _ => err(self.line, format!("I don't understand `{verb}`")),
        }
    }

    fn maybe_for(&mut self, atom: Atom) -> Result<Atom, SourceError> {
        if self.peek_word() == Some("for")
            && matches!(self.toks.get(self.pos + 1), Some(T::Num(..)))
        {
            self.pos += 1;
            return Ok(Atom::For(Box::new(atom), self.duration()?));
        }
        Ok(atom)
    }

    fn cmp_word(&mut self) -> Option<CmpOp> {
        let op = match self.peek_word()? {
            "above" | "over" | "greater" | "higher" | "more" => CmpOp::Gt,
            "below" | "under" | "less" | "lower" => CmpOp::Lt,
            _ => return None,
        };
        self.pos += 1;
        self.eat("than");
        Some(op)
    }

    fn state_test(&mut self) -> Result<StateTest, SourceError> {
        let negate = self.eat("not");
        let test = match self.peek().cloned() {
            Some(T::Str(s)) => StateTest::Is(s),
            Some(T::Word(w)) => match w.as_str() {
                "on" | "open" | "opened" | "detected" | "active" | "wet" | "running"
                | "playing" => StateTest::On,
                "off" | "closed" | "clear" | "dry" | "idle" | "inactive" | "stopped" => {
                    StateTest::Off
                }
                "away" => StateTest::IsNot("home".into()),
                "unavailable" | "unknown" | "home" | "locked" | "unlocked" | "paused" | "heat"
                | "cool" | "auto" => StateTest::Is(w),
                _ => StateTest::Is(w),
            },
            Some(T::Num(n, _)) => StateTest::Is(format!("{n}")),
            _ => {
                return err(
                    self.line,
                    "expected a state such as on, off, open or \"away\"",
                );
            }
        };
        self.pos += 1;
        Ok(match (negate, test) {
            (false, t) => t,
            (true, StateTest::On) => StateTest::Off,
            (true, StateTest::Off) => StateTest::On,
            (true, StateTest::Is(s)) => StateTest::IsNot(s),
            (true, StateTest::IsNot(s)) => StateTest::Is(s),
        })
    }

    /// Words up to (not including) one of `stop`, a symbol, a number or the end.
    fn phrase_words(&mut self, stop: &[&str]) -> Vec<String> {
        let mut words = Vec::new();
        while let Some(T::Word(w)) = self.peek() {
            if stop.contains(&w.as_str())
                || matches!(
                    w.as_str(),
                    "and" | "or" | "for" | "on" | "off" | "toggle" | "at" | "to"
                ) && !words.is_empty()
            {
                break;
            }
            if matches!(w.as_str(), "and" | "or") {
                break;
            }
            words.push(w.clone());
            self.pos += 1;
        }
        words
    }

    fn header(&mut self) -> Result<Header, SourceError> {
        if self.eat("when") || self.eat("if") {
            let c = self.cond()?;
            self.expect_end()?;
            return Ok(Header::When(c));
        }
        if self.eat("while") || self.eat("whenever") {
            let c = self.cond()?;
            self.expect_end()?;
            return Ok(Header::While(c));
        }
        if self.eat("at") {
            let mut times = Vec::new();
            loop {
                match self.peek() {
                    Some(T::Time(t)) => {
                        times.push(AtTime::Tod(*t));
                        self.pos += 1;
                    }
                    Some(T::Word(w)) if w == "sunrise" => {
                        times.push(AtTime::Sunrise);
                        self.pos += 1;
                    }
                    Some(T::Word(w)) if w == "sunset" => {
                        times.push(AtTime::Sunset);
                        self.pos += 1;
                    }
                    _ => {
                        return err(
                            self.line,
                            "expected a time such as 07:00, sunrise or sunset",
                        );
                    }
                }
                if !(self.eat_sym(",") || self.eat("and")) {
                    break;
                }
            }
            let days = if self.eat("on") || self.eat("every") {
                Some(self.days()?)
            } else {
                None
            };
            self.expect_end()?;
            return Ok(Header::At { times, days });
        }
        if self.eat("every") {
            let d = self.duration()?;
            self.expect_end()?;
            if d < 1_000_000 {
                return err(self.line, "`every` needs at least 1 s");
            }
            return Ok(Header::Every(d));
        }
        err(
            self.line,
            format!(
                "a rule starts with `when`, `while`, `at` or `every`, not `{}`",
                self.peek_word().unwrap_or("this")
            ),
        )
    }

    fn action(&mut self) -> Result<Action, SourceError> {
        let w = self.peek_word().map(str::to_string).unwrap_or_default();
        match w.as_str() {
            "only" => {
                self.pos += 1;
                if !self.eat("if") && !self.eat("when") {
                    return err(self.line, "write `only if <condition>`");
                }
                let c = self.cond()?;
                self.expect_end()?;
                Ok(Action::OnlyIf(c))
            }
            "unless" => {
                self.pos += 1;
                let c = self.cond()?;
                self.expect_end()?;
                Ok(Action::OnlyIf(Cond::Not(Box::new(c))))
            }
            "wait" => {
                self.pos += 1;
                let d = self.duration()?;
                self.expect_end()?;
                Ok(Action::Wait(d))
            }
            "keep" => {
                self.pos += 1;
                self.eat("on");
                let d = self.duration()?;
                self.eat("after");
                self.eat("it");
                self.eat("ends");
                self.expect_end()?;
                Ok(Action::Keep(d))
            }
            "notify" | "tell" | "send" => {
                self.pos += 1;
                let mut target = String::from("notify");
                let mut priority = None;
                let is_priority =
                    |w: &str| matches!(w, "urgent" | "high" | "low" | "min" | "quiet" | "quietly");
                if let Some(T::Word(t)) = self.peek().cloned()
                    && !is_priority(&t)
                {
                    target = t.replace(['.', '-', ' '], "_");
                    self.pos += 1;
                }
                if let Some(T::Word(p)) = self.peek().cloned()
                    && is_priority(&p)
                {
                    priority = Some(match p.as_str() {
                        "quiet" | "quietly" => "low".to_string(),
                        _ => p,
                    });
                    self.pos += 1;
                }
                let Some(T::Str(message)) = self.peek().cloned() else {
                    return err(
                        self.line,
                        "write the message in quotes: notify phone \"Door opened\" (or notify phone urgent \"…\")",
                    );
                };
                self.pos += 1;
                self.expect_end()?;
                Ok(Action::Notify {
                    target,
                    message,
                    priority,
                })
            }
            "set" => {
                self.pos += 1;
                let words = self.phrase_words(&["to"]);
                if !self.eat("to") || words.is_empty() {
                    return err(self.line, "write `set <thing> to <value>`");
                }
                let value = match self.peek().cloned() {
                    Some(T::Num(..)) => {
                        let (n, u) = self.number()?;
                        SetValue::Num(n, u)
                    }
                    Some(T::Str(s)) => {
                        self.pos += 1;
                        SetValue::Text(s)
                    }
                    // `set ventilation to boost mode`: the rest of the line is the option.
                    Some(T::Word(_)) => {
                        let mut words = Vec::new();
                        while let Some(T::Word(w)) = self.peek().cloned() {
                            words.push(w);
                            self.pos += 1;
                        }
                        SetValue::Text(words.join(" "))
                    }
                    _ => return err(self.line, "set it to what?"),
                };
                self.expect_end()?;
                Ok(Action::Set {
                    target: Phrase {
                        words,
                        line: self.line,
                    },
                    value,
                })
            }
            "call" => {
                self.pos += 1;
                let Some(service) = self.peek_word().map(str::to_string) else {
                    return err(self.line, "write `call light.turn_on kitchen ceiling`");
                };
                if !service.contains('.') {
                    return err(
                        self.line,
                        "name the action as domain.action, e.g. light.turn_on",
                    );
                }
                self.pos += 1;
                let words = self.phrase_words(&["with"]);
                let target = (!words.is_empty()).then_some(Phrase {
                    words,
                    line: self.line,
                });
                let mut data = Vec::new();
                if self.eat("with") {
                    data = self.key_values()?;
                }
                self.expect_end()?;
                Ok(Action::Call {
                    service,
                    target,
                    data,
                })
            }
            "turn" | "switch" => {
                self.pos += 1;
                let on = match self.peek_word() {
                    Some("on") => Some(true),
                    Some("off") => Some(false),
                    _ => return err(self.line, "write `turn on <thing>` or `turn off <thing>`"),
                };
                self.pos += 1;
                let words = self.phrase_words(&[]);
                if words.is_empty() {
                    return err(self.line, "turn on what?");
                }
                self.switch_rest(
                    Phrase {
                        words,
                        line: self.line,
                    },
                    on,
                )
            }
            "toggle" => {
                self.pos += 1;
                let words = self.phrase_words(&[]);
                self.switch_rest(
                    Phrase {
                        words,
                        line: self.line,
                    },
                    None,
                )
            }
            _ => {
                let words = self.phrase_words(&[]);
                if words.is_empty() {
                    return err(self.line, format!("I don't understand `{}`", self.rest()));
                }
                let on = match self.peek_word() {
                    Some("on") => Some(true),
                    Some("off") => Some(false),
                    Some("toggle") => None,
                    _ => {
                        return err(
                            self.line,
                            format!(
                                "what should `{}` do? e.g. `{} on`",
                                words.join(" "),
                                words.join(" ")
                            ),
                        );
                    }
                };
                self.pos += 1;
                self.switch_rest(
                    Phrase {
                        words,
                        line: self.line,
                    },
                    on,
                )
            }
        }
    }

    /// After `<thing> on`: `at 60%`, `, warm`, `2700K`, `for 20 min`.
    fn switch_rest(&mut self, target: Phrase, on: Option<bool>) -> Result<Action, SourceError> {
        let mut data = Vec::new();
        let mut hold = None;
        loop {
            self.eat_sym(",");
            if self.done() {
                break;
            }
            if self.eat("at") || self.eat("to") {
                let (n, unit) = self.number()?;
                match unit.as_str() {
                    "%" | "percent" | "" => {
                        if !(0.0..=100.0).contains(&n) {
                            return err(self.line, "brightness is 0–100%");
                        }
                        data.push(("brightness_pct".to_string(), num_json(n)));
                    }
                    "k" | "kelvin" => data.push(("color_temp_kelvin".into(), num_json(n))),
                    u => return err(self.line, format!("`{u}` is not a brightness (use %)")),
                }
                continue;
            }
            if self.eat("for") {
                hold = Some(self.duration()?);
                continue;
            }
            if let Some(T::Num(n, unit)) = self.peek().cloned()
                && matches!(unit.as_str(), "k" | "kelvin")
            {
                self.pos += 1;
                data.push(("color_temp_kelvin".into(), num_json(n)));
                continue;
            }
            match self.peek_word() {
                Some("warm") => data.push(("color_temp_kelvin".into(), serde_json::json!(2700))),
                Some("neutral") => data.push(("color_temp_kelvin".into(), serde_json::json!(4000))),
                Some("cold" | "cool" | "daylight") => {
                    data.push(("color_temp_kelvin".into(), serde_json::json!(6500)))
                }
                Some("slowly") => data.push(("transition".into(), serde_json::json!(10))),
                _ => return err(self.line, format!("I don't understand `{}`", self.rest())),
            }
            self.pos += 1;
        }
        if on != Some(true) && !data.is_empty() {
            return err(
                self.line,
                "brightness and colour only apply when turning on",
            );
        }
        Ok(Action::Switch {
            target,
            on,
            data,
            hold,
        })
    }

    /// `brightness_pct=30 transition=2`
    fn key_values(&mut self) -> Result<Vec<(String, serde_json::Value)>, SourceError> {
        let mut out = Vec::new();
        while let Some(T::Word(k)) = self.peek().cloned() {
            self.pos += 1;
            if !(self.eat_sym(":") || self.peek() == Some(&T::Sym("="))) {
                return err(self.line, "write key=value");
            }
            if self.peek() == Some(&T::Sym("=")) {
                self.pos += 1;
            }
            let v = match self.peek().cloned() {
                Some(T::Num(n, _)) => num_json(n),
                Some(T::Str(s)) | Some(T::Word(s)) => serde_json::json!(s),
                _ => return err(self.line, format!("value for `{k}`?")),
            };
            self.pos += 1;
            out.push((k, v));
            self.eat_sym(",");
        }
        Ok(out)
    }
}

/// The rules in a file, and the problems found. A rule with a problem in its header or in one
/// of its lines is left out, so the other rules still run.
fn parse(src: &str) -> (Vec<Rule>, Vec<SourceError>) {
    let mut rules: Vec<Rule> = Vec::new();
    let mut problems = Vec::new();
    let mut title: Option<String> = None;
    // Inside a rule whose header could not be read: its lines are skipped with it.
    let mut in_broken = false;
    for (i, raw) in src.lines().enumerate() {
        let n = (i + 1) as u32;
        let indented = raw.starts_with([' ', '\t']);
        let toks = match tokenize(raw, n) {
            Ok(t) => t,
            Err(e) => {
                problems.push(e);
                if indented {
                    if let Some(r) = rules.last_mut() {
                        r.broken = true;
                    }
                } else {
                    in_broken = true;
                    title = None;
                }
                continue;
            }
        };
        if toks.is_empty() {
            continue;
        }
        let mut p = Parser::new(toks, n);
        if !indented {
            in_broken = false;
            if p.eat("rule") {
                let named = match p.peek().cloned() {
                    Some(T::Str(t)) => {
                        p.pos += 1;
                        p.eat_sym(":");
                        p.expect_end().map(|()| t)
                    }
                    _ => err(
                        n,
                        "write the rule's name in quotes: rule \"Hallway at night\"",
                    ),
                };
                match named {
                    Ok(t) => title = Some(t),
                    Err(e) => problems.push(e),
                }
                continue;
            }
            let header = match p.header() {
                Ok(h) => h,
                Err(e) => {
                    problems.push(e);
                    in_broken = true;
                    title = None;
                    continue;
                }
            };
            let text = raw
                .split('#')
                .next()
                .unwrap_or_default()
                .trim()
                .trim_end_matches(':');
            rules.push(Rule {
                title: title.take().unwrap_or_else(|| text.to_string()),
                line: n,
                header,
                actions: Vec::new(),
                broken: false,
            });
        } else if in_broken {
            continue;
        } else {
            let Some(rule) = rules.last_mut() else {
                problems.push(SourceError {
                    line: n,
                    col: 1,
                    message: "this line is indented but belongs to no rule".into(),
                });
                continue;
            };
            match p.action() {
                Ok(a) => rule.actions.push((n, a)),
                Err(e) => {
                    problems.push(e);
                    rule.broken = true;
                }
            }
        }
    }
    if title.is_some() {
        problems.push(SourceError {
            line: src.lines().count() as u32,
            col: 1,
            message: "a `rule` name needs a rule after it".into(),
        });
    }
    (rules, problems)
}

// ---------------------------------------------------------------------------------------------
// Name resolution

/// What a `<kind> in <place>` condition looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detect {
    Motion,
    Water,
    Smoke,
    Gas,
    CarbonMonoxide,
}

impl Detect {
    fn from_word(w: &str) -> Option<Self> {
        Some(match w {
            "motion" | "movement" | "presence" | "someone" | "somebody" => Detect::Motion,
            "water" | "leak" | "moisture" | "flood" => Detect::Water,
            "smoke" | "fire" => Detect::Smoke,
            "gas" => Detect::Gas,
            "co" => Detect::CarbonMonoxide,
            _ => return None,
        })
    }

    fn classes(self) -> &'static [&'static str] {
        match self {
            Detect::Motion => &["motion", "occupancy", "presence"],
            Detect::Water => &["moisture"],
            Detect::Smoke => &["smoke"],
            Detect::Gas => &["gas"],
            Detect::CarbonMonoxide => &["carbon_monoxide"],
        }
    }

    fn sensor(self) -> &'static str {
        match self {
            Detect::Motion => "motion sensor",
            Detect::Water => "water leak sensor",
            Detect::Smoke => "smoke detector",
            Detect::Gas => "gas detector",
            Detect::CarbonMonoxide => "carbon monoxide detector",
        }
    }
}

/// Room names in English and Swedish, as slugs: a rule can say "bathroom" for the area Badrum.
const ROOMS: &[&[&str]] = &[
    &[
        "bathroom", "badrum", "toilet", "toalett", "wc", "restroom", "dusch", "shower",
    ],
    &["kitchen", "kok", "koket"],
    &[
        "living_room",
        "livingroom",
        "lounge",
        "vardagsrum",
        "vardagsrummet",
    ],
    &["bedroom", "sovrum", "sovrummet"],
    &[
        "hall", "hallway", "hallen", "entre", "entrance", "farstu", "corridor", "korridor",
    ],
    &["attic", "vind", "vinden", "loft"],
    &["office", "kontor", "kontoret", "study", "arbetsrum"],
    &["cellar", "basement", "kallare", "kallaren"],
    &["wine_cellar", "vinkallare", "vinkallaren"],
    &["garage", "garaget"],
    &["laundry", "laundry_room", "tvattstuga", "tvattstugan"],
    &[
        "boiler_room",
        "utility_room",
        "pannrum",
        "pannrummet",
        "maskinrum",
    ],
    &["dining_room", "matsal", "matrum"],
    &["tv_room", "tv_rum", "tvrum", "den"],
    &["kids_room", "nursery", "barnrum", "barnrummet"],
    &["guest_room", "gastrum"],
    &["garden", "yard", "tradgard", "tradgarden"],
    &["balcony", "balkong", "balkongen"],
    &["terrace", "patio", "altan", "altanen", "uteplats"],
    &["porch", "veranda"],
    &["stairs", "staircase", "trappa", "trappan"],
    &["outdoor", "outdoors", "outside", "ute", "utomhus"],
];

fn room_of(slug: &str) -> Option<usize> {
    ROOMS.iter().position(|r| r.contains(&slug))
}

/// The rooms named by a list of words: each word, and each pair joined ("living_room").
fn rooms_in(words: &[String]) -> Vec<usize> {
    let mut out: Vec<usize> = words.iter().filter_map(|w| room_of(w)).collect();
    for pair in words.windows(2) {
        if let Some(r) = room_of(&format!("{}_{}", pair[0], pair[1])) {
            out.push(r);
        }
    }
    out
}

/// Which wanted words name one of `rooms`, alone or as a pair ("living room").
fn room_words(wanted: &[String], rooms: &[usize]) -> Vec<bool> {
    let mut hit = vec![false; wanted.len()];
    for (i, w) in wanted.iter().enumerate() {
        if room_of(w).is_some_and(|r| rooms.contains(&r)) {
            hit[i] = true;
        }
    }
    for i in 0..wanted.len().saturating_sub(1) {
        if room_of(&format!("{}_{}", wanted[i], wanted[i + 1])).is_some_and(|r| rooms.contains(&r))
        {
            hit[i] = true;
            hit[i + 1] = true;
        }
    }
    hit
}

/// Words that may name a domain.
fn domain_words(domain: &str) -> &'static [&'static str] {
    match domain {
        "light" => &["light", "lights", "lamp", "lamps"],
        "switch" => &["switch", "plug", "outlet"],
        "binary_sensor" | "sensor" => &["sensor"],
        "fan" => &["fan"],
        "cover" => &[
            "cover", "blind", "blinds", "curtain", "curtains", "shade", "shutter",
        ],
        "lock" => &["lock"],
        "climate" => &["thermostat", "heating", "heater", "climate", "ac"],
        "media_player" => &["speaker", "tv", "player"],
        "input_boolean" => &["toggle", "flag", "mode"],
        "person" => &["person"],
        _ => &[],
    }
}

fn class_words(class: &str) -> &'static [&'static str] {
    match class {
        "motion" => &["motion", "movement"],
        "occupancy" | "presence" => &["occupancy", "presence", "motion"],
        "temperature" => &["temperature", "temp"],
        "humidity" => &["humidity"],
        "door" => &["door"],
        "window" => &["window"],
        "moisture" => &["moisture", "leak", "water"],
        "smoke" => &["smoke"],
        "illuminance" => &["illuminance", "light", "lux"],
        _ => &[],
    }
}

/// Lowercase ASCII words of a name: "Kök Ö-lampa" → ["kok", "o", "lampa"].
fn words_of(s: &str) -> Vec<String> {
    enbygg_ids::slugify(s)
        .split('_')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

const STOPWORDS: &[&str] = &["the", "a", "an", "in", "of", "my", "our", "at"];

#[derive(Clone, Copy, PartialEq)]
enum Want {
    Any,
    /// Things that turn on and off.
    Switchable,
    Detect(Detect),
    /// Preferred, not required: something with an on/off state ("hallway motion is on"
    /// means the motion sensor, not its battery level).
    OnOff,
    /// Preferred, not required: something with a number ("… goes above 1000").
    Numeric,
    /// Preferred, not required: something set to one of its options or to a text
    /// ("set ventilation to high" means the fan-level select, not the plug).
    Choice,
    /// Preferred, not required: something set to a number (brightness, a setpoint).
    Level,
}

impl Want {
    fn admits(self, domain: &str, device_class: Option<&str>) -> bool {
        match self {
            Want::Any => true,
            Want::Switchable => SWITCHABLE.contains(&domain),
            Want::Detect(d) => {
                domain == "binary_sensor" && device_class.is_some_and(|c| d.classes().contains(&c))
            }
            Want::OnOff => domain == "binary_sensor" || SWITCHABLE.contains(&domain),
            Want::Numeric => {
                matches!(domain, "sensor" | "number" | "input_number" | "counter")
            }
            Want::Choice => matches!(domain, "select" | "input_select" | "text" | "input_text"),
            Want::Level => matches!(domain, "light" | "number" | "input_number" | "climate"),
        }
    }

    /// A preference falls back to anything when nothing of the preferred kind matches.
    fn is_preference(self) -> bool {
        matches!(
            self,
            Want::OnOff | Want::Numeric | Want::Choice | Want::Level
        )
    }
}

const SWITCHABLE: &[&str] = &[
    "light",
    "switch",
    "fan",
    "input_boolean",
    "cover",
    "lock",
    "media_player",
    "climate",
    "scene",
    "script",
    "siren",
    "humidifier",
    "automation",
];

fn resolve<'w>(world: &'w World, p: &Phrase, want: Want) -> Result<&'w WorldEntity, SourceError> {
    let text = p.text();
    if text.contains('.') {
        return world
            .entities
            .iter()
            .find(|e| e.entity_id == text)
            .ok_or_else(|| SourceError {
                line: p.line,
                col: 1,
                message: format!("there is no entity `{text}`"),
            });
    }
    let wanted: Vec<String> = p
        .words
        .iter()
        .flat_map(|w| words_of(w))
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .collect();
    let mut best = candidates(world, &wanted, want);
    if best.is_empty() && want.is_preference() {
        best = candidates(world, &wanted, Want::Any);
    }
    best.sort_by_key(|(score, e)| (*score, e.entity_id.clone()));
    pick(world, p, &text, want, &best)
}

/// Entities whose name, domain, device class or area explain every wanted word, scored by
/// how many of their own name words are left unexplained (fewer = more specific).
fn candidates<'w>(
    world: &'w World,
    wanted: &[String],
    want: Want,
) -> Vec<(usize, &'w WorldEntity)> {
    let mut best: Vec<(usize, &WorldEntity)> = Vec::new();
    for e in &world.entities {
        let domain = e.domain();
        if !want.admits(domain, e.device_class.as_deref()) {
            continue;
        }
        let mut name_words = words_of(e.name.as_deref().unwrap_or_default());
        let object = e
            .entity_id
            .split_once('.')
            .map(|(_, o)| o)
            .unwrap_or_default();
        for w in object.split('_') {
            if !name_words.iter().any(|x| x == w) {
                name_words.push(w.to_string());
            }
        }
        let mut extra: Vec<&str> = domain_words(domain).to_vec();
        if let Some(c) = e.device_class.as_deref() {
            extra.extend_from_slice(class_words(c));
        }
        // The area's words count too: "kitchen light" is the light in the Kitchen. Room words
        // match across languages: "bathroom" finds the area Badrum or a name with "badrum".
        let area_words = words_of(e.area.as_deref().unwrap_or_default());
        let mut rooms = rooms_in(&area_words);
        rooms.extend(rooms_in(&name_words));
        let by_room = room_words(wanted, &rooms);
        let all_match = wanted.iter().enumerate().all(|(i, w)| {
            name_words.iter().any(|x| x == w)
                || extra.contains(&w.as_str())
                || area_words.contains(w)
                || by_room[i]
        });
        if !all_match {
            continue;
        }
        // Fewer unexplained name words = a more specific match. A room word in the name
        // counts as explained when the rule named that room in any language.
        let wanted_rooms: Vec<usize> = wanted
            .iter()
            .zip(&by_room)
            .filter(|(_, hit)| **hit)
            .filter_map(|(w, _)| room_of(w))
            .chain(rooms_in(wanted))
            .collect();
        let unexplained = name_words
            .iter()
            .filter(|x| !wanted.contains(x))
            .filter(|x| !room_of(x).is_some_and(|r| wanted_rooms.contains(&r)))
            .count();
        best.push((unexplained, e));
    }
    best
}

fn pick<'w>(
    world: &'w World,
    p: &Phrase,
    text: &str,
    want: Want,
    best: &[(usize, &'w WorldEntity)],
) -> Result<&'w WorldEntity, SourceError> {
    match best {
        [] => {
            // Candidates: each name, and each name with its domain's words ("hallway light").
            let mut names: Vec<String> = Vec::new();
            for e in &world.entities {
                let name = e
                    .name
                    .clone()
                    .unwrap_or_else(|| e.entity_id.clone())
                    .to_lowercase();
                for w in domain_words(e.domain()).iter().take(2) {
                    if !name.contains(w) {
                        names.push(format!("{name} {w}"));
                    }
                }
                names.push(name);
            }
            let hint = enbygg_rules::compile::suggest(text, names.iter().map(String::as_str));
            let kind = match want {
                Want::Switchable => "nothing that can be switched",
                Want::Detect(d) => {
                    return err(
                        p.line,
                        format!(
                            "no {} in `{text}`{}",
                            d.sensor(),
                            if world
                                .entities
                                .iter()
                                .any(|e| want.admits(e.domain(), e.device_class.as_deref()))
                            {
                                ""
                            } else {
                                " (enbygg has none at all yet)"
                            }
                        ),
                    );
                }
                Want::Any | Want::OnOff | Want::Numeric | Want::Choice | Want::Level => "nothing",
            };
            err(p.line, format!("{kind} matches `{text}`{hint}"))
        }
        [(s, e), rest @ ..] => {
            let ties: Vec<&str> = rest
                .iter()
                .filter(|(s2, _)| s2 == s)
                .map(|(_, e)| e.entity_id.as_str())
                .collect();
            if ties.is_empty() {
                Ok(*e)
            } else {
                err(
                    p.line,
                    format!(
                        "`{text}` could be {} or {}: say which, e.g. with more words or the entity id",
                        e.entity_id,
                        ties.join(" or ")
                    ),
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Code generation

/// The select's own spelling of `wanted`, matched without regard to case, spaces or `_`.
fn pick_option(e: &WorldEntity, wanted: &str, line: u32) -> Result<String, SourceError> {
    if e.options.is_empty() {
        return Ok(wanted.to_string());
    }
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let w = norm(wanted);
    if let Some(o) = e.options.iter().find(|o| norm(o) == w) {
        return Ok(o.clone());
    }
    let name = e.name.as_deref().unwrap_or(&e.entity_id);
    err(
        line,
        format!(
            "`{wanted}` isn't one of {name}'s options: {}",
            e.options.join(", ")
        ),
    )
}

fn st_str(s: &str) -> String {
    format!("'{}'", s.replace('$', "$$").replace('\'', "$'"))
}

fn st_time(us: i64) -> String {
    enbygg_rules::value::format_time(us.max(0))
}

fn st_tod(us: i64) -> String {
    enbygg_rules::value::format_tod(us)
}

fn st_real(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

#[derive(Default)]
struct Gen {
    decls: Vec<String>,
    /// Statements that update edges and timers, run every scan before the rule's logic.
    pre: Vec<String>,
    body: Vec<String>,
    inputs: HashMap<String, String>,
    /// Every entity an expression read, in order: `touched[mark..]` after building one.
    touched: Vec<String>,
    n: usize,
}

impl Gen {
    fn fresh(&mut self, prefix: &str) -> String {
        self.n += 1;
        format!("{prefix}{}", self.n)
    }

    fn decl(&mut self, name: &str, ty: &str, pragma: &str) {
        let pragma = if pragma.is_empty() {
            String::new()
        } else {
            format!(" {pragma}")
        };
        self.decls.push(format!("  {name} : {ty};{pragma}"));
    }

    /// A BOOL input reading an entity (truthy, or `is 'state'`).
    fn bool_input(&mut self, entity: &str, is: Option<&str>) -> String {
        self.touched.push(entity.to_string());
        let key = format!("b|{entity}|{}", is.unwrap_or_default());
        if let Some(v) = self.inputs.get(&key) {
            return v.clone();
        }
        let v = self.fresh("in");
        let pragma = match is {
            Some(s) => format!("{{entity {} is {}}}", st_str(entity), st_str(s)),
            None => format!("{{entity {}}}", st_str(entity)),
        };
        self.decl(&v, "BOOL", &pragma);
        self.inputs.insert(key, v.clone());
        v
    }

    fn num_input(&mut self, entity: &str) -> String {
        self.touched.push(entity.to_string());
        let key = format!("n|{entity}");
        if let Some(v) = self.inputs.get(&key) {
            return v.clone();
        }
        let v = self.fresh("in");
        self.decl(&v, "LREAL", &format!("{{entity {}}}", st_str(entity)));
        self.inputs.insert(key, v.clone());
        v
    }

    fn text_input(&mut self, entity: &str) -> String {
        self.touched.push(entity.to_string());
        let key = format!("s|{entity}");
        if let Some(v) = self.inputs.get(&key) {
            return v.clone();
        }
        let v = self.fresh("in");
        self.decl(&v, "STRING", &format!("{{entity {}}}", st_str(entity)));
        self.inputs.insert(key, v.clone());
        v
    }

    /// TRUE while the entity exists with a real value.
    fn known_input(&mut self, entity: &str) -> String {
        let key = format!("k|{entity}");
        if let Some(v) = self.inputs.get(&key) {
            return v.clone();
        }
        let v = self.fresh("known");
        self.decl(&v, "BOOL", &format!("{{entity {} known}}", st_str(entity)));
        self.inputs.insert(key, v.clone());
        v
    }

    /// An event: TRUE for one scan when `expr` turns TRUE, counted only once its inputs were
    /// seen with real values and `expr` FALSE. So a rule doesn't fire because enbygg started,
    /// a file was saved or a device came back online while already past the threshold; it
    /// fires when the change itself is seen, as Home Assistant's triggers do.
    /// `entities` are the inputs `expr` reads (`touched[mark..]`).
    fn armed(&mut self, expr: &str, mark: usize) -> String {
        let mut entities: Vec<String> = self.touched[mark..].to_vec();
        entities.sort();
        entities.dedup();
        let known: Vec<String> = entities.iter().map(|e| self.known_input(e)).collect();
        let (armed, q) = (self.fresh("armed"), self.fresh("ev"));
        self.decl(&armed, "BOOL", "");
        self.decl(&q, "BOOL", "");
        let step = format!("{q} := {armed} AND ({expr}); {armed} := NOT ({expr});");
        self.pre.push(if known.is_empty() {
            step
        } else {
            format!(
                "IF {} THEN {step} ELSE {q} := FALSE; END_IF;",
                known.join(" AND ")
            )
        });
        q
    }

    /// `RISING(CLK := expr)`, returning `eN.Q`.
    fn rising(&mut self, expr: &str) -> String {
        let e = self.fresh("edge");
        self.decl(&e, "RISING", "");
        self.pre.push(format!("{e}(CLK := {expr});"));
        format!("{e}.Q")
    }
}

struct Ctx<'a> {
    world: &'a World,
    g: Gen,
}

impl Ctx<'_> {
    fn sun(&mut self, line: u32) -> Result<String, SourceError> {
        if !self.world.entities.iter().any(|e| e.entity_id == "sun.sun") {
            return err(
                line,
                "the sun's position is unknown: set latitude and longitude in enbygg.toml",
            );
        }
        Ok(self.g.bool_input("sun.sun", Some("above_horizon")))
    }

    /// "is on", "opens": prefer things with an on/off state.
    fn want_for(test: &StateTest) -> Want {
        match test {
            StateTest::On | StateTest::Off => Want::OnOff,
            StateTest::Is(_) | StateTest::IsNot(_) => Want::Any,
        }
    }

    fn state_expr(&mut self, e: &WorldEntity, test: &StateTest) -> String {
        match test {
            StateTest::On => self.g.bool_input(&e.entity_id, None),
            StateTest::Off => format!("NOT {}", self.g.bool_input(&e.entity_id, None)),
            StateTest::Is(s) => self.g.bool_input(&e.entity_id, Some(s)),
            StateTest::IsNot(s) => format!("NOT {}", self.g.bool_input(&e.entity_id, Some(s))),
        }
    }

    fn people(&mut self, line: u32) -> Result<Vec<String>, SourceError> {
        let mut ids: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| e.domain() == "person")
            .map(|e| e.entity_id.clone())
            .collect();
        if ids.is_empty() {
            ids = self
                .world
                .entities
                .iter()
                .filter(|e| e.domain() == "device_tracker")
                .map(|e| e.entity_id.clone())
                .collect();
        }
        if ids.is_empty() {
            return err(
                line,
                "nobody is tracked: add a person or a device tracker first",
            );
        }
        Ok(ids
            .iter()
            .map(|id| self.g.bool_input(id, Some("home")))
            .collect())
    }

    fn cmp(op: CmpOp) -> &'static str {
        match op {
            CmpOp::Gt => ">",
            CmpOp::Lt => "<",
            CmpOp::Ge => ">=",
            CmpOp::Le => "<=",
            CmpOp::Eq => "=",
        }
    }

    /// An ST expression for a condition; edges and timers add statements to `pre`.
    fn cond(&mut self, c: &Cond, line: u32) -> Result<String, SourceError> {
        Ok(match c {
            Cond::And(a, b) => format!("({} AND {})", self.cond(a, line)?, self.cond(b, line)?),
            Cond::Or(a, b) => format!("({} OR {})", self.cond(a, line)?, self.cond(b, line)?),
            Cond::Not(a) => format!("NOT ({})", self.cond(a, line)?),
            Cond::Atom(a) => self.atom(a, line)?,
        })
    }

    fn atom(&mut self, a: &Atom, line: u32) -> Result<String, SourceError> {
        Ok(match a {
            Atom::State(p, test) => {
                let e = resolve(self.world, p, Self::want_for(test))?.clone();
                self.state_expr(&e, test)
            }
            Atom::Cmp(p, op, n) => {
                let e = resolve(self.world, p, Want::Numeric)?.clone();
                let v = self.g.num_input(&e.entity_id);
                format!("({v} {} {})", Self::cmp(*op), st_real(*n))
            }
            Atom::Becomes(p, test) => {
                let e = resolve(self.world, p, Self::want_for(test))?.clone();
                let mark = self.g.touched.len();
                let level = self.state_expr(&e, test);
                self.g.armed(&level, mark)
            }
            Atom::Crosses(p, op, n) => {
                let e = resolve(self.world, p, Want::Numeric)?.clone();
                let mark = self.g.touched.len();
                let v = self.g.num_input(&e.entity_id);
                self.g
                    .armed(&format!("{v} {} {}", Self::cmp(*op), st_real(*n)), mark)
            }
            Atom::Changes(p) => {
                let e = resolve(self.world, p, Want::Any)?.clone();
                let s = self.g.text_input(&e.entity_id);
                let (prev, seen, out) = (
                    self.g.fresh("prev"),
                    self.g.fresh("seen"),
                    self.g.fresh("chg"),
                );
                self.g.decl(&prev, "STRING", "");
                self.g.decl(&seen, "BOOL", "");
                self.g.decl(&out, "BOOL", "");
                self.g.pre.push(format!(
                    "{out} := {seen} AND ({s} <> {prev}); {prev} := {s}; {seen} := TRUE;"
                ));
                out
            }
            Atom::For(inner, d) => {
                if inner.is_edge() {
                    return err(line, "`for` needs a state (is open), not an event (opens)");
                }
                let level = self.atom(inner, line)?;
                let t = self.g.fresh("held");
                self.g.decl(&t, "TON", "");
                self.g
                    .pre
                    .push(format!("{t}(IN := {level}, PT := {});", st_time(*d)));
                format!("{t}.Q")
            }
            Atom::Detect(kind, p) => {
                let e = resolve(self.world, p, Want::Detect(*kind))?.clone();
                self.g.bool_input(&e.entity_id, None)
            }
            Atom::SunUp(up) => {
                let s = self.sun(line)?;
                if *up { s } else { format!("NOT {s}") }
            }
            Atom::SunEdge(rises) => {
                let mark = self.g.touched.len();
                let s = self.sun(line)?;
                self.g
                    .armed(&if *rises { s } else { format!("NOT {s}") }, mark)
            }
            Atom::Home(any) => {
                let people = self.people(line)?;
                let any_home = format!("({})", people.join(" OR "));
                if *any {
                    any_home
                } else {
                    format!("NOT {any_home}")
                }
            }
            Atom::EveryoneHome => format!("({})", self.people(line)?.join(" AND ")),
            Atom::After(t) => format!("(NOW_TOD() >= {})", st_tod(*t)),
            Atom::Before(t) => format!("(NOW_TOD() < {})", st_tod(*t)),
            Atom::Between(a, b) => {
                let join = if a <= b { "AND" } else { "OR" };
                format!(
                    "(NOW_TOD() >= {} {join} NOW_TOD() < {})",
                    st_tod(*a),
                    st_tod(*b)
                )
            }
            Atom::Days(mask) => days_expr(*mask),
        })
    }
}

fn days_expr(mask: u8) -> String {
    match mask {
        0b0111_1111 => "TRUE".into(),
        0b0001_1111 => "(WEEKDAY() <= 5)".into(),
        0b0110_0000 => "(WEEKDAY() >= 6)".into(),
        _ => {
            let days: Vec<String> = (0..7)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| format!("WEEKDAY() = {}", i + 1))
                .collect();
            format!("({})", days.join(" OR "))
        }
    }
}

/// The service call that does a switch action.
fn switch_call(e: &WorldEntity, on: Option<bool>) -> String {
    let d = e.domain();
    let service = match (d, on) {
        ("cover", Some(true)) => "open_cover",
        ("cover", Some(false)) => "close_cover",
        ("lock", Some(true)) => "lock",
        ("lock", Some(false)) => "unlock",
        (_, Some(true)) => "turn_on",
        (_, Some(false)) => "turn_off",
        (_, None) => "toggle",
    };
    format!("{d}.{service}")
}

/// A JSON number, integral when the value is whole (`60`, not `60.0`).
fn num_json(n: f64) -> serde_json::Value {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        serde_json::json!(n as i64)
    } else {
        serde_json::json!(n)
    }
}

fn json_obj(data: &[(String, serde_json::Value)]) -> String {
    let m: serde_json::Map<String, serde_json::Value> = data.iter().cloned().collect();
    if m.is_empty() {
        String::new()
    } else {
        serde_json::Value::Object(m).to_string()
    }
}

/// Translate a `.rules` file to Structured Text.
pub fn translate(src: &str, world: &World) -> Result<String, SourceError> {
    let (st, mut skipped) = translate_rules(src, world)?;
    if skipped.is_empty() {
        Ok(st)
    } else {
        Err(skipped.remove(0))
    }
}

/// Like [`translate`], but a rule with a problem is left out instead of failing the file. Gives
/// the Structured Text of the rules that work and the problems of the others, in line order.
/// Fails only when no rule works.
pub fn translate_rules(
    src: &str,
    world: &World,
) -> Result<(String, Vec<SourceError>), SourceError> {
    let (rules, mut problems) = parse(src);
    let mut out = String::new();
    let mut owners: HashMap<String, (u32, String)> = HashMap::new();
    let mut working = 0;
    for (idx, rule) in rules.iter().enumerate() {
        if rule.broken {
            continue;
        }
        // A rule that fails part-way must not claim the devices it named before failing.
        let before = owners.clone();
        match rule_st(rule, idx, world, &mut owners) {
            Ok(st) => {
                out.push_str(&st);
                working += 1;
            }
            Err(e) => {
                problems.push(e);
                owners = before;
            }
        }
    }
    problems.sort_by_key(|e| (e.line, e.col));
    if working == 0 {
        if problems.is_empty() {
            return Ok((out, problems));
        }
        return Err(problems.remove(0));
    }
    Ok((out, problems))
}

/// One rule as a Structured Text program.
fn rule_st(
    rule: &Rule,
    idx: usize,
    world: &World,
    owners: &mut HashMap<String, (u32, String)>,
) -> Result<String, SourceError> {
    let mut out = String::new();
    {
        let mut cx = Ctx {
            world,
            g: Gen::default(),
        };
        let line = rule.line;
        let mut guard = Vec::new();
        for (l, a) in &rule.actions {
            if let Action::OnlyIf(c) = a {
                if c.has_edge() {
                    return err(*l, "`only if` takes a state, not an event");
                }
                guard.push(cx.cond(c, *l)?);
            }
        }
        // The trigger: `fire` is TRUE for one scan when the rule starts.
        let is_while = matches!(rule.header, Header::While(_));
        let level = match &rule.header {
            Header::When(c) => {
                if c.has_edge() {
                    cx.cond(c, line)?
                } else {
                    let mark = cx.g.touched.len();
                    let l = cx.cond(c, line)?;
                    cx.g.armed(&l, mark)
                }
            }
            Header::While(c) => {
                if c.has_edge() {
                    return err(
                        line,
                        "`while` describes a state; for events like `opens` use `when`",
                    );
                }
                cx.cond(c, line)?
            }
            Header::At { times, days } => {
                let mut edges = Vec::new();
                for t in times {
                    let mark = cx.g.touched.len();
                    let level = match t {
                        AtTime::Tod(t) => format!("NOW_TOD() >= {}", st_tod(*t)),
                        AtTime::Sunrise => cx.sun(line)?,
                        AtTime::Sunset => format!("NOT {}", cx.sun(line)?),
                    };
                    edges.push(cx.g.armed(&level, mark));
                }
                let mut e = format!("({})", edges.join(" OR "));
                if let Some(d) = days {
                    e = format!("{e} AND {}", days_expr(*d));
                }
                e
            }
            Header::Every(d) => {
                let t = cx.g.fresh("every");
                cx.g.decl(&t, "TON", "");
                cx.g.pre
                    .push(format!("{t}(IN := TRUE, PT := {});", st_time(*d)));
                cx.g.pre.push(format!(
                    "IF {t}.Q THEN {t}(IN := FALSE, PT := {p}); {t}(IN := TRUE, PT := {p}); fire := TRUE; END_IF;",
                    p = st_time(*d)
                ));
                "fire".into()
            }
        };
        let g = &mut cx.g;
        g.decl("fire", "BOOL", "");
        if !matches!(rule.header, Header::Every(_)) {
            g.body.push(format!("fire := {level};"));
        } else {
            g.pre.insert(0, "fire := FALSE;".into());
        }
        if !guard.is_empty() {
            g.body
                .push(format!("fire := fire AND {};", guard.join(" AND ")));
        }

        // While rules: `active` is the level (extended by `keep ... after`); entering it is
        // an edge for one-off actions.
        let keep = rule.actions.iter().find_map(|(_, a)| match a {
            Action::Keep(d) => Some(*d),
            _ => None,
        });
        if keep.is_some() && !is_while {
            return err(line, "`keep ... after` belongs to `while` rules");
        }
        let active = if is_while {
            cx.g.decl("active", "BOOL", "");
            match keep {
                Some(d) => {
                    cx.g.decl("keep", "TOF", "");
                    cx.g.body
                        .push(format!("keep(IN := fire, PT := {});", st_time(d)));
                    cx.g.body.push("active := keep.Q;".into());
                }
                None => cx.g.body.push("active := fire;".into()),
            }
            let e = cx.g.rising("active");
            // The edge must see this scan's `active`: evaluate it after.
            if let Some(stmt) = cx.g.pre.pop() {
                cx.g.body.push(stmt);
            }
            Some(e)
        } else {
            None
        };

        // Actions, grouped by `wait`.
        let mut delay = 0i64;
        let mut groups: Vec<(i64, Vec<(u32, &Action)>)> = vec![(0, Vec::new())];
        for (l, a) in &rule.actions {
            match a {
                Action::Wait(d) => {
                    if is_while {
                        return err(*l, "`wait` belongs to `when` rules");
                    }
                    delay += d;
                    groups.push((delay, Vec::new()));
                }
                Action::Keep(_) | Action::OnlyIf(_) => {}
                other => {
                    if let Some(g) = groups.last_mut() {
                        g.1.push((*l, other));
                    }
                }
            }
        }
        if groups.iter().all(|g| g.1.is_empty()) {
            return err(
                line,
                "this rule does nothing yet: add indented lines such as `  hallway light on`",
            );
        }
        let sequenced = groups.len() > 1;
        if sequenced {
            cx.g.decl("seq", "SR", "");
            cx.g.body.push("seq(S1 := fire, R := FALSE);".into());
        }
        let mut last_edge = String::new();
        let mut timers = Vec::new();
        for (gi, (at, actions)) in groups.iter().enumerate() {
            let trig = if gi == 0 {
                active.clone().unwrap_or_else(|| "fire".into())
            } else {
                let t = cx.g.fresh("wait");
                cx.g.decl(&t, "TON", "");
                cx.g.body
                    .push(format!("{t}(IN := seq.Q1, PT := {});", st_time(*at)));
                timers.push((t.clone(), *at));
                let e = cx.g.fresh("edge");
                cx.g.decl(&e, "RISING", "");
                cx.g.body.push(format!("{e}(CLK := {t}.Q);"));
                last_edge = format!("{e}.Q");
                last_edge.clone()
            };
            // While rules: outputs follow the `active` level; one-off actions use its edge.
            let level = if is_while {
                "active".to_string()
            } else {
                trig.clone()
            };
            for (l, a) in actions {
                cx.action(a, *l, &trig, &level, is_while, owners, idx)?;
            }
        }
        if sequenced {
            let mut reset = format!("IF {last_edge} THEN seq(S1 := FALSE, R := TRUE);");
            for (t, at) in &timers {
                let _ = write!(reset, " {t}(IN := FALSE, PT := {});", st_time(*at));
            }
            reset.push_str(" END_IF;");
            cx.g.body.push(reset);
        }

        // Drop the while-rule entry edge when no one-off action uses it.
        if let Some(e) = &active {
            let inst = e.trim_end_matches(".Q").to_string();
            let used = cx.g.body.iter().any(|b| b.contains(e.as_str()));
            if !used {
                cx.g.body.retain(|b| !b.starts_with(&format!("{inst}(")));
                cx.g.decls
                    .retain(|d| !d.starts_with(&format!("  {inst} :")));
            }
        }
        let _ = writeln!(
            out,
            "(* line {line}: {} *)",
            rule.title.replace("*)", "* )")
        );
        let _ = writeln!(
            out,
            "{{title {}}} {{task 'on_change'}}",
            st_str(&rule.title)
        );
        let _ = writeln!(out, "PROGRAM rule_{}", idx + 1);
        let _ = writeln!(out, "VAR");
        for d in &cx.g.decls {
            let _ = writeln!(out, "{d}");
        }
        let _ = writeln!(out, "END_VAR");
        for s in cx.g.pre.iter().chain(&cx.g.body) {
            let _ = writeln!(out, "{s}");
        }
        let _ = writeln!(out, "END_PROGRAM\n");
    }
    Ok(out)
}

impl Ctx<'_> {
    #[allow(clippy::too_many_arguments)]
    fn action(
        &mut self,
        a: &Action,
        line: u32,
        trig: &str,
        level: &str,
        is_while: bool,
        owners: &mut HashMap<String, (u32, String)>,
        rule_idx: usize,
    ) -> Result<(), SourceError> {
        match a {
            Action::Switch {
                target,
                on,
                data,
                hold,
            } => {
                let e = resolve(self.world, target, Want::Switchable)?.clone();
                let level_output = is_while || hold.is_some();
                if level_output {
                    if *on != Some(true) {
                        return err(
                            line,
                            "a `while` rule keeps things on; to turn something off, use `when`",
                        );
                    }
                    let owner = format!("rule {}", rule_idx + 1);
                    if let Some((l, o)) = owners.get(&e.entity_id)
                        && *o != owner
                    {
                        return err(
                            line,
                            format!(
                                "{} is already controlled by the rule on line {l}",
                                e.entity_id
                            ),
                        );
                    }
                    owners.insert(e.entity_id.clone(), (line, owner));
                    let o = self.g.fresh("out");
                    let mut pragma = format!("{{entity {}", st_str(&e.entity_id));
                    for (k, v) in data {
                        let _ = write!(
                            pragma,
                            " {k} := {}",
                            match v {
                                serde_json::Value::String(s) => st_str(s),
                                other => other.to_string(),
                            }
                        );
                    }
                    pragma.push('}');
                    self.g.decl(&o, "BOOL", &pragma);
                    match hold {
                        Some(d) => {
                            let p = self.g.fresh("hold");
                            self.g.decl(&p, "TP", "");
                            self.g
                                .body
                                .push(format!("{p}(IN := {trig}, PT := {});", st_time(*d)));
                            self.g.body.push(format!("{o} := {p}.Q;"));
                        }
                        None => self.g.body.push(format!("{o} := {level};")),
                    }
                } else {
                    let service = switch_call(&e, *on);
                    let data = json_obj(data);
                    self.g.body.push(format!(
                        "IF {trig} THEN CALL_SERVICE({}, {}, {}); END_IF;",
                        st_str(&service),
                        st_str(&e.entity_id),
                        st_str(&data)
                    ));
                }
            }
            Action::Notify {
                target,
                message,
                priority: None,
            } => {
                self.g.body.push(format!(
                    "IF {trig} THEN NOTIFY({}, {}); END_IF;",
                    st_str(target),
                    st_str(message)
                ));
            }
            Action::Notify {
                target,
                message,
                priority: Some(p),
            } => {
                let data = serde_json::json!({"message": message, "data": {"priority": p}});
                self.g.body.push(format!(
                    "IF {trig} THEN CALL_SERVICE({}, '', {}); END_IF;",
                    st_str(&format!("notify.{target}")),
                    st_str(&data.to_string())
                ));
            }
            Action::Set { target, value } => {
                let want = match value {
                    SetValue::Text(_) => Want::Choice,
                    SetValue::Num(..) => Want::Level,
                };
                let e = resolve(self.world, target, want)?.clone();
                let d = e.domain();
                let (service, data) = match (d, value) {
                    ("light", SetValue::Num(n, _)) => (
                        "light.turn_on".to_string(),
                        serde_json::json!({"brightness_pct": num_json(*n)}),
                    ),
                    ("number" | "input_number", SetValue::Num(n, _)) => (
                        format!("{d}.set_value"),
                        serde_json::json!({"value": num_json(*n)}),
                    ),
                    ("climate", SetValue::Num(n, _)) => (
                        "climate.set_temperature".into(),
                        serde_json::json!({"temperature": num_json(*n)}),
                    ),
                    ("select" | "input_select", SetValue::Text(t)) => (
                        format!("{d}.select_option"),
                        serde_json::json!({"option": pick_option(&e, t, line)?}),
                    ),
                    ("input_text" | "text", SetValue::Text(t)) => {
                        (format!("{d}.set_value"), serde_json::json!({"value": t}))
                    }
                    _ => {
                        return err(
                            line,
                            format!("I don't know how to set {} to that", e.entity_id),
                        );
                    }
                };
                self.g.body.push(format!(
                    "IF {trig} THEN CALL_SERVICE({}, {}, {}); END_IF;",
                    st_str(&service),
                    st_str(&e.entity_id),
                    st_str(&data.to_string())
                ));
            }
            Action::Call {
                service,
                target,
                data,
            } => {
                let entity = match target {
                    Some(p) => resolve(self.world, p, Want::Any)?.entity_id.clone(),
                    None => String::new(),
                };
                self.g.body.push(format!(
                    "IF {trig} THEN CALL_SERVICE({}, {}, {}); END_IF;",
                    st_str(service),
                    st_str(&entity),
                    st_str(&json_obj(data))
                ));
            }
            Action::Wait(_) | Action::Keep(_) | Action::OnlyIf(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
