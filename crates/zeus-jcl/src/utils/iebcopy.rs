//! IEBCOPY: copies members between partitioned data sets.
//!
//! COPY OUTDD=dd,INDD=dd | (dd,...) | ((dd,R),...) with SELECT / EXCLUDE
//! MEMBER=; COPYGRP is taken as COPY (Zeus libraries have no aliases).
//! Members are copied in directory order; an existing member is only
//! replaced with R. A copy of a library onto itself is a compress and
//! changes nothing. COPYMOD and ALTERMOD are rejected.

use std::io::Write;
use std::path::PathBuf;

use zeus_cobol::ebcdic;
use zeus_ds::catalog::{EntryKind, Recfm};

use super::sort::split_top;
use super::sortfield::strip_parens;
use crate::job::{Outcome, ProgramResult, StepCtx};

#[derive(Debug, Default, PartialEq)]
struct Copy {
    /// Input ddnames; true: replace members (R).
    inputs: Vec<(String, bool)>,
    output: String,
    /// Old name, new name, replace.
    select: Vec<(String, String, bool)>,
    exclude: Vec<String>,
}

/// Joins continued statements (a line ending with a comma). An operation
/// starts a statement; a label may precede it.
fn statements(lines: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut open = false;
    for l in lines {
        let l: String = l.chars().take(71).collect();
        let t = l.trim();
        if t.is_empty() || l.starts_with("/*") {
            continue;
        }
        let mut words = t.split_whitespace();
        if open {
            let more = words.next().unwrap_or("");
            if let Some(s) = out.last_mut() {
                s.1.push_str(more);
            }
            open = more.ends_with(',');
            continue;
        }
        let mut op = words.next().unwrap_or("").to_ascii_uppercase();
        if !l.starts_with(' ') && !OPERATIONS.contains(&op.as_str()) {
            op = words.next().unwrap_or("").to_ascii_uppercase();
        }
        let operands = words.next().unwrap_or("").to_string();
        open = operands.ends_with(',');
        out.push((op, operands.to_ascii_uppercase()));
    }
    out
}

const OPERATIONS: [&str; 6] = [
    "COPY", "COPYGRP", "COPYMOD", "ALTERMOD", "SELECT", "EXCLUDE",
];

fn parse(lines: &[String]) -> Result<Vec<Copy>, String> {
    let mut out: Vec<Copy> = Vec::new();
    for (op, operands) in statements(lines) {
        let values: Vec<(String, String)> = split_top(&operands)
            .iter()
            .map(|o| match o.split_once('=') {
                Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
                None => (o.trim().to_string(), String::new()),
            })
            .collect();
        match op.as_str() {
            "COPY" | "COPYGRP" => {
                let mut c = Copy::default();
                for (k, v) in &values {
                    match k.as_str() {
                        "OUTDD" | "O" => c.output = v.clone(),
                        "INDD" | "I" => {
                            for i in split_top(strip_parens(v)) {
                                let i = split_top(strip_parens(&i));
                                let replace = i.get(1).is_some_and(|r| r.trim() == "R");
                                c.inputs.extend(i.first().map(|n| (n.clone(), replace)));
                            }
                        }
                        "LIST" => {}
                        _ => return Err(format!("{op} {k} IS NOT SUPPORTED")),
                    }
                }
                if c.output.is_empty() || c.inputs.is_empty() {
                    return Err("COPY NEEDS INDD AND OUTDD".into());
                }
                out.push(c);
            }
            "SELECT" | "EXCLUDE" => {
                let c = out.last_mut().ok_or_else(|| format!("{op} BEFORE COPY"))?;
                let (_, v) = values
                    .iter()
                    .find(|(k, _)| k == "MEMBER" || k == "M")
                    .ok_or_else(|| format!("{op} NEEDS MEMBER"))?;
                for m in split_top(strip_parens(v)) {
                    let m = split_top(strip_parens(&m));
                    let part = |i: usize| m.get(i).map_or("", |s| s.trim()).to_string();
                    let (old, new) = (part(0), part(1));
                    if op == "EXCLUDE" {
                        c.exclude.push(old);
                    } else {
                        let new = if new.is_empty() { old.clone() } else { new };
                        c.select.push((old, new, part(2) == "R"));
                    }
                }
            }
            _ => return Err(format!("{op} IS NOT SUPPORTED")),
        }
    }
    if out.is_empty() {
        return Err("NO CONTROL STATEMENTS".into());
    }
    if out
        .iter()
        .any(|c| !c.select.is_empty() && !c.exclude.is_empty())
    {
        return Err("SELECT AND EXCLUDE FOR THE SAME COPY".into());
    }
    Ok(out)
}

/// The host directory and attributes of a library.
fn library(ctx: &StepCtx, dd: &str) -> Result<(PathBuf, Recfm, u32), String> {
    match ctx.entry(dd).map(|e| (&e.name, &e.kind)) {
        Some((name, EntryKind::Partitioned { recfm, lrecl })) => {
            Ok((ctx.env.catalog.path(name), *recfm, *lrecl))
        }
        _ => Err(format!("DD {dd} IS NOT A PARTITIONED DATA SET")),
    }
}

/// The members of a library in directory (EBCDIC) order.
fn members(dir: &std::path::Path) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = match std::fs::read_dir(dir) {
        Ok(d) => d
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.to_string()),
    };
    out.sort_by_key(|n| ebcdic::encode(n));
    Ok(out)
}

fn copy(ctx: &StepCtx, c: &Copy, print: &mut std::fs::File) -> Result<i32, String> {
    let (to, out_fm, out_len) = library(ctx, &c.output)?;
    std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
    let mut rc = 0;
    let mut found = Vec::new();
    for (dd, replace_all) in &c.inputs {
        let (from, in_fm, in_len) = library(ctx, dd)?;
        if from == to {
            let _ = writeln!(print, "IEB1013I {dd} COMPRESSED");
            continue;
        }
        for m in members(&from)? {
            // members of a load library keep the host suffix of the module
            let (base, suffix) = match m.split_once('.') {
                Some((b, _)) => (b, &m[b.len()..]),
                None => (m.as_str(), ""),
            };
            if c.exclude.iter().any(|x| x == base) {
                continue;
            }
            let wanted = c.select.iter().find(|(old, ..)| old == base);
            if !c.select.is_empty() && wanted.is_none() {
                continue;
            }
            found.push(base.to_string());
            let new = wanted.map_or(base, |(_, new, _)| new);
            let target = to.join(format!("{new}{suffix}"));
            if target.exists() && !replace_all && !wanted.is_some_and(|w| w.2) {
                let _ = writeln!(print, "IEB167I {new} EXISTS AND WAS NOT COPIED");
                rc = rc.max(4);
                continue;
            }
            let (source, same) = (from.join(&m), (in_fm, in_len) == (out_fm, out_len));
            if same || in_fm == Recfm::U || out_fm == Recfm::U {
                std::fs::copy(&source, &target).map_err(|e| format!("{m}: {e}"))?;
            } else {
                let d = zeus_ds::seq::SequentialDataset::load(
                    &source,
                    in_fm.format(in_len),
                    ebcdic::SPACE,
                )
                .map_err(|e| format!("{m}: {e}"))?;
                let mut o =
                    zeus_ds::seq::SequentialDataset::new(out_fm.format(out_len), ebcdic::SPACE);
                o.records = d.map(|d| d.records).unwrap_or_default();
                if o.records.iter().any(|r| r.len() > out_len as usize) {
                    return Err(format!("{m}: RECORDS LONGER THAN LRECL {out_len}"));
                }
                o.store(&target).map_err(|e| format!("{m}: {e}"))?;
            }
            let _ = writeln!(print, "IEB154I {new} HAS BEEN SUCCESSFULLY COPIED");
        }
    }
    for (old, ..) in c.select.iter().filter(|(old, ..)| !found.contains(old)) {
        let _ = writeln!(print, "IEB166I {old} NOT FOUND IN THE INPUT DATA SETS");
        rc = rc.max(8);
    }
    Ok(rc)
}

pub fn run(ctx: &mut StepCtx) -> ProgramResult {
    let mut print = ctx.sysout("SYSPRINT").map_err(Outcome::JclError)?;
    let lines = ctx.read_text("SYSIN").unwrap_or_default();
    let mut rc = 0;
    match parse(&lines) {
        Ok(copies) => {
            for c in &copies {
                match copy(ctx, c, &mut print) {
                    Ok(n) => rc = rc.max(n),
                    Err(e) => {
                        let _ = writeln!(print, "IEB120I {e}");
                        rc = 12;
                    }
                }
            }
        }
        Err(e) => {
            let _ = writeln!(print, "IEB120I {e}");
            rc = 12;
        }
    }
    let _ = writeln!(print, "IEB147I END OF JOB - {rc} WAS HIGHEST SEVERITY CODE");
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_statements() {
        let lines: Vec<String> = [
            "STEP1    COPY  OUTDD=OUT,INDD=((IN1,R),",
            "               IN2)",
            "         SELECT MEMBER=(A,(B,C),(D,,R))",
            "         COPY  O=OUT,I=IN3",
            "         EXCLUDE M=X",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let c = parse(&lines).unwrap();
        let s = |x: &str| x.to_string();
        assert_eq!(c[0].inputs, [(s("IN1"), true), (s("IN2"), false)]);
        assert_eq!(
            c[0].select,
            [
                (s("A"), s("A"), false),
                (s("B"), s("C"), false),
                (s("D"), s("D"), true)
            ]
        );
        assert_eq!(c[1].exclude, ["X"]);
        assert!(parse(&[" COPYMOD OUTDD=A,INDD=B".into()]).is_err());
    }
}
