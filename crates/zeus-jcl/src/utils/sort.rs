//! SORT: sorts, merges or copies records (DFSORT control statements).
//!
//! Statements: SORT / MERGE FIELDS=(p,l,f,o,...) or FIELDS=COPY (with
//! FORMAT=f), INCLUDE / OMIT COND=(...) | ALL | NONE, INREC / OUTREC
//! FIELDS= / BUILD=, SUM FIELDS=(...) | NONE, OPTION COPY, OUTFIL
//! (FNAMES, FILES, INCLUDE, OMIT, OUTREC, BUILD, SAVE, STARTREC, ENDREC,
//! SPLIT, SPLITBY, LINES, HEADER1/2, TRAILER1/2, REMOVECC). Formats: CH,
//! AC (character), ZD, PD, BI, FI, FS / CSF, UFF, SFF. Symbols from
//! SYMNAMES (`name,p,l,f` or `name,constant`) may be used for fields and
//! constants. Input is SORTIN (SORTINnn for MERGE), output SORTOUT and
//! the OUTFIL data sets.
//!
//! The records of a variable-length data set start with their RDW, so
//! that data begin at position 5.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::Write;

use zeus_cobol::ebcdic;
use zeus_ds::catalog::{EntryKind, Recfm, WriteMode};
use zeus_ds::format::RecordFormat;

use super::sortfield::{Change, Field, Fmt, slice, strip_parens};
use crate::job::{DdKind, Outcome, ProgramResult, StepCtx};

/// A condition operand: another field or a constant.
#[derive(Debug, Clone)]
enum Operand {
    Field(Field),
    Bytes(Vec<u8>),
    /// A hexadecimal constant: padded with binary zeros.
    Hex(Vec<u8>),
    Number(i128),
}

#[derive(Debug, Clone)]
enum Cond {
    Always(bool),
    Cmp(Field, String, Operand),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
}

impl Cond {
    fn eval(&self, r: &[u8]) -> bool {
        match self {
            Cond::Always(b) => *b,
            Cond::And(a, b) => a.eval(r) && b.eval(r),
            Cond::Or(a, b) => a.eval(r) || b.eval(r),
            Cond::Cmp(f, op, rhs) => {
                let fixed = |c: &[u8], pad: u8| {
                    let mut c = c.to_vec();
                    c.resize(f.len, pad);
                    f.bytes(r).cmp(&c)
                };
                let o = match rhs {
                    Operand::Field(g) if f.fmt == Fmt::Ch => {
                        // the shorter field is padded
                        let (mut a, mut b) = (f.bytes(r), g.bytes(r));
                        let n = a.len().max(b.len());
                        a.resize(n, ebcdic::SPACE);
                        b.resize(n, ebcdic::SPACE);
                        a.cmp(&b)
                    }
                    Operand::Field(g) => f.number(r).cmp(&g.number(r)),
                    Operand::Bytes(c) => fixed(c, ebcdic::SPACE),
                    Operand::Hex(c) => fixed(c, 0),
                    Operand::Number(n) if f.fmt == Fmt::Ch => {
                        fixed(&ebcdic::encode(&n.to_string()), ebcdic::SPACE)
                    }
                    Operand::Number(n) => f.number(r).cmp(n),
                };
                match op.as_str() {
                    "EQ" => o == Ordering::Equal,
                    "NE" => o != Ordering::Equal,
                    "GT" => o == Ordering::Greater,
                    "GE" => o != Ordering::Less,
                    "LT" => o == Ordering::Less,
                    _ => o != Ordering::Greater,
                }
            }
        }
    }
}

/// OUTREC / INREC item.
#[derive(Debug, Clone)]
enum Item {
    Column(usize),
    Copy(usize, usize),
    /// From a position to the end of a variable-length record.
    Rest(usize),
    Const(Vec<u8>),
    /// A numeric field edited or converted.
    Number(Field, Change),
}

/// Item of a report header or trailer.
#[derive(Debug, Clone)]
enum Element {
    Column(usize),
    /// `n/`: n line ends.
    Lines(usize),
    Const(Vec<u8>),
    /// An unedited field of the first record.
    Copy(usize, usize),
    Page(Option<Change>),
    /// The count of records plus a number, 8 digits by default.
    Count(i128, Option<Change>, usize),
    Date,
    Time,
    Stat(Stat, Field, Change),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stat {
    Total,
    Min,
    Max,
    Avg,
}

#[derive(Debug, Default)]
struct Report {
    header1: Option<Vec<Element>>,
    trailer1: Option<Vec<Element>>,
    header2: Option<Vec<Element>>,
    trailer2: Option<Vec<Element>>,
    lines: Option<usize>,
    remove_cc: bool,
}

impl Report {
    fn is_used(&self) -> bool {
        self.lines.is_some()
            || [&self.header1, &self.trailer1, &self.header2, &self.trailer2]
                .iter()
                .any(|x| x.is_some())
    }
}

#[derive(Debug, Default)]
struct Outfil {
    dds: Vec<String>,
    include: Option<(bool, Cond)>,
    build: Option<Vec<Item>>,
    save: bool,
    start: usize,
    end: Option<usize>,
    /// Records written to each data set in turn.
    split_by: Option<usize>,
    report: Report,
}

#[derive(Debug, Default)]
struct Control {
    /// A SORT, MERGE or OPTION COPY statement was given.
    stated: bool,
    copy: bool,
    keys: Vec<(Field, bool)>,
    include: Option<(bool, Cond)>,
    inrec: Option<Vec<Item>>,
    outrec: Option<Vec<Item>>,
    sum: Option<Vec<Field>>,
    outfil: Vec<Outfil>,
}

/// Splits a statement's operand list at top-level commas.
pub fn split_top(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut quoted = false;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                cur.push(c);
            }
            '(' if !quoted => {
                depth += 1;
                cur.push(c);
            }
            ')' if !quoted => {
                depth -= 1;
                cur.push(c);
            }
            ',' if !quoted && depth == 0 => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Value of keyword `key` in a statement's operands.
fn keyword<'a>(ops: &'a [String], key: &str) -> Option<&'a str> {
    ops.iter().find_map(|o| {
        let (k, v) = o.split_once('=')?;
        k.trim().eq_ignore_ascii_case(key).then_some(v.trim())
    })
}

/// Character / hexadecimal / decimal constant.
fn constant(s: &str) -> Option<Operand> {
    if let Some(c) = s.strip_prefix("C'").and_then(|c| c.strip_suffix('\'')) {
        return Some(Operand::Bytes(ebcdic::encode(&c.replace("''", "'"))));
    }
    if let Some(h) = s.strip_prefix("X'").and_then(|c| c.strip_suffix('\'')) {
        let bytes: Option<Vec<u8>> = (0..h.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(h.get(i..i + 2)?, 16).ok())
            .collect();
        return bytes.map(Operand::Hex);
    }
    s.trim_start_matches('+')
        .parse::<i128>()
        .ok()
        .map(Operand::Number)
}

/// The bytes of a character or hexadecimal constant with an optional
/// repetition (`5C'*'`; `quoted`: `'...'` without C as in headers).
fn literal(s: &str, quoted: bool) -> Option<Vec<u8>> {
    let n = s.find(|c: char| !c.is_ascii_digit())?;
    let times: usize = if n == 0 { 1 } else { s[..n].parse().ok()? };
    let body = &s[n..];
    let one = match constant(body) {
        Some(Operand::Bytes(b) | Operand::Hex(b)) => b,
        _ if quoted && body.starts_with('\'') => match constant(&format!("C{body}")) {
            Some(Operand::Bytes(b)) => b,
            _ => return None,
        },
        _ => return None,
    };
    Some(one.repeat(times))
}

/// `nX` (blanks) and `nZ` (binary zeros).
fn filler(s: &str) -> Option<Vec<u8>> {
    let (n, b) = s
        .strip_suffix('X')
        .map(|n| (n, ebcdic::SPACE))
        .or_else(|| s.strip_suffix('Z').map(|n| (n, 0)))?;
    let n = if n.is_empty() { 1 } else { n.parse().ok()? };
    Some(vec![b; n])
}

/// Splits `c:item`.
fn column(s: &str) -> (Option<usize>, &str) {
    match s.split_once(':') {
        Some((c, rest)) => match c.trim().parse::<usize>() {
            Ok(c) if c > 0 => (Some(c), rest.trim()),
            _ => (None, s),
        },
        None => (None, s),
    }
}

struct Parser {
    symbols: HashMap<String, String>,
}

impl Parser {
    /// Replaces symbols in a list of operands.
    fn expand(&self, items: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for i in items {
            match self.symbols.get(i.trim()) {
                Some(v) => out.extend(split_top(v)),
                None => out.push(i.trim().to_string()),
            }
        }
        out
    }

    /// As `expand` for reformatting items: a symbol may follow a column,
    /// and its format only counts when an edit or conversion follows
    /// (marked with `~`).
    fn expand_items(&self, items: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for i in items {
            let i = i.trim();
            let (col, name) = column(i);
            let Some(v) = self.symbols.get(name) else {
                out.push(i.to_string());
                continue;
            };
            let mut parts = split_top(v);
            if let Some(f) = parts.get_mut(2) {
                f.insert(0, '~');
            }
            if let (Some(c), Some(p)) = (col, parts.first_mut()) {
                *p = format!("{c}:{p}");
            }
            out.extend(parts);
        }
        out
    }

    /// `p,l[,f]` at `items[*i]`.
    fn field(items: &[String], i: &mut usize, default: Option<Fmt>) -> Result<Field, String> {
        let number =
            |k: usize| -> Option<usize> { items.get(k)?.trim().parse().ok().filter(|n| *n > 0) };
        let pos = number(*i)
            .ok_or_else(|| format!("bad field {}", items.get(*i).map_or("", String::as_str)))?;
        let len = number(*i + 1).ok_or("bad length")?;
        *i += 2;
        let fmt = match items.get(*i).and_then(|f| Fmt::parse(f.trim())) {
            Some(f) => {
                *i += 1;
                f
            }
            None => default.unwrap_or(Fmt::Ch),
        };
        if fmt == Fmt::Fi && len > 8 {
            return Err("FI field longer than 8 bytes".into());
        }
        Ok(Field { pos, len, fmt })
    }

    fn fields(&self, s: &str, default: Option<Fmt>) -> Result<Vec<(Field, bool)>, String> {
        let items = self.expand(split_top(strip_parens(s)));
        let mut out = Vec::new();
        let mut i = 0;
        while i < items.len() {
            let f = Self::field(&items, &mut i, default)?;
            let asc = match items.get(i).map(String::as_str) {
                Some("A") => true,
                Some("D") => false,
                _ => return Err("A or D expected".into()),
            };
            i += 1;
            out.push((f, asc));
        }
        Ok(out)
    }

    /// The fields of SUM.
    fn sums(&self, s: &str, default: Option<Fmt>) -> Result<Vec<Field>, String> {
        let items = self.expand(split_top(strip_parens(s)));
        let mut out = Vec::new();
        let mut i = 0;
        while i < items.len() {
            let f = Self::field(&items, &mut i, default)?;
            if !matches!(f.fmt, Fmt::Bi | Fmt::Fi | Fmt::Pd | Fmt::Zd) {
                return Err(format!("SUM of format {:?}", f.fmt));
            }
            out.push(f);
        }
        Ok(out)
    }

    /// AND is evaluated before OR; parentheses change the order.
    fn cond(&self, s: &str, default: Option<Fmt>) -> Result<Cond, String> {
        match s.to_ascii_uppercase().as_str() {
            "ALL" | "(ALL)" => return Ok(Cond::Always(true)),
            "NONE" | "(NONE)" => return Ok(Cond::Always(false)),
            _ => {}
        }
        let items = self.expand(split_top(strip_parens(s)));
        let mut i = 0;
        let mut any: Option<Cond> = None;
        let mut all: Option<Cond> = None;
        loop {
            let c = self.relation(&items, &mut i, default)?;
            all = Some(match all {
                Some(a) => Cond::And(Box::new(a), Box::new(c)),
                None => c,
            });
            let join = items.get(i).map(|j| j.to_ascii_uppercase());
            i += 1;
            if matches!(join.as_deref(), Some("AND" | "&")) {
                continue;
            }
            any = match (any, all.take()) {
                (Some(a), Some(b)) => Some(Cond::Or(Box::new(a), Box::new(b))),
                (a, b) => a.or(b),
            };
            match join.as_deref() {
                Some("OR" | "|") => {}
                None => return any.ok_or_else(|| "empty condition".into()),
                Some(j) => return Err(format!("AND or OR expected, found {j}")),
            }
        }
    }

    fn relation(
        &self,
        items: &[String],
        i: &mut usize,
        default: Option<Fmt>,
    ) -> Result<Cond, String> {
        if let Some(group) = items.get(*i).filter(|g| g.starts_with('(')) {
            *i += 1;
            return self.cond(group, default);
        }
        let f = Self::field(items, i, default)?;
        let op = items
            .get(*i)
            .map(|o| o.to_ascii_uppercase())
            .ok_or("operator expected")?;
        if !matches!(op.as_str(), "EQ" | "NE" | "GT" | "GE" | "LT" | "LE") {
            return Err(format!("bad relation {op}"));
        }
        *i += 1;
        let rhs = items.get(*i).ok_or("operand expected")?;
        let is_length = |s: &String| s.parse::<usize>().is_ok();
        let rhs = if is_length(rhs) && items.get(*i + 1).is_some_and(is_length) {
            Operand::Field(Self::field(items, i, Some(f.fmt))?)
        } else {
            let c = constant(rhs).ok_or_else(|| format!("bad constant {rhs}"))?;
            *i += 1;
            c
        };
        Ok(Cond::Cmp(f, op, rhs))
    }

    fn items(&self, s: &str) -> Result<Vec<Item>, String> {
        let raw = self.expand_items(split_top(strip_parens(s)));
        let mut out = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            let (col, t) = column(&raw[i]);
            if let Some(c) = col {
                out.push(Item::Column(c));
            }
            if t.is_empty() {
                i += 1;
                continue;
            }
            if let Some(b) = filler(t).or_else(|| literal(t, false)) {
                out.push(Item::Const(b));
                i += 1;
                continue;
            }
            let pos: usize = t
                .parse()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("item {t} is not supported"))?;
            let Some(len) = raw.get(i + 1).and_then(|l| l.parse::<usize>().ok()) else {
                if i + 1 == raw.len() {
                    out.push(Item::Rest(pos));
                    break;
                }
                return Err("bad length".into());
            };
            i += 2;
            let written = raw.get(i).map(|f| f.trim());
            let symbol = written.is_some_and(|f| f.starts_with('~'));
            let fmt = written.and_then(|f| Fmt::parse(f.trim_start_matches('~')));
            let Some(fmt) = fmt else {
                if raw
                    .get(i)
                    .is_some_and(|x| x.starts_with("EDIT=") || x.starts_with("TO="))
                {
                    return Err(format!("format expected after {pos},{len}"));
                }
                out.push(Item::Copy(pos, len));
                continue;
            };
            i += 1;
            match Change::read(&raw, &mut i)? {
                Some(c) => out.push(Item::Number(Field { pos, len, fmt }, c)),
                None if symbol || fmt == Fmt::Ch => out.push(Item::Copy(pos, len)),
                None => out.push(Item::Number(Field { pos, len, fmt }, Change::default())),
            }
        }
        Ok(out)
    }

    /// The items of a report header or trailer.
    fn elements(&self, s: &str) -> Result<Vec<Element>, String> {
        let raw = self.expand_items(split_top(strip_parens(s)));
        let mut out = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            let (col, t) = column(&raw[i]);
            i += 1;
            if let Some(c) = col {
                out.push(Element::Column(c));
            }
            if t.is_empty() {
                continue;
            }
            if t.ends_with('/') {
                // `/`, `//`, `5/`
                let slashes = t.chars().rev().take_while(|c| *c == '/').count();
                let n = &t[..t.len() - slashes];
                let n = if n.is_empty() {
                    slashes
                } else {
                    n.parse().map_err(|_| format!("bad item {t}"))?
                };
                out.push(Element::Lines(n));
                continue;
            }
            if let Some(b) = filler(t).or_else(|| literal(t, true)) {
                out.push(Element::Const(b));
                continue;
            }
            if let Ok(pos) = t.parse::<usize>() {
                let len = raw
                    .get(i)
                    .and_then(|l| l.parse().ok())
                    .ok_or("bad length")?;
                i += 1;
                if raw.get(i).is_some_and(|f| f.starts_with('~')) {
                    i += 1;
                }
                out.push(Element::Copy(pos.max(1), len));
                continue;
            }
            let (key, value) = match t.split_once('=') {
                Some((k, v)) => (k.trim(), Some(v.trim())),
                None => (t, None),
            };
            let change = |v: &str| -> Result<Change, String> {
                let items = split_top(strip_parens(v));
                let mut k = 0;
                Change::read(&items, &mut k)?
                    .filter(|_| k == items.len())
                    .ok_or_else(|| format!("bad item {t}"))
            };
            let key = key.trim_start_matches('&');
            let stat = match key {
                "TOTAL" | "TOT" => Some(Stat::Total),
                "MIN" => Some(Stat::Min),
                "MAX" => Some(Stat::Max),
                "AVG" => Some(Stat::Avg),
                _ => None,
            };
            out.push(match (stat, key, value) {
                (Some(stat), _, Some(v)) => {
                    let mut items = self.expand_items(split_top(strip_parens(v)));
                    for x in &mut items {
                        *x = x.trim_start_matches('~').to_string();
                    }
                    let mut k = 0;
                    let f = Self::field(&items, &mut k, None)?;
                    if f.fmt == Fmt::Ch {
                        return Err(format!("numeric format expected in {t}"));
                    }
                    let c = Change::read(&items, &mut k)?.unwrap_or_default();
                    if k != items.len() {
                        return Err(format!("bad item {t}"));
                    }
                    Element::Stat(stat, f, c)
                }
                (_, "PAGE", v) => Element::Page(v.map(change).transpose()?),
                (_, "DATE", None) => Element::Date,
                (_, "TIME", None) => Element::Time,
                (_, "COUNT15", None) => Element::Count(0, None, 15),
                (_, k, v) if k.starts_with("COUNT") => {
                    let add = match &k[5..] {
                        "" => 0,
                        n => n.parse().map_err(|_| format!("bad item {t}"))?,
                    };
                    Element::Count(add, v.map(change).transpose()?, 8)
                }
                _ => return Err(format!("item {t} is not supported")),
            });
        }
        Ok(out)
    }

    fn outfil(&self, ops: &[String]) -> Result<Outfil, String> {
        let mut o = Outfil {
            start: 1,
            ..Outfil::default()
        };
        let format = keyword(ops, "FORMAT").and_then(Fmt::parse);
        for op in ops {
            let (k, v) = match op.split_once('=') {
                Some((k, v)) => (k.trim().to_ascii_uppercase(), v.trim()),
                None => (op.trim().to_ascii_uppercase(), ""),
            };
            let number = || {
                strip_parens(v)
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("bad {op}"))
            };
            match k.as_str() {
                "FNAMES" => o.dds.extend(
                    split_top(strip_parens(v))
                        .iter()
                        .map(|d| d.trim().to_ascii_uppercase()),
                ),
                "FILES" => o.dds.extend(
                    split_top(strip_parens(v))
                        .iter()
                        .map(|d| format!("SORTOF{:0>2}", d.trim())),
                ),
                "INCLUDE" | "OMIT" => {
                    o.include = Some((k == "INCLUDE", self.cond(v, format)?));
                }
                "OUTREC" | "BUILD" => o.build = Some(self.items(v)?),
                "SAVE" => o.save = true,
                "STARTREC" => o.start = number()?,
                "ENDREC" => o.end = Some(number()?),
                "SPLIT" => o.split_by = Some(1),
                "SPLITBY" => o.split_by = Some(number()?),
                "LINES" => o.report.lines = Some(number()?),
                "HEADER1" => o.report.header1 = Some(self.elements(v)?),
                "HEADER2" => o.report.header2 = Some(self.elements(v)?),
                "TRAILER1" => o.report.trailer1 = Some(self.elements(v)?),
                "TRAILER2" => o.report.trailer2 = Some(self.elements(v)?),
                "REMOVECC" => o.report.remove_cc = true,
                "FORMAT" | "" => {}
                _ => return Err(format!("OUTFIL {k} is not supported")),
            }
        }
        if o.dds.is_empty() {
            o.dds.push("SORTOUT".into());
        }
        if o.save && o.include.is_some() {
            return Err("SAVE with INCLUDE or OMIT".into());
        }
        if o.split_by.is_some() && o.report.is_used() {
            return Err("SPLIT with a report".into());
        }
        Ok(o)
    }
}

/// Joins continued control statements (a line ending with a comma) and
/// removes comment lines.
fn statements(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for l in lines {
        let l: String = l.chars().take(71).collect();
        if l.starts_with('*') || l.trim().is_empty() {
            continue;
        }
        let t = l.trim();
        // operands end at the first blank outside quotes
        let mut field = String::new();
        let mut quoted = false;
        let mut seen_op = !cur.is_empty();
        let mut started = false;
        for c in t.chars() {
            if c == '\'' {
                quoted = !quoted;
            }
            if c == ' ' && !quoted {
                if !seen_op {
                    seen_op = true;
                    field.push(' ');
                    continue;
                }
                if started {
                    break;
                }
                continue;
            }
            if seen_op {
                started = true;
            }
            field.push(c);
        }
        cur.push_str(&field);
        if !cur.ends_with(',') {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn symnames(lines: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for l in lines {
        if l.starts_with('*') {
            continue;
        }
        let t = l.trim_start();
        // the definition ends at the first blank outside quotes
        let mut def = String::new();
        let mut quoted = false;
        for c in t.chars() {
            if c == '\'' {
                quoted = !quoted;
            }
            if c == ' ' && !quoted {
                break;
            }
            def.push(c);
        }
        if let Some((name, value)) = def.split_once(',') {
            out.insert(name.to_string(), value.to_string());
        }
    }
    out
}

fn parse_control(stmts: &[String], symbols: HashMap<String, String>) -> Result<Control, String> {
    let p = Parser { symbols };
    let mut c = Control::default();
    for s in stmts {
        let (op, rest) = s.split_once(' ').unwrap_or((s.as_str(), ""));
        let ops = split_top(rest);
        let format = keyword(&ops, "FORMAT").and_then(Fmt::parse);
        match op.to_ascii_uppercase().as_str() {
            "SORT" | "MERGE" => {
                c.stated = true;
                let f = keyword(&ops, "FIELDS").ok_or("FIELDS expected")?;
                if strip_parens(f).eq_ignore_ascii_case("COPY") {
                    c.copy = true;
                } else {
                    c.keys = p.fields(f, format)?;
                }
            }
            "INCLUDE" | "OMIT" => {
                let cond = keyword(&ops, "COND").ok_or("COND expected")?;
                c.include = Some((op.eq_ignore_ascii_case("INCLUDE"), p.cond(cond, format)?));
            }
            "OUTREC" | "INREC" => {
                let f = keyword(&ops, "FIELDS")
                    .or_else(|| keyword(&ops, "BUILD"))
                    .ok_or("FIELDS or BUILD expected")?;
                let items = p.items(f)?;
                if op.eq_ignore_ascii_case("INREC") {
                    c.inrec = Some(items);
                } else {
                    c.outrec = Some(items);
                }
            }
            "SUM" => {
                let f = keyword(&ops, "FIELDS").ok_or("FIELDS expected")?;
                c.sum = Some(if strip_parens(f).eq_ignore_ascii_case("NONE") {
                    Vec::new()
                } else {
                    p.sums(f, format)?
                });
            }
            "OPTION" => {
                if ops.iter().any(|o| o.trim().eq_ignore_ascii_case("COPY")) {
                    c.copy = true;
                    c.stated = true;
                }
            }
            "OUTFIL" => c.outfil.push(p.outfil(&ops)?),
            "END" | "RECORD" => {}
            other => return Err(format!("statement {other} not supported")),
        }
    }
    if c.sum.is_some() && (c.copy || c.keys.is_empty()) {
        return Err("SUM needs SORT or MERGE fields".into());
    }
    Ok(c)
}

/// The error of an invalid digit or sign: a data exception.
const DATA_EXCEPTION: &str = "S0C7";

fn number(f: &Field, r: &[u8]) -> Result<i128, Outcome> {
    if f.valid(r) {
        Ok(f.number(r))
    } else {
        Err(Outcome::Abend(DATA_EXCEPTION.into()))
    }
}

/// Builds a record. `variable`: records start with an RDW, which the
/// items must begin with (`1,4,...`); it gets the new length.
fn reformat(items: &[Item], r: &[u8], variable: bool) -> Result<Vec<u8>, Outcome> {
    let mut out = Vec::new();
    for it in items {
        match it {
            Item::Column(c) => {
                if out.len() < c - 1 {
                    out.resize(c - 1, ebcdic::SPACE);
                }
            }
            Item::Copy(p, l) => out.extend(slice(r, *p, *l, ebcdic::SPACE)),
            Item::Rest(p) => out.extend(r.iter().skip(p - 1)),
            Item::Const(b) => out.extend(b),
            Item::Number(f, c) => out.extend(c.apply(number(f, r)?, f.digits())),
        }
    }
    if variable {
        set_rdw(&mut out);
    }
    Ok(out)
}

fn set_rdw(r: &mut [u8]) {
    let n = r.len() as u16;
    r[..2].copy_from_slice(&n.to_be_bytes());
    r[2..4].fill(0);
}

/// Records with their attributes on the way through DFSORT.
#[derive(Debug, Clone, Default)]
struct Records {
    /// Each record starts with an RDW.
    variable: bool,
    recs: Vec<Vec<u8>>,
}

impl Records {
    fn reformat(&mut self, items: &Option<Vec<Item>>) -> Result<(), Outcome> {
        if let Some(items) = items {
            self.recs = self
                .recs
                .iter()
                .map(|r| reformat(items, r, self.variable))
                .collect::<Result<_, _>>()?;
        }
        Ok(())
    }
}

/// Whether the items of a variable-length record start with its RDW.
fn keeps_rdw(items: &Option<Vec<Item>>) -> bool {
    match items.as_deref() {
        None => true,
        Some([Item::Column(1), rest @ ..]) => starts_with_rdw(rest),
        Some(items) => starts_with_rdw(items),
    }
}

fn starts_with_rdw(items: &[Item]) -> bool {
    match items.first() {
        Some(Item::Copy(1, l)) => *l >= 4,
        Some(Item::Rest(1)) => true,
        _ => false,
    }
}

/// Adds the summary fields of `b` to `a`. Fails without a change when a
/// field overflows: the pair is then left unsummed.
fn add(fields: &[Field], a: &mut [u8], b: &[u8]) -> Result<bool, Outcome> {
    let mut sums = Vec::new();
    for f in fields {
        match f.encode(number(f, a)? + number(f, b)?) {
            Some(s) => sums.push(s),
            None => return Ok(false),
        }
    }
    for (f, s) in fields.iter().zip(sums) {
        let at = f.pos - 1;
        let n = f.len.min(a.len().saturating_sub(at));
        a[at..at + n].copy_from_slice(&s[..n]);
    }
    Ok(true)
}

/// The main task: INCLUDE, INREC, sort, SUM, OUTREC. Returns whether a
/// summary field overflowed.
fn sort_records(c: &Control, r: &mut Records) -> Result<bool, Outcome> {
    let mut overflow = false;
    if let Some((include, cond)) = &c.include {
        r.recs.retain(|r| cond.eval(r) == *include);
    }
    r.reformat(&c.inrec)?;
    if !c.copy {
        let cmp = |a: &Vec<u8>, b: &Vec<u8>| {
            for (f, asc) in &c.keys {
                let o = f.cmp(a, b);
                if o != Ordering::Equal {
                    return if *asc { o } else { o.reverse() };
                }
            }
            Ordering::Equal
        };
        r.recs.sort_by(cmp);
        if let Some(sum) = &c.sum {
            let mut out: Vec<Vec<u8>> = Vec::new();
            for x in std::mem::take(&mut r.recs) {
                if let Some(last) = out.last_mut()
                    && cmp(last, &x) == Ordering::Equal
                {
                    if add(sum, last, &x)? {
                        continue;
                    }
                    overflow = true;
                }
                out.push(x);
            }
            r.recs = out;
        }
    }
    r.reformat(&c.outrec)?;
    Ok(overflow)
}

/// Year, month, day, hour, minute, second of the job's clock.
fn now() -> [i64; 6] {
    let secs = zeus_cobol::clock::now().as_secs() as i64;
    let z = secs.div_euclid(86400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let s = secs.rem_euclid(86400);
    [
        yoe + era * 400 + i64::from(month <= 2),
        month,
        doy - (153 * mp + 2) / 5 + 1,
        s / 3600,
        s / 60 % 60,
        s % 60,
    ]
}

/// The lines of a header or trailer about `scope`.
fn lines(items: &[Element], scope: &[Vec<u8>], page: i128) -> Result<Vec<Vec<u8>>, Outcome> {
    let mut done = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let suppressed = |v: i128, n: usize| ebcdic::encode(&format!("{v:>n$}"));
    for it in items {
        match it {
            Element::Column(c) => {
                if cur.len() < c - 1 {
                    cur.resize(c - 1, ebcdic::SPACE);
                }
            }
            Element::Lines(n) => {
                for _ in 0..*n {
                    done.push(std::mem::take(&mut cur));
                }
            }
            Element::Const(b) => cur.extend(b),
            Element::Copy(p, l) => cur.extend(slice(
                scope.first().map_or(&[], |r| r),
                *p,
                *l,
                ebcdic::SPACE,
            )),
            Element::Page(Some(c)) => cur.extend(c.apply(page, 15)),
            Element::Page(None) => cur.extend(suppressed(page, 6)),
            Element::Count(add, Some(c), _) => cur.extend(c.apply(scope.len() as i128 + add, 15)),
            Element::Count(add, None, n) => cur.extend(suppressed(scope.len() as i128 + add, *n)),
            Element::Date => {
                let [y, m, d, ..] = now();
                cur.extend(ebcdic::encode(&format!("{m:02}/{d:02}/{:02}", y % 100)));
            }
            Element::Time => {
                let [.., h, m, s] = now();
                cur.extend(ebcdic::encode(&format!("{h:02}:{m:02}:{s:02}")));
            }
            Element::Stat(stat, f, c) => {
                let values = scope
                    .iter()
                    .map(|r| number(f, r))
                    .collect::<Result<Vec<_>, _>>()?;
                let total: i128 = values.iter().sum();
                let v = match stat {
                    Stat::Total => total,
                    Stat::Min => values.iter().copied().min().unwrap_or(0),
                    Stat::Max => values.iter().copied().max().unwrap_or(0),
                    Stat::Avg => total / values.len().max(1) as i128,
                };
                let digits = if *stat == Stat::Total {
                    f.total_digits()
                } else {
                    f.digits()
                };
                cur.extend(c.apply(v, digits));
            }
        }
    }
    done.push(cur);
    Ok(done)
}

/// Lays out a report: the report header and trailer on pages of their
/// own, the page header and trailer around the data of each page. The
/// first byte of a line is an ANSI carriage control character unless
/// REMOVECC is given.
fn report(r: &Report, input: &[Vec<u8>], data: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, Outcome> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let [blank, eject] = [ebcdic::SPACE, ebcdic::encode("1")[0]];
    let mut put = |text: Vec<Vec<u8>>, first: u8| {
        for (i, l) in text.into_iter().enumerate() {
            out.push((if i == 0 { first } else { blank }, l));
        }
    };
    let mut page = 1;
    if let Some(h) = &r.header1 {
        put(lines(h, input, page)?, eject);
        page += 1;
    }
    let height = |x: &Option<Vec<Element>>| match x {
        Some(x) => lines(x, input, 0).map(|l| l.len()),
        None => Ok(0),
    };
    let depth = r
        .lines
        .unwrap_or(60)
        .saturating_sub(height(&r.header2)? + height(&r.trailer2)?)
        .max(1);
    let mut at = 0;
    while at < data.len() || (at == 0 && (r.header2.is_some() || r.trailer2.is_some())) {
        let end = (at + depth).min(data.len());
        if let Some(h) = &r.header2 {
            put(lines(h, &input[at..end], page)?, eject);
        }
        put(data[at..end].to_vec(), blank);
        if let Some(t) = &r.trailer2 {
            put(lines(t, &input[at..end], page)?, blank);
        }
        page += 1;
        at = end.max(at + 1);
    }
    if let Some(t) = &r.trailer1 {
        put(lines(t, input, page)?, eject);
    }
    let width = out.iter().map(|(_, l)| l.len()).max().unwrap_or(0);
    Ok(out
        .into_iter()
        .map(|(cc, mut l)| {
            l.resize(width, blank);
            if !r.remove_cc {
                l.insert(0, cc);
            }
            l
        })
        .collect())
}

/// The records each OUTFIL statement selects (SAVE: those no other one
/// selected).
fn select(c: &Control, recs: &[Vec<u8>]) -> Vec<Vec<Vec<u8>>> {
    let mut taken = HashSet::new();
    let mut out: Vec<Vec<Vec<u8>>> = Vec::new();
    for o in &c.outfil {
        let mut mine = Vec::new();
        for (i, r) in recs.iter().enumerate().filter(|_| !o.save) {
            if i + 1 >= o.start
                && o.end.is_none_or(|e| i < e)
                && o.include.as_ref().is_none_or(|(inc, c)| c.eval(r) == *inc)
            {
                taken.insert(i);
                mine.push(r.clone());
            }
        }
        out.push(mine);
    }
    for (o, mine) in c.outfil.iter().zip(&mut out) {
        if o.save {
            *mine = recs
                .iter()
                .enumerate()
                .filter(|(i, _)| *i + 1 >= o.start && o.end.is_none_or(|e| *i < e))
                .filter(|(i, _)| !taken.contains(i))
                .map(|(_, r)| r.clone())
                .collect();
        }
    }
    out
}

/// Whether the records of a DD are variable-length ones that DFSORT sees
/// with their RDW (VSAM data sets are read as fixed-length records).
pub fn is_variable(ctx: &StepCtx, dd: &str) -> bool {
    let Some(d) = ctx.dd(dd) else { return false };
    match &d.kind {
        DdKind::Dataset { dsn, .. } => {
            matches!(
                ctx.env.catalog.base_of(dsn).map(|e| &e.kind),
                Some(EntryKind::Sequential { .. } | EntryKind::Partitioned { .. })
            ) && d.format.or_else(|| ctx.env.catalog.record_format(dsn))
                == Some(RecordFormat::Variable)
        }
        _ => false,
    }
}

/// Reads a DD; the records of a variable-length data set get an RDW.
pub fn read_records(ctx: &StepCtx, dd: &str) -> Result<(bool, Vec<Vec<u8>>), String> {
    let mut recs = ctx.read(dd)?;
    let variable = is_variable(ctx, dd);
    if variable {
        for r in &mut recs {
            r.splice(0..0, [0; 4]);
            set_rdw(r);
        }
    }
    Ok((variable, recs))
}

/// Writes records to a DD, without their RDWs. `from`: the input whose
/// attributes a new data set gets; `report`: with carriage control.
pub fn write_records(
    ctx: &mut StepCtx,
    dd: &str,
    from: &str,
    variable: bool,
    recs: &[Vec<u8>],
    report: bool,
) -> Result<(), String> {
    let plain: Vec<Vec<u8>> = if variable {
        recs.iter().map(|r| r[4.min(r.len())..].to_vec()).collect()
    } else {
        recs.to_vec()
    };
    if report {
        let width = plain.iter().map(Vec::len).max().unwrap_or(1) as u32;
        ctx.open_with(dd, if variable { Recfm::Vba } else { Recfm::Fba }, width);
    } else {
        ctx.inherit_attributes(dd, from, &plain);
    }
    ctx.write(dd, &plain, WriteMode::Replace).map(|_| ())
}

/// The ddnames of a run; ICETOOL gives its own.
pub struct Names {
    /// SORTIN, or the inputs of a merge.
    pub inputs: Vec<String>,
    pub output: Option<String>,
    pub control: String,
    pub messages: String,
    /// ICETOOL COPY: OPTION COPY is in effect.
    pub copy: bool,
}

pub fn run(ctx: &mut StepCtx) -> ProgramResult {
    let inputs = if ctx.dd("SORTIN").is_some() {
        vec!["SORTIN".into()]
    } else {
        (1..100)
            .map(|n| format!("SORTIN{n:02}"))
            .filter(|n| ctx.dd(n).is_some())
            .collect()
    };
    let names = Names {
        inputs,
        output: Some("SORTOUT".into()),
        control: "SYSIN".into(),
        messages: "SYSOUT".into(),
        copy: false,
    };
    run_with(ctx, &names)
}

pub fn run_with(ctx: &mut StepCtx, names: &Names) -> ProgramResult {
    let mut out = ctx.sysout(&names.messages).map_err(Outcome::JclError)?;
    let lines = ctx.read_text(&names.control).unwrap_or_default();
    let syms = if ctx.dd("SYMNAMES").is_some() {
        symnames(&ctx.read_text("SYMNAMES").unwrap_or_default())
    } else {
        HashMap::new()
    };
    let stmts = statements(&lines);
    for s in &stmts {
        let _ = writeln!(out, " {s}");
    }
    let mut control = match parse_control(&stmts, syms) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(out, "ICE005A STATEMENT ERROR: {e}");
            return Ok(16);
        }
    };
    if names.copy && !control.stated {
        control.copy = true;
        control.stated = true;
    }
    if !control.stated {
        let _ = writeln!(out, "ICE010A NO SORT OR MERGE CONTROL STATEMENT");
        return Ok(16);
    }
    match process(ctx, names, &control, &mut out) {
        Ok(Ok(rc)) => Ok(rc),
        Ok(Err(e)) => {
            let _ = writeln!(out, "ICE083A {e}");
            Ok(16)
        }
        Err(o) => Err(o),
    }
}

/// The inner error is a message (return code 16).
fn process(
    ctx: &mut StepCtx,
    names: &Names,
    control: &Control,
    out: &mut std::fs::File,
) -> Result<Result<i32, String>, Outcome> {
    let mut r = Records::default();
    for i in &names.inputs {
        match read_records(ctx, i) {
            Ok((variable, recs)) => {
                r.variable = variable;
                r.recs.extend(recs);
            }
            Err(e) => return Ok(Err(e)),
        }
    }
    if r.variable {
        let builds = [&control.inrec, &control.outrec].into_iter();
        if !builds
            .chain(control.outfil.iter().map(|o| &o.build))
            .all(keeps_rdw)
        {
            return Ok(Err(
                "THE REFORMATTED VARIABLE-LENGTH RECORD MUST START WITH THE RDW (1,4)".into(),
            ));
        }
        if control.outfil.iter().any(|o| o.report.is_used()) {
            return Ok(Err(
                "REPORTS OF VARIABLE-LENGTH RECORDS ARE NOT SUPPORTED".into()
            ));
        }
    }
    let n_in = r.recs.len();
    if sort_records(control, &mut r)? {
        let _ = writeln!(out, "ICE152I OVERFLOW DURING SUMMATION - RC=0");
    }
    let first_in = names.inputs.first().cloned().unwrap_or_default();
    let sortout = names.output.as_deref();
    let _ = writeln!(out, "ICE054I RECORDS - IN: {n_in}, OUT: {}", r.recs.len());
    // SORTOUT is also written when OUTFIL statements name other data sets
    if let Some(o) = sortout
        && (control.outfil.is_empty() || ctx.dd(o).is_some())
        && !control.outfil.iter().any(|f| f.dds.iter().any(|d| d == o))
        && let Err(e) = write_records(ctx, o, &first_in, r.variable, &r.recs, false)
    {
        return Ok(Err(e));
    }
    for (o, input) in control.outfil.iter().zip(select(control, &r.recs)) {
        let mut data = Records {
            variable: r.variable,
            recs: input.clone(),
        };
        data.reformat(&o.build)?;
        let printed = o.report.is_used();
        if printed {
            data.recs = report(&o.report, &input, &data.recs)?;
        }
        for (k, dd) in o.dds.iter().enumerate() {
            // FILES=1: SORTOF1 or SORTOF01
            let short = dd.replace("SORTOF0", "SORTOF");
            let dd = if ctx.dd(dd).is_none() && ctx.dd(&short).is_some() {
                &short
            } else {
                dd
            };
            let part: Vec<Vec<u8>> = match o.split_by {
                Some(n) => data
                    .recs
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i / n % o.dds.len() == k)
                    .map(|(_, r)| r.clone())
                    .collect(),
                None => data.recs.clone(),
            };
            let cc = printed && !o.report.remove_cc;
            if let Err(e) = write_records(ctx, dd, &first_in, r.variable, &part, cc) {
                return Ok(Err(e));
            }
            let _ = writeln!(out, "ICE227I {dd} : RECORDS - OUT: {}", part.len());
        }
    }
    let _ = writeln!(out, "ICE052I END OF SORT/MERGE");
    Ok(Ok(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(s: &str) -> Vec<u8> {
        ebcdic::encode(s)
    }

    fn control(stmts: &[&str]) -> Control {
        let s: Vec<String> = stmts.iter().map(|s| s.to_string()).collect();
        parse_control(&statements(&s), HashMap::new()).unwrap()
    }

    fn sorted(c: &Control, recs: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let mut r = Records {
            variable: false,
            recs,
        };
        sort_records(c, &mut r).unwrap();
        r.recs
    }

    #[test]
    fn symbols_with_and_without_an_edit() {
        let p = Parser {
            symbols: symnames(&["BAL,3,4,ZD".to_string()]),
        };
        let items = p.items("(1,2,X,BAL,EDIT=(IIT.T),10:BAL)").unwrap();
        assert_eq!(
            reformat(&items, &rec("AB0123"), false).unwrap(),
            rec("AB  12.3 0123")
        );
    }

    #[test]
    fn symnames_include_sort_outrec() {
        let syms = symnames(&[
            "KEY,1,3,ZD".to_string(),
            "DT,5,4,CH".to_string(),
            "FROM,C'2022'                       //comment".to_string(),
        ]);
        let stmts = statements(&[
            " SORT FIELDS=(KEY,D)".to_string(),
            " INCLUDE COND=(DT,GE,FROM,AND,".to_string(),
            "         DT,LE,C'2023')".to_string(),
            "  OUTREC FIELDS=(1:5,4,X,1,3,10:C'!')".to_string(),
        ]);
        assert_eq!(stmts.len(), 3);
        let c = parse_control(&stmts, syms).unwrap();
        let out = sorted(
            &c,
            vec![
                rec("002 2022"),
                rec("010 2021"),
                rec("005 2023"),
                rec("001 2024"),
            ],
        );
        assert_eq!(out, vec![rec("2023 005 !"), rec("2022 002 !")]);
    }

    #[test]
    fn copy_and_sum() {
        let c = control(&[" SORT FIELDS=(1,1,CH,A)", " SUM FIELDS=NONE"]);
        assert_eq!(
            sorted(&c, vec![rec("B1"), rec("A1"), rec("A2")]),
            vec![rec("A1"), rec("B1")]
        );
        let c = control(&[" OPTION COPY"]);
        assert_eq!(
            sorted(&c, vec![rec("B"), rec("A")]),
            vec![rec("B"), rec("A")]
        );
        // an overflowing pair is left unsummed
        let c = control(&[" SORT FIELDS=(1,1,CH,A)", " SUM FIELDS=(2,2,ZD)"]);
        assert_eq!(
            sorted(&c, vec![rec("A10"), rec("B60"), rec("A25"), rec("B70")]),
            vec![rec("A35"), rec("B60"), rec("B70")]
        );
        let mut bad = Records {
            variable: false,
            recs: vec![rec("A10"), rec("A  ")],
        };
        assert!(matches!(sort_records(&c, &mut bad), Err(Outcome::Abend(a)) if a == "S0C7"));
    }

    #[test]
    fn and_binds_before_or() {
        let c = |s: &str| {
            Parser {
                symbols: HashMap::new(),
            }
            .cond(s, Some(Fmt::Ch))
            .unwrap()
        };
        let r = rec("AZ");
        let plain = "(1,1,EQ,C'A',OR,1,1,EQ,C'B',AND,2,1,EQ,C'Y')";
        assert!(c(plain).eval(&r));
        let nested = "((1,1,EQ,C'A',OR,1,1,EQ,C'B'),AND,2,1,EQ,C'Y')";
        assert!(!c(nested).eval(&r));
        assert!(c("ALL").eval(&r) && !c("NONE").eval(&r));
        // field with field of another length: padded with blanks
        assert!(c("(1,1,EQ,1,1)").eval(&r) && c("(1,2,NE,1,1)").eval(&r));
    }

    #[test]
    fn outfil_groups_and_save() {
        let c = control(&[
            " SORT FIELDS=COPY",
            " OUTFIL FNAMES=A,INCLUDE=(1,1,CH,EQ,C'A')",
            " OUTFIL FNAMES=R,SAVE",
            " OUTFIL FNAMES=H,ENDREC=1",
        ]);
        let recs = [rec("A1"), rec("B1"), rec("A2"), rec("C1")];
        let s = select(&c, &recs);
        assert_eq!(s[0], vec![rec("A1"), rec("A2")]);
        assert_eq!(s[1], vec![rec("B1"), rec("C1")]);
        assert_eq!(s[2], vec![rec("A1")]);
    }

    #[test]
    fn report_pages() {
        let c = control(&[
            " SORT FIELDS=COPY",
            " OUTFIL FNAMES=R,LINES=3,HEADER1=('START',/,'P',PAGE),",
            "  HEADER2=('N',10X,PAGE=(M11,LENGTH=2)),",
            "  TRAILER1=('T',COUNT,TOT=(1,2,ZD),AVG=(1,2,ZD,EDIT=(IT.T)))",
        ]);
        let recs = [rec("10"), rec("20"), rec("31")];
        let out = report(&c.outfil[0].report, &recs, &recs).unwrap();
        let text: Vec<String> = out
            .iter()
            .map(|l| ebcdic::decode(l).trim_end().to_string())
            .collect();
        assert_eq!(
            text,
            [
                "1START",
                " P     1",
                "1N          02",
                " 10",
                " 20",
                "1N          03",
                " 31",
                "1T       3             61  2.0",
            ]
        );
    }
}
