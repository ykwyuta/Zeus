//! ICETOOL: the operators of TOOLIN, run in order. COPY, SORT and MERGE
//! call the SORT utility with the control statements of `xxxxCNTL`;
//! COUNT, STATS, RANGE, UNIQUE and VERIFY answer with a message and a
//! return code; SELECT, SPLICE, SUBSET and RESIZE write data sets;
//! DISPLAY and OCCUR print. Rules: z/OS DFSORT Application Programming
//! Guide (SC23-6878), "Using ICETOOL". The layout of the messages and of
//! the printed lists is Zeus's own.

use std::cmp::Ordering;
use std::io::Write;

use zeus_cobol::ebcdic;
use zeus_ds::catalog::{Recfm, WriteMode};

use super::sort::{self, Names};
use super::sortfield::{Field, Fmt, slice};
use crate::job::{Outcome, ProgramResult, StepCtx};

type Record = Vec<u8>;

/// Error of an operator: its message (return code 12) or an abend.
enum Failure {
    Message(String),
    Abend(Outcome),
}

impl From<String> for Failure {
    fn from(s: String) -> Failure {
        Failure::Message(s)
    }
}

impl From<&str> for Failure {
    fn from(s: &str) -> Failure {
        Failure::Message(s.into())
    }
}

type Done = Result<i32, Failure>;

/// An operator statement: `NAME WORD KEY(value) ...`.
#[derive(Debug, Default)]
struct Statement {
    name: String,
    /// Operands: the keyword and what its parentheses hold.
    operands: Vec<(String, Option<String>)>,
}

impl Statement {
    fn parse(s: &str) -> Result<Statement, String> {
        let mut out = Statement::default();
        let c: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < c.len() {
            if c[i].is_whitespace() || c[i] == ',' {
                i += 1;
                continue;
            }
            let start = i;
            while i < c.len() && !c[i].is_whitespace() && c[i] != '(' {
                i += 1;
            }
            let word: String = c[start..i].iter().collect();
            let mut value = None;
            if c.get(i) == Some(&'(') {
                let from = i + 1;
                let (mut depth, mut quoted) = (0, false);
                loop {
                    match c.get(i) {
                        Some('\'') => quoted = !quoted,
                        Some('(') if !quoted => depth += 1,
                        Some(')') if !quoted => depth -= 1,
                        Some(_) => {}
                        None => return Err(format!("unbalanced parentheses after {word}")),
                    }
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                }
                value = Some(c[from..i - 1].iter().collect());
            }
            let word = word.to_ascii_uppercase();
            if out.name.is_empty() {
                out.name = word;
            } else {
                out.operands.push((word, value));
            }
        }
        Ok(out)
    }

    fn has(&self, key: &str) -> bool {
        self.operands.iter().any(|(k, _)| k == key)
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.operands
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.as_deref())
    }

    /// The values of a keyword that may be repeated, split at commas.
    fn lists(&self, key: &str) -> Vec<Vec<String>> {
        self.operands
            .iter()
            .filter(|(k, _)| k == key)
            .filter_map(|(_, v)| v.as_deref())
            .map(|v| {
                sort::split_top(v)
                    .iter()
                    .map(|x| x.trim().to_ascii_uppercase())
                    .collect()
            })
            .collect()
    }

    fn names(&self, key: &str) -> Vec<String> {
        self.lists(key).concat()
    }

    fn name(&self, key: &str) -> Result<String, String> {
        self.names(key)
            .into_iter()
            .next()
            .ok_or_else(|| format!("{} NEEDS {key}", self.name))
    }

    fn number(&self, key: &str) -> Result<Option<i128>, String> {
        self.value(key)
            .map(|v| {
                v.trim()
                    .parse()
                    .map_err(|_| format!("{key}({v}) IS NOT VALID"))
            })
            .transpose()
    }

    /// Fails for operands that are not in `known`, so that nothing the
    /// job asks for is silently ignored.
    fn only(&self, known: &[&str]) -> Result<(), String> {
        match self
            .operands
            .iter()
            .find(|(k, _)| !known.contains(&k.as_str()))
        {
            Some((k, _)) => Err(format!("{} {k} IS NOT SUPPORTED", self.name)),
            None => Ok(()),
        }
    }

    fn fields(&self) -> Result<Vec<Field>, String> {
        let out = self
            .lists("ON")
            .iter()
            .filter(|p| p.first().map(String::as_str) != Some("VALCNT"))
            .map(|p| field(p))
            .collect::<Result<Vec<_>, _>>()?;
        if out.is_empty() {
            return Err(format!("{} NEEDS ON", self.name));
        }
        Ok(out)
    }

    /// The criterion on a count: EMPTY, NOTEMPTY, HIGHER(x), ...
    fn criterion(&self, n: i128) -> Result<Option<bool>, String> {
        if self.has("EMPTY") {
            return Ok(Some(n == 0));
        }
        if self.has("NOTEMPTY") {
            return Ok(Some(n != 0));
        }
        for (key, holds) in [
            (
                "HIGHER",
                (|o| o == Ordering::Greater) as fn(Ordering) -> bool,
            ),
            ("LOWER", |o| o == Ordering::Less),
            ("EQUAL", |o| o == Ordering::Equal),
            ("NOTEQUAL", |o| o != Ordering::Equal),
        ] {
            if let Some(x) = self.number(key)? {
                return Ok(Some(holds(n.cmp(&x))));
            }
        }
        Ok(None)
    }
}

/// `p,m,f`.
fn field(p: &[String]) -> Result<Field, String> {
    let bad = || format!("ON({}) IS NOT VALID", p.join(","));
    let [pos, len, fmt] = p else {
        return Err(bad());
    };
    let number = |s: &String| s.parse::<usize>().ok().filter(|n| *n > 0);
    let f = Field {
        pos: number(pos).ok_or_else(bad)?,
        len: number(len).ok_or_else(bad)?,
        fmt: Fmt::parse(fmt).ok_or_else(bad)?,
    };
    if f.fmt == Fmt::Fi && f.len > 8 {
        return Err(bad());
    }
    Ok(f)
}

/// Joins the statements of TOOLIN: a trailing `-` continues, `*` in
/// column 1 is a comment.
fn statements(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for l in lines {
        let l: String = l.chars().take(72).collect();
        let t = l.trim();
        if l.starts_with('*') || t.is_empty() {
            continue;
        }
        if let Some(t) = t.strip_suffix('-') {
            cur.push_str(t);
            cur.push(' ');
            continue;
        }
        cur.push_str(t);
        out.push(std::mem::take(&mut cur));
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn compare(fields: &[Field], a: &[u8], b: &[u8]) -> Ordering {
    fields
        .iter()
        .map(|f| f.cmp(a, b))
        .find(|o| *o != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

/// The records in key order (equal ones in input order), grouped.
fn groups(mut recs: Vec<Record>, fields: &[Field]) -> Vec<Vec<Record>> {
    recs.sort_by(|a, b| compare(fields, a, b));
    let mut out: Vec<Vec<Record>> = Vec::new();
    for r in recs {
        match out.last_mut() {
            Some(g) if compare(fields, &g[0], &r) == Ordering::Equal => g.push(r),
            _ => out.push(vec![r]),
        }
    }
    out
}

/// SELECT: the records that meet the criterion, and the others.
fn choose(s: &Statement, groups: Vec<Vec<Record>>) -> Result<(Vec<Record>, Vec<Record>), String> {
    let first = |key: &str| -> Result<Option<usize>, String> {
        Ok(match s.number(key)? {
            Some(n) => Some(n.max(0) as usize),
            None => s.has(key).then_some(1),
        })
    };
    let (head, head_dup) = (first("FIRST")?, first("FIRSTDUP")?);
    let (mut yes, mut no) = (Vec::new(), Vec::new());
    for g in groups {
        let n = g.len();
        let keep: Box<dyn Fn(usize) -> bool> = if let Some(u) = head {
            Box::new(move |i| i < u)
        } else if let Some(w) = head_dup {
            Box::new(move |i| n > 1 && i < w)
        } else if s.has("LAST") {
            Box::new(move |i| i + 1 == n)
        } else if s.has("LASTDUP") {
            Box::new(move |i| n > 1 && i + 1 == n)
        } else if s.has("ALLDUPS") {
            Box::new(move |_| n > 1)
        } else if s.has("NODUPS") {
            Box::new(move |_| n == 1)
        } else {
            let all = s.criterion(n as i128)?.ok_or("SELECT NEEDS A CRITERION")?;
            Box::new(move |_| all)
        };
        for (i, r) in g.into_iter().enumerate() {
            if keep(i) { &mut yes } else { &mut no }.push(r);
        }
    }
    Ok((yes, no))
}

/// SPLICE: the first record of a group is the base, over which the WITH
/// fields of its duplicates are laid.
fn splice(s: &Statement, groups: Vec<Vec<Record>>) -> Result<Vec<Record>, String> {
    let with = s
        .lists("WITH")
        .iter()
        .map(|p| match p.as_slice() {
            [p, m] => match (p.parse::<usize>(), m.parse::<usize>()) {
                (Ok(p), Ok(m)) if p > 0 => Ok((p, m)),
                _ => Err(format!("WITH({p},{m}) IS NOT VALID")),
            },
            _ => Err(format!("WITH({}) IS NOT VALID", p.join(","))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if with.is_empty() {
        return Err("SPLICE NEEDS WITH".into());
    }
    let lay = |base: &mut Record, over: &[u8], (p, m): (usize, usize)| {
        let bytes = slice(over, p, m, ebcdic::SPACE);
        for (at, b) in (p - 1..).zip(bytes) {
            if let Some(x) = base.get_mut(at) {
                *x = b;
            }
        }
    };
    let mut out = Vec::new();
    for g in groups {
        let [base, dups @ ..] = g.as_slice() else {
            continue;
        };
        let Some(last) = dups.last() else {
            if s.has("KEEPNODUPS") {
                out.push(base.clone());
            }
            continue;
        };
        if s.has("KEEPBASE") {
            out.push(base.clone());
        }
        let mut made = base.clone();
        if s.has("WITHALL") {
            for d in dups {
                let mut made = base.clone();
                with.iter().for_each(|w| lay(&mut made, d, *w));
                out.push(made);
            }
            continue;
        } else if s.has("WITHANY") {
            // the fields that are not blank, the last one wins
            for d in dups {
                for &(p, m) in &with {
                    if slice(d, p, m, ebcdic::SPACE)
                        .iter()
                        .any(|b| *b != ebcdic::SPACE)
                    {
                        lay(&mut made, d, (p, m));
                    }
                }
            }
        } else if s.has("WITHEACH") {
            // the nth field from the nth duplicate
            for (d, w) in dups.iter().zip(&with) {
                lay(&mut made, d, *w);
            }
        } else {
            with.iter().for_each(|w| lay(&mut made, last, *w));
        }
        out.push(made);
    }
    Ok(out)
}

/// SUBSET: whether each of `n` records meets the criteria.
fn subset(s: &Statement, n: usize) -> Result<Vec<bool>, String> {
    let mut ranges = Vec::new();
    for (k, v) in &s.operands {
        let count = || match v {
            Some(v) => v
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("{k}({v}) IS NOT VALID")),
            None => Ok(1),
        };
        match k.as_str() {
            "HEADER" | "FIRST" => ranges.push((1, count()?)),
            "TRAILER" | "LAST" => ranges.push(((n + 1).saturating_sub(count()?), n)),
            "RRN" => {
                let v = v.as_deref().unwrap_or("");
                let ends: Vec<Option<usize>> = v
                    .split(',')
                    .map(|x| match x.trim() {
                        "*" => Some(usize::MAX),
                        x => x.parse().ok(),
                    })
                    .collect();
                ranges.push(match ends[..] {
                    [Some(q)] => (q, q),
                    [Some(q), Some(r)] => (q.min(r), q.max(r)),
                    _ => return Err(format!("RRN({v}) IS NOT VALID")),
                });
            }
            _ => {}
        }
    }
    if ranges.is_empty() {
        return Ok(vec![true; n]);
    }
    Ok((1..=n)
        .map(|i| ranges.iter().any(|(a, b)| (*a..=*b).contains(&i)))
        .collect())
}

/// RESIZE: whole records are combined into, or records broken up into,
/// records of `to` bytes.
fn resize(recs: &[Record], to: usize) -> Vec<Record> {
    let from = recs.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let mut out: Vec<Record> = if from <= to {
        recs.chunks(to / from).map(|c| c.concat()).collect()
    } else {
        recs.iter()
            .flat_map(|r| r.chunks(to).map(<[u8]>::to_vec))
            .collect()
    };
    out.iter_mut().for_each(|r| r.resize(to, ebcdic::SPACE));
    out
}

/// The value of a field in a printed list.
fn shown(f: &Field, r: &[u8]) -> String {
    match f.fmt {
        Fmt::Ch => ebcdic::decode(&f.bytes(r)),
        _ if !f.valid(r) => "*".repeat(f.digits()),
        _ => format!("{:>w$}", f.number(r), w = f.digits() + 1),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Stop,
    Continue,
    Scan,
}

struct Icetool<'a, 'b> {
    ctx: &'a mut StepCtx<'b>,
    messages: std::fs::File,
}

impl Icetool<'_, '_> {
    fn msg(&mut self, s: &str) {
        let _ = writeln!(self.messages, "{s}");
    }

    fn input(&self, s: &Statement) -> Result<(String, bool, Vec<Record>), String> {
        let dd = s.name("FROM")?;
        let (variable, recs) = sort::read_records(self.ctx, &dd)?;
        Ok((dd, variable, recs))
    }

    fn output(
        &mut self,
        s: &Statement,
        key: &str,
        from: &str,
        variable: bool,
        recs: &[Record],
    ) -> Result<(), String> {
        for dd in s.names(key) {
            sort::write_records(self.ctx, &dd, from, variable, recs, false)?;
            self.msg(&format!("ICE606I {dd} RECORDS WRITTEN: {}", recs.len()));
        }
        Ok(())
    }

    /// Adds the lines of a printed list to a DD.
    fn list(&mut self, s: &Statement, lines: Vec<String>) -> Result<(), String> {
        let dd = s.name("LIST")?;
        let mut all = Vec::new();
        if let Some(t) = s.value("TITLE") {
            all.push(t.trim().trim_matches('\'').replace("''", "'"));
        }
        all.extend(lines);
        let recs: Vec<Record> = all.iter().map(|l| ebcdic::encode(l)).collect();
        let width = recs.iter().map(Vec::len).max().unwrap_or(1).max(1) as u32;
        self.ctx.open_with(&dd, Recfm::Fb, width);
        self.ctx.write(&dd, &recs, WriteMode::Replace).map(|_| ())
    }

    /// COPY, SORT and MERGE.
    fn transfer(&mut self, s: &Statement) -> Done {
        s.only(&["FROM", "TO", "USING", "VSAMTYPE", "SERIAL"])?;
        let inputs = s.names("FROM");
        let to = s.names("TO");
        let using = s.names("USING").into_iter().next();
        if inputs.is_empty() || (to.is_empty() && using.is_none()) {
            return Err(format!("{} NEEDS FROM AND TO OR USING", s.name).into());
        }
        if s.name != "COPY" && using.is_none() {
            return Err(format!("{} NEEDS USING", s.name).into());
        }
        let from = inputs[0].clone();
        match using {
            Some(u) => {
                let names = Names {
                    inputs,
                    output: to.first().cloned(),
                    control: format!("{u}CNTL"),
                    messages: "DFSMSG".into(),
                    copy: s.name == "COPY",
                };
                if self.ctx.dd(&names.control).is_none() {
                    return Err(format!("DD {} MISSING", names.control).into());
                }
                let rc = sort::run_with(self.ctx, &names).map_err(Failure::Abend)?;
                if rc >= 8 {
                    self.msg(&format!("ICE606A DFSORT RETURN CODE {rc}, SEE DFSMSG"));
                    return Ok(rc);
                }
                if let [first, rest @ ..] = &to[..] {
                    if rest.is_empty() {
                        return Ok(rc);
                    }
                    let (v, recs) = sort::read_records(self.ctx, first)?;
                    for dd in rest {
                        sort::write_records(self.ctx, dd, first, v, &recs, false)?;
                    }
                }
                Ok(rc)
            }
            None => {
                let (v, recs) = sort::read_records(self.ctx, &from)?;
                self.output(s, "TO", &from, v, &recs)?;
                Ok(0)
            }
        }
    }

    /// COUNT: the return code is set when the criterion is met.
    fn count(&mut self, s: &Statement) -> Done {
        s.only(&[
            "FROM", "EMPTY", "NOTEMPTY", "HIGHER", "LOWER", "EQUAL", "NOTEQUAL", "RC4", "RC8",
            "RC12", "SUB", "ADD", "VSAMTYPE",
        ])?;
        let (_, _, recs) = self.input(s)?;
        let n = (recs.len() as i128 - s.number("SUB")?.unwrap_or(0)).max(0)
            + s.number("ADD")?.unwrap_or(0);
        self.msg(&format!("ICE628I RECORD COUNT: {n:015}"));
        Ok(match s.criterion(n)? {
            Some(true) if s.has("RC4") => 4,
            Some(true) if s.has("RC8") => 8,
            Some(true) => 12,
            _ => 0,
        })
    }

    fn stats(&mut self, s: &Statement) -> Done {
        s.only(&["FROM", "ON", "VSAMTYPE"])?;
        let fields = s.fields()?;
        let (_, _, recs) = self.input(s)?;
        for f in &fields {
            let v = numbers(f, &recs)?;
            let total: i128 = v.iter().sum();
            self.msg(&format!(
                "ICE607I ({},{}) MINIMUM: {}, MAXIMUM: {}",
                f.pos,
                f.len,
                v.iter().min().unwrap_or(&0),
                v.iter().max().unwrap_or(&0)
            ));
            self.msg(&format!(
                "ICE608I ({},{}) AVERAGE: {}, TOTAL: {total}",
                f.pos,
                f.len,
                total / v.len().max(1) as i128
            ));
        }
        Ok(0)
    }

    fn range(&mut self, s: &Statement) -> Done {
        s.only(&[
            "FROM", "ON", "HIGHER", "LOWER", "EQUAL", "NOTEQUAL", "VSAMTYPE",
        ])?;
        let fields = s.fields()?;
        let (_, _, recs) = self.input(s)?;
        let (higher, lower) = (s.number("HIGHER")?, s.number("LOWER")?);
        let (equal, other) = (s.number("EQUAL")?, s.number("NOTEQUAL")?);
        if [higher, lower, equal, other].iter().all(Option::is_none) {
            return Err("RANGE NEEDS HIGHER, LOWER, EQUAL OR NOTEQUAL".into());
        }
        let n = numbers(&fields[0], &recs)?
            .iter()
            .filter(|v| {
                higher.is_none_or(|x| **v > x)
                    && lower.is_none_or(|x| **v < x)
                    && equal.is_none_or(|x| **v == x)
                    && other.is_none_or(|x| **v != x)
            })
            .count();
        self.msg(&format!("ICE610I NUMBER OF VALUES IN RANGE: {n:015}"));
        Ok(0)
    }

    fn unique(&mut self, s: &Statement) -> Done {
        s.only(&["FROM", "ON", "VSAMTYPE"])?;
        let fields = s.fields()?;
        let (_, _, recs) = self.input(s)?;
        let n = groups(recs, &fields).len();
        self.msg(&format!("ICE609I NUMBER OF UNIQUE VALUES: {n:015}"));
        Ok(0)
    }

    fn verify(&mut self, s: &Statement) -> Done {
        s.only(&["FROM", "ON", "NOSIGN", "LIMIT", "VSAMTYPE"])?;
        let fields = s.fields()?;
        if fields.iter().any(|f| !matches!(f.fmt, Fmt::Zd | Fmt::Pd)) {
            return Err("VERIFY NEEDS ZD OR PD FIELDS".into());
        }
        let (_, _, recs) = self.input(s)?;
        let limit = s.number("LIMIT")?.unwrap_or(200).max(1);
        let signs = !s.has("NOSIGN");
        let mut bad = 0;
        for (i, r) in recs.iter().enumerate() {
            for f in fields
                .iter()
                .filter(|f| !(f.valid_digits(r) && (!signs || f.valid(r))))
            {
                let hex: String = f.bytes(r).iter().map(|b| format!("{b:02X}")).collect();
                self.msg(&format!(
                    "ICE618A INVALID ({},{}) VALUE - RECORD: {:015}, HEX VALUE: {hex}",
                    f.pos,
                    f.len,
                    i + 1
                ));
                bad += 1;
                if bad >= limit {
                    return Ok(12);
                }
            }
        }
        Ok(if bad > 0 { 12 } else { 0 })
    }

    fn display(&mut self, s: &Statement) -> Done {
        s.only(&["FROM", "LIST", "ON", "TITLE", "BLANK", "VSAMTYPE"])?;
        let fields = s.fields()?;
        let (_, _, recs) = self.input(s)?;
        let lines = recs
            .iter()
            .map(|r| {
                let c: Vec<String> = fields.iter().map(|f| shown(f, r)).collect();
                c.join("  ")
            })
            .collect();
        self.list(s, lines)?;
        Ok(0)
    }

    fn occur(&mut self, s: &Statement) -> Done {
        s.only(&[
            "FROM", "LIST", "ON", "TITLE", "BLANK", "ALLDUPS", "NODUPS", "HIGHER", "LOWER",
            "EQUAL", "VSAMTYPE",
        ])?;
        let fields = s.fields()?;
        let counted = s.lists("ON").iter().any(|p| p == &["VALCNT"]);
        let (_, _, recs) = self.input(s)?;
        let mut lines = Vec::new();
        for g in groups(recs, &fields) {
            let keep = match s.criterion(g.len() as i128)? {
                Some(k) => k,
                None if s.has("ALLDUPS") => g.len() > 1,
                None if s.has("NODUPS") => g.len() == 1,
                None => true,
            };
            if keep {
                let mut c: Vec<String> = fields.iter().map(|f| shown(f, &g[0])).collect();
                if counted {
                    c.push(format!("{:>15}", g.len()));
                }
                lines.push(c.join("  "));
            }
        }
        self.list(s, lines)?;
        Ok(0)
    }

    fn select(&mut self, s: &Statement) -> Done {
        s.only(&[
            "FROM", "TO", "DISCARD", "ON", "ALLDUPS", "NODUPS", "HIGHER", "LOWER", "EQUAL",
            "FIRST", "LAST", "FIRSTDUP", "LASTDUP", "VSAMTYPE",
        ])?;
        if !s.has("TO") && !s.has("DISCARD") {
            return Err("SELECT NEEDS TO OR DISCARD".into());
        }
        let fields = s.fields()?;
        let (from, v, recs) = self.input(s)?;
        let (yes, no) = choose(s, groups(recs, &fields))?;
        self.output(s, "TO", &from, v, &yes)?;
        self.output(s, "DISCARD", &from, v, &no)?;
        Ok(0)
    }

    fn splice(&mut self, s: &Statement) -> Done {
        s.only(&[
            "FROM",
            "TO",
            "ON",
            "WITH",
            "WITHALL",
            "WITHANY",
            "WITHEACH",
            "KEEPNODUPS",
            "KEEPBASE",
            "VSAMTYPE",
        ])?;
        s.name("TO")?;
        let fields = s.fields()?;
        let (from, v, recs) = self.input(s)?;
        let out = splice(s, groups(recs, &fields))?;
        self.output(s, "TO", &from, v, &out)?;
        Ok(0)
    }

    fn subset(&mut self, s: &Statement) -> Done {
        s.only(&[
            "FROM", "TO", "DISCARD", "KEEP", "REMOVE", "INPUT", "OUTPUT", "HEADER", "TRAILER",
            "FIRST", "LAST", "RRN", "VSAMTYPE",
        ])?;
        if !s.has("TO") && !s.has("DISCARD") {
            return Err("SUBSET NEEDS TO OR DISCARD".into());
        }
        let (from, v, recs) = self.input(s)?;
        let met = subset(s, recs.len())?;
        let keep = !s.has("REMOVE");
        let (mut yes, mut no) = (Vec::new(), Vec::new());
        for (r, m) in recs.into_iter().zip(met) {
            if m == keep { &mut yes } else { &mut no }.push(r);
        }
        self.output(s, "TO", &from, v, &yes)?;
        self.output(s, "DISCARD", &from, v, &no)?;
        Ok(0)
    }

    fn resize(&mut self, s: &Statement) -> Done {
        s.only(&["FROM", "TO", "TOLEN"])?;
        s.name("TO")?;
        let to = s
            .number("TOLEN")?
            .filter(|n| (1..=32760).contains(n))
            .ok_or("RESIZE NEEDS TOLEN")? as usize;
        let (from, v, recs) = self.input(s)?;
        if v {
            return Err("RESIZE NEEDS A FIXED LENGTH DATA SET".into());
        }
        self.output(s, "TO", &from, v, &resize(&recs, to))?;
        Ok(0)
    }

    fn operator(&mut self, s: &Statement) -> Done {
        match s.name.as_str() {
            "COPY" | "SORT" | "MERGE" => self.transfer(s),
            "COUNT" => self.count(s),
            "DISPLAY" => self.display(s),
            "OCCUR" | "OCCURS" => self.occur(s),
            "SELECT" => self.select(s),
            "SPLICE" => self.splice(s),
            "SUBSET" => self.subset(s),
            "RESIZE" => self.resize(s),
            "STATS" => self.stats(s),
            "RANGE" => self.range(s),
            "UNIQUE" => self.unique(s),
            "VERIFY" => self.verify(s),
            other => Err(format!("OPERATOR {other} IS NOT SUPPORTED").into()),
        }
    }
}

/// The values of a field; a data exception for an invalid one.
fn numbers(f: &Field, recs: &[Record]) -> Result<Vec<i128>, Failure> {
    recs.iter()
        .map(|r| {
            if f.valid(r) {
                Ok(f.number(r))
            } else {
                Err("INVALID DECIMAL VALUE".into())
            }
        })
        .collect()
}

pub fn run(ctx: &mut StepCtx) -> ProgramResult {
    let messages = ctx.sysout("TOOLMSG").map_err(Outcome::JclError)?;
    let lines = ctx.read_text("TOOLIN").map_err(Outcome::JclError)?;
    let mut t = Icetool { ctx, messages };
    let mut mode = Mode::Stop;
    let mut highest = 0;
    for text in statements(&lines) {
        t.msg(&format!("  {text}"));
        let parsed = Statement::parse(&text);
        let done = match &parsed {
            Ok(s) if s.name == "MODE" => {
                mode = match s.operands.first().map(|(k, _)| k.as_str()) {
                    Some("STOP") => Mode::Stop,
                    Some("CONTINUE") => Mode::Continue,
                    Some("SCAN") => Mode::Scan,
                    _ => {
                        t.msg("ICE600A MODE IS NOT VALID");
                        highest = highest.max(12);
                        mode
                    }
                };
                continue;
            }
            Ok(_) if mode == Mode::Scan => {
                t.msg("ICE634I SCAN MODE: OPERATOR NOT RUN");
                continue;
            }
            Ok(s) => t.operator(s),
            Err(e) => Err(e.as_str().into()),
        };
        let rc = match done {
            Ok(rc) => rc,
            Err(Failure::Message(e)) => {
                t.msg(&format!("ICE600A {e}"));
                12
            }
            Err(Failure::Abend(o)) => return Err(o),
        };
        t.msg(&format!("ICE602I OPERATION RETURN CODE: {rc:02}"));
        highest = highest.max(rc);
        // a failed operator stops the following ones up to the next MODE
        if rc >= 8 && mode == Mode::Stop {
            mode = Mode::Scan;
        }
    }
    t.msg(&format!(
        "ICE601I DFSORT ICETOOL UTILITY RUN ENDED - RETURN CODE: {highest:02}"
    ));
    Ok(highest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recs(r: &[&str]) -> Vec<Record> {
        r.iter().map(|r| ebcdic::encode(r)).collect()
    }

    fn text(r: &[Record]) -> Vec<String> {
        r.iter().map(|r| ebcdic::decode(r)).collect()
    }

    fn chosen(how: &str) -> (Vec<String>, Vec<String>) {
        let s = Statement::parse(&format!("SELECT ON(1,1,CH) {how}")).unwrap();
        let g = groups(recs(&["B1", "A1", "B2", "C1", "B3"]), &s.fields().unwrap());
        let (y, n) = choose(&s, g).unwrap();
        (text(&y), text(&n))
    }

    #[test]
    fn select_criteria() {
        assert_eq!(chosen("FIRST").0, ["A1", "B1", "C1"]);
        assert_eq!(chosen("FIRST(2)").0, ["A1", "B1", "B2", "C1"]);
        assert_eq!(chosen("FIRSTDUP").0, ["B1"]);
        assert_eq!(chosen("LASTDUP").0, ["B3"]);
        assert_eq!(chosen("LAST").1, ["B1", "B2"]);
        assert_eq!(chosen("ALLDUPS").0, ["B1", "B2", "B3"]);
        assert_eq!(chosen("NODUPS").1, ["B1", "B2", "B3"]);
        assert_eq!(chosen("LOWER(2)").0, ["A1", "C1"]);
    }

    #[test]
    fn splice_forms() {
        let run = |how: &str| {
            let s =
                Statement::parse(&format!("SPLICE ON(1,1,CH) WITH(3,1) WITH(4,1) {how}")).unwrap();
            let g = groups(
                recs(&["AB..", "A 1 ", "A  2", "A 3 ", "U..."]),
                &s.fields().unwrap(),
            );
            text(&splice(&s, g).unwrap())
        };
        // by default only the last duplicate is laid over the base
        assert_eq!(run(""), ["AB3 "]);
        assert_eq!(run("WITHALL"), ["AB1 ", "AB 2", "AB3 "]);
        assert_eq!(run("WITHANY"), ["AB32"]);
        assert_eq!(run("WITHEACH"), ["AB12"]);
        assert_eq!(run("KEEPNODUPS KEEPBASE"), ["AB..", "AB3 ", "U..."]);
    }

    #[test]
    fn subset_and_resize() {
        let met = |t: &str| subset(&Statement::parse(t).unwrap(), 5).unwrap();
        let (t, f) = (true, false);
        assert_eq!(met("SUBSET REMOVE HEADER TRAILER(2)"), [t, f, f, t, t]);
        assert_eq!(met("SUBSET KEEP RRN(2) RRN(5,4)"), [f, t, f, t, t]);
        assert_eq!(met("SUBSET KEEP RRN(3,*)"), [f, f, t, t, t]);
        // whole records are combined, not wrapped
        let r = recs(&["11", "22", "33"]);
        assert_eq!(text(&resize(&r, 5)), ["1122 ", "33   "]);
        assert_eq!(text(&resize(&recs(&["12345"]), 2)), ["12", "34", "5 "]);
    }

    #[test]
    fn criterion_of_count() {
        let c = |t: &str, n| Statement::parse(t).unwrap().criterion(n).unwrap();
        assert_eq!(c("COUNT EMPTY", 0), Some(true));
        assert_eq!(c("COUNT NOTEMPTY", 0), Some(false));
        assert_eq!(c("COUNT HIGHER(20)", 20), Some(false));
        assert_eq!(c("COUNT NOTEQUAL(3)", 4), Some(true));
        assert_eq!(c("COUNT", 4), None);
    }
}
