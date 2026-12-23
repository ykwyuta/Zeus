//! TSO in batch (IKJEFT01, IKJEFT1A, IKJEFT1B) with the DSN command
//! processor of Db2: `DSN SYSTEM(...)`, `RUN PROGRAM(p) [PLAN(..)]
//! [LIB('dsn')] [PARMS('..')]`, `BIND`/`FREE` (nothing to do: Zeus runs
//! SQL dynamically) and `END`.
//!
//! The Db2 sample programs DSNTIAD, DSNTEP2 and DSNTEP4 run the SQL
//! statements of SYSIN; other programs are COBOL programs of the step's
//! libraries. The Db2 server is the one named by ZEUS_DB2.
//!
//! TSO commands: CALL, ALLOCATE and FREE, LISTDS [MEMBERS], LISTCAT
//! ENTRIES, RENAME and DELETE of data sets and members. Operands that
//! are not known are refused; names are taken as fully qualified.

use std::io::Write;

use zeus_ds::catalog::{Entry, EntryKind, Recfm};

use crate::job::{Outcome, ProgramResult, StepCtx};

/// SYSTSIN commands: comments removed, `-` / `+` continuations joined.
fn commands(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for l in lines {
        let mut l: String = l.chars().take(72).collect();
        if let Some(p) = l.find("/*") {
            l.truncate(p);
        }
        let t = l.trim_end();
        if let Some(rest) = t.strip_suffix('-').or_else(|| t.strip_suffix('+')) {
            cur.push_str(rest);
            cur.push(' ');
            continue;
        }
        cur.push_str(t);
        let c = cur.trim().to_string();
        if !c.is_empty() {
            out.push(c);
        }
        cur.clear();
    }
    out
}

/// The value of `KEY(value)` in a command (quotes removed).
fn operand(cmd: &str, key: &str) -> Option<String> {
    let up = cmd.to_ascii_uppercase();
    let at = up.find(&format!("{key}("))?;
    let rest = &cmd[at + key.len() + 1..];
    let end = rest.rfind(')').map(|e| {
        // the first ')' outside quotes
        let mut q = false;
        rest.char_indices()
            .find(|&(_, c)| {
                if c == '\'' {
                    q = !q;
                }
                c == ')' && !q
            })
            .map_or(e, |(i, _)| i)
    })?;
    Some(rest[..end].trim().trim_matches('\'').to_string())
}

/// `KEY(value)` and `KEY` operands; quotes around a value are kept.
fn keywords(s: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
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
        let key: String = c[start..i].iter().collect();
        let mut value = None;
        if c.get(i) == Some(&'(') {
            let from = i + 1;
            let mut depth = 0;
            while i < c.len() {
                match c[i] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                i += 1;
                if depth == 0 {
                    break;
                }
            }
            let to = if depth == 0 { i - 1 } else { i };
            value = Some(c[from..to].iter().collect::<String>().trim().to_string());
        }
        out.push((key.to_ascii_uppercase(), value));
    }
    out
}

/// A data set name without its quotes: the name and the member.
fn data_set(s: &str) -> (String, Option<String>) {
    let s = s.trim().trim_matches('\'').to_ascii_uppercase();
    match s.strip_suffix(')').and_then(|s| s.split_once('(')) {
        Some((n, m)) => (n.trim().to_string(), Some(m.trim().to_string())),
        None => (s, None),
    }
}

/// Allocations made by ALLOCATE: DD name, data set, deleted by FREE.
type Allocations = Vec<(String, String, bool)>;

/// ALLOCATE DATASET(name) [FILE(dd)] NEW|OLD|SHR|MOD ...
fn allocate(ctx: &mut StepCtx, held: &mut Allocations, operands: &str) -> Result<(), String> {
    const KNOWN: [&str; 26] = [
        "DATASET",
        "DSNAME",
        "DA",
        "DSN",
        "FILE",
        "DDNAME",
        "FI",
        "DD",
        "NEW",
        "OLD",
        "SHR",
        "MOD",
        "CATALOG",
        "KEEP",
        "DELETE",
        "SPACE",
        "TRACKS",
        "CYLINDERS",
        "BLOCK",
        "RECFM",
        "LRECL",
        "BLKSIZE",
        "DSORG",
        "DIR",
        "REUSE",
        "UNCATALOG",
    ];
    let words = keywords(operands);
    if let Some((k, _)) = words.iter().find(|(k, _)| !KNOWN.contains(&k.as_str())) {
        return Err(format!("IKJ56712I INVALID KEYWORD, {k}"));
    }
    let value = |keys: &[&str]| {
        words
            .iter()
            .find(|(k, _)| keys.contains(&k.as_str()))
            .and_then(|(_, v)| v.clone())
    };
    let has = |key: &str| words.iter().any(|(k, _)| k == key);
    let (dsn, member) = data_set(
        &value(&["DATASET", "DSNAME", "DA", "DSN"]).ok_or("IKJ56701I MISSING DATA SET NAME")?,
    );
    if member.is_some() {
        return Err("IKJ56712I ALLOCATE OF A MEMBER IS NOT SUPPORTED".into());
    }
    let cat = &mut ctx.env.catalog;
    let exists = cat.get(&dsn).is_some();
    if has("NEW") && exists {
        return Err(format!(
            "IKJ56893I DATA SET {dsn} NOT ALLOCATED, IT ALREADY EXISTS"
        ));
    }
    if !exists && !has("NEW") && !has("MOD") {
        return Err(format!("IKJ56228I DATA SET {dsn} NOT IN CATALOG"));
    }
    if !exists {
        let number = |k: &str| value(&[k]).and_then(|v| v.parse::<u32>().ok());
        let recfm: String = value(&["RECFM"])
            .unwrap_or("FB".into())
            .chars()
            .filter(|c| c.is_alphabetic())
            .collect();
        let recfm = Recfm::parse(&recfm).ok_or("IKJ56712I INVALID KEYWORD, RECFM")?;
        let lrecl = number("LRECL").unwrap_or(80);
        let library = number("DIR").is_some_and(|d| d > 0)
            || value(&["DSORG"]).is_some_and(|d| d.eq_ignore_ascii_case("PO"));
        let kind = if library {
            EntryKind::Partitioned { recfm, lrecl }
        } else {
            EntryKind::Sequential { recfm, lrecl }
        };
        cat.define(Entry {
            name: dsn.clone(),
            kind,
        })
        .map_err(|e| format!("{dsn}: {e}"))?;
        let path = cat.path(&dsn);
        if library {
            std::fs::create_dir_all(&path)
        } else {
            std::fs::write(&path, b"")
        }
        .map_err(|e| format!("{dsn}: {e}"))?;
        cat.save().map_err(|e| e.to_string())?;
    }
    let dd = value(&["FILE", "DDNAME", "FI", "DD"])
        .unwrap_or_else(|| format!("SYS{:05}", held.len() + 1))
        .to_ascii_uppercase();
    ctx.allocate(&dd, &dsn)?;
    held.retain(|h| h.0 != dd);
    held.push((dd, dsn, has("DELETE") || has("UNCATALOG")));
    Ok(())
}

/// FREE FILE(dd) | DATASET(name) | ALL [DELETE]
fn free(ctx: &mut StepCtx, held: &mut Allocations, operands: &str) -> Result<(), String> {
    let words = keywords(operands);
    let value = |keys: &[&str]| {
        words
            .iter()
            .find(|(k, _)| keys.contains(&k.as_str()))
            .and_then(|(_, v)| v.as_deref())
            .map(|v| data_set(v).0)
    };
    let dsn = value(&["DATASET", "DSNAME", "DA", "DSN"]);
    let dd = value(&["FILE", "DDNAME", "FI", "DD"]);
    let has = |key: &str| words.iter().any(|(k, _)| k == key);
    if dsn.is_none() && dd.is_none() && !has("ALL") {
        return Err("IKJ56701I MISSING DATA SET NAME OR FILE NAME".into());
    }
    let (freed, kept): (Allocations, Allocations) = std::mem::take(held)
        .into_iter()
        .partition(|h| has("ALL") || Some(&h.0) == dd.as_ref() || Some(&h.1) == dsn.as_ref());
    *held = kept;
    if freed.is_empty() {
        return Err("IKJ56247I NOT FREED, IS NOT ALLOCATED".into());
    }
    for (dd, dsn, delete) in freed {
        ctx.dds.retain(|d| d.name != dd);
        if delete || has("DELETE") {
            let _ = ctx.env.catalog.delete(&dsn);
            let _ = ctx.env.catalog.save();
        }
    }
    Ok(())
}

/// LISTDS, LISTCAT ENTRIES, RENAME and DELETE. Returns the lines to
/// print and the return code.
fn data_set_command(ctx: &mut StepCtx, verb: &str, operands: &str) -> (Vec<String>, i32) {
    let words: Vec<&str> = operands.split_whitespace().collect();
    let refuse = |m: String| (vec![m], 12);
    let Some(first) = words.first() else {
        return refuse("IKJ56701I MISSING DATA SET NAME".into());
    };
    let cat = &mut ctx.env.catalog;
    if verb.starts_with("LISTC") {
        let words = keywords(operands);
        let entries = words
            .iter()
            .find(|(k, _)| matches!(k.as_str(), "ENTRIES" | "ENT" | "ENTRY"));
        let Some((_, Some(names))) = entries else {
            return refuse("IKJ56500I LISTCAT WITHOUT ENTRIES IS NOT SUPPORTED".into());
        };
        let (mut out, mut rc) = (Vec::new(), 0);
        for name in names.split([' ', ',']).filter(|n| !n.is_empty()) {
            let (name, _) = data_set(name);
            if cat.get(&name).is_some() {
                out.push(format!("NONVSAM ------- {name}"));
            } else {
                out.push(format!("IDC3012I ENTRY {name} NOT FOUND"));
                rc = 4;
            }
        }
        return (out, rc);
    }
    let (dsn, member) = data_set(first);
    let Some(kind) = cat.get(&dsn).map(|e| e.kind.clone()) else {
        let rc = if verb == "DELETE" { 8 } else { 12 };
        return (vec![format!("IKJ58503I DATA SET {dsn} NOT IN CATALOG")], rc);
    };
    let path = cat.path(&dsn);
    let library = matches!(kind, EntryKind::Partitioned { .. });
    if member.is_some() && !library {
        return refuse("IKJ58506I DATA SET IS NOT PARTITIONED".into());
    }
    let missing = |m: &str| refuse(format!("IKJ58012I MEMBER {m} NOT FOUND IN {dsn}"));
    match (verb, member) {
        ("DELETE", Some(m)) => match std::fs::remove_file(path.join(&m)) {
            Ok(()) => (Vec::new(), 0),
            Err(_) => missing(&m),
        },
        ("DELETE", None) => {
            let done = cat.delete(&dsn).and_then(|_| cat.save());
            match done {
                Ok(()) => (vec![format!("IDC0550I ENTRY (A) {dsn} DELETED")], 0),
                Err(e) => refuse(format!("{dsn}: {e}")),
            }
        }
        ("RENAME", member) => {
            if words.len() != 2 {
                return refuse(match words.get(2) {
                    Some(w) => format!("IKJ56712I INVALID KEYWORD, {w}"),
                    None => "IKJ56701I MISSING NEW NAME".into(),
                });
            }
            if let Some(m) = member {
                let new = words[1].trim_matches(['(', ')', '\'']).to_ascii_uppercase();
                if !path.join(&m).exists() {
                    return missing(&m);
                }
                if path.join(&new).exists() {
                    return refuse(format!("IKJ58013I MEMBER {new} ALREADY EXISTS IN {dsn}"));
                }
                return match std::fs::rename(path.join(&m), path.join(&new)) {
                    Ok(()) => (Vec::new(), 0),
                    Err(e) => refuse(format!("{m}: {e}")),
                };
            }
            if !matches!(
                kind,
                EntryKind::Sequential { .. } | EntryKind::Partitioned { .. }
            ) {
                return refuse(format!("IKJ58509I DATA SET {dsn} NOT RENAMED"));
            }
            let (new, _) = data_set(words[1]);
            let defined = cat.define(Entry {
                name: new.clone(),
                kind,
            });
            if defined.is_err() {
                return refuse(format!(
                    "IKJ58509I DATA SET {new} NOT RENAMED, IT ALREADY EXISTS"
                ));
            }
            if path.exists()
                && let Err(e) = std::fs::rename(&path, cat.path(&new))
            {
                let _ = cat.delete_entry_only(&new);
                return refuse(format!("{dsn}: {e}"));
            }
            let _ = cat.delete_entry_only(&dsn);
            let _ = cat.save();
            (Vec::new(), 0)
        }
        (_, _) => {
            // LISTDS
            let mut rc = 0;
            let mut out = vec![dsn.clone(), "--RECFM-LRECL-BLKSIZE-DSORG".into()];
            out.push(match &kind {
                EntryKind::Sequential { recfm, lrecl } => {
                    format!("  {recfm:?} {lrecl} **NONE** PS").to_ascii_uppercase()
                }
                EntryKind::Partitioned { recfm, lrecl } => {
                    format!("  {recfm:?} {lrecl} **NONE** PO").to_ascii_uppercase()
                }
                _ => "  **NONE** **NONE** **NONE** VSAM".into(),
            });
            for w in &words[1..] {
                if !w.to_ascii_uppercase().starts_with("MEMBER") {
                    out.push(format!("IKJ56500I LISTDS {w} IS NOT SUPPORTED"));
                    rc = 12;
                } else if library {
                    out.push("--MEMBERS--".into());
                    let mut members: Vec<String> = std::fs::read_dir(&path)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    members.sort_by_key(|m| zeus_cobol::ebcdic::encode(m));
                    out.extend(members.into_iter().map(|m| format!("  {m}")));
                } else {
                    out.push("IKJ58506I DATA SET IS NOT PARTITIONED".into());
                    rc = 12;
                }
            }
            (out, rc)
        }
    }
}

pub fn run(
    program: &str,
    ctx: &mut StepCtx,
    libs: &[std::path::PathBuf],
    job: &str,
    step: &crate::expand::Step,
) -> ProgramResult {
    let input = ctx.read_text("SYSTSIN").unwrap_or_default();
    let mut out = ctx
        .sysout("SYSTSPRT")
        .map_err(|e| Outcome::JclError(e.to_string()))?;
    let mut rc = 0;
    // between DSN and END the commands are those of Db2
    let mut dsn = false;
    let mut held = Allocations::new();
    let _ = writeln!(out, "{program}: TSO commands");
    for cmd in commands(&input) {
        let _ = writeln!(out, "READY\n{cmd}");
        let verb = cmd
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        let operands = cmd[verb.len()..].trim();
        match verb.as_str() {
            "DSN" => dsn = true,
            "END" => dsn = false,
            "BIND" | "REBIND" => {}
            "FREE" if dsn => {}
            "ALLOCATE" | "ALLOC" | "FREE" => {
                let done = if verb == "FREE" {
                    free(ctx, &mut held, operands)
                } else {
                    allocate(ctx, &mut held, operands)
                };
                if let Err(e) = done {
                    let _ = writeln!(out, "{e}");
                    rc = rc.max(12);
                }
            }
            "LISTDS" | "LISTD" | "LISTCAT" | "LISTC" | "RENAME" | "DELETE" => {
                let (lines, c) = data_set_command(ctx, &verb, operands);
                for l in lines {
                    let _ = writeln!(out, "{l}");
                }
                rc = rc.max(c);
            }
            "CALL" => {
                // CALL 'library(program)' 'parameter', CALL *(program)
                let end = match operands.strip_prefix('\'') {
                    Some(rest) => rest.find('\'').map(|e| e + 2),
                    None => operands.find(' '),
                }
                .unwrap_or(operands.len());
                let (lib, member) = data_set(&operands[..end]);
                let parm = operands[end..].trim();
                let p = member.unwrap_or_else(|| "TEMPNAME".into());
                let mut libs = libs.to_vec();
                if lib != "*" {
                    libs.insert(0, ctx.env.catalog.path(&lib));
                }
                ctx.parm = parm
                    .strip_prefix('\'')
                    .and_then(|x| x.strip_suffix('\''))
                    .unwrap_or("")
                    .replace("\'\'", "'");
                let c = crate::job::run_cobol(ctx, &p, &libs, job, step)?;
                rc = rc.max(c);
            }
            "RUN" => {
                let Some(p) = operand(&cmd, "PROGRAM") else {
                    let _ = writeln!(out, "DSNE118E PROGRAM NOT SPECIFIED");
                    rc = rc.max(12);
                    continue;
                };
                let p = p.to_ascii_uppercase();
                let r = match p.as_str() {
                    "DSNTIAUL" => {
                        let parms = operand(&cmd, "PARMS").unwrap_or_default();
                        super::db2util::dsntiaul(ctx, &parms)
                    }
                    "DSNTIAD" | "DSNTEP2" | "DSNTEP4" => {
                        let rc0 = operand(&cmd, "PARMS")
                            .is_some_and(|x| x.to_ascii_uppercase().contains("RC0"));
                        sql_script(ctx, &p, rc0)
                    }
                    _ => {
                        let mut libs = libs.to_vec();
                        if let Some(lib) = operand(&cmd, "LIB") {
                            libs.push(ctx.env.catalog.path(&lib));
                        }
                        if let Some(parm) = operand(&cmd, "PARMS").or_else(|| operand(&cmd, "PARM"))
                        {
                            ctx.parm = parm;
                        }
                        crate::job::run_cobol(ctx, &p, &libs, job, step)
                    }
                };
                let c = r?;
                let _ = writeln!(out, "DSN RUN {p} RC={c:04}");
                rc = rc.max(c);
            }
            other => {
                let _ = writeln!(out, "IKJ56500I COMMAND {other} NOT FOUND");
                rc = rc.max(12);
            }
        }
    }
    Ok(rc)
}

/// DSNTIAD / DSNTEP2 / DSNTEP4: the SQL statements of SYSIN. With
/// PARMS('RC0') warnings and errors leave the return code at 0 (the unit
/// of work is still backed out after an error).
fn sql_script(ctx: &mut StepCtx, program: &str, rc0: bool) -> ProgramResult {
    let mut out = ctx
        .sysout("SYSPRINT")
        .map_err(|e| Outcome::JclError(e.to_string()))?;
    let Some(db2) = zeus_db2::Db2Host::from_env() else {
        let _ = writeln!(out, "{program}: no Db2 server configured (ZEUS_DB2)");
        return Ok(12);
    };
    let text: String = ctx
        .read_text("SYSIN")
        .unwrap_or_default()
        .iter()
        .map(|l| {
            let l: String = l.chars().take(72).collect();
            format!("{l}\n")
        })
        .collect();
    let mut rc = 0;
    let mut failed = false;
    for stmt in zeus_db2::dialect::split_script(&text) {
        let _ = writeln!(out, "{program}: {stmt}");
        let up = stmt.to_ascii_uppercase();
        let r = if up.starts_with("COMMIT") {
            db2.end_uow(true).map(Some)
        } else if up.starts_with("ROLLBACK") {
            db2.end_uow(false).map(Some)
        } else {
            let mut rows = Vec::new();
            let r = db2.run_script_query(&stmt, &mut rows);
            // DSNTEP2 / DSNTEP4 list the rows of a query (DSNTIAD cannot
            // run one)
            for row in rows {
                let _ = writeln!(out, "  | {}", row.join(" | "));
            }
            r
        };
        match r {
            Ok(None) => {
                let _ = writeln!(out, "  (not needed on Db2 for Linux; skipped)");
            }
            Ok(Some(ca)) | Err(ca) => {
                let _ = writeln!(
                    out,
                    "  SQLCODE = {}, SQLSTATE = {} {}",
                    ca.sqlcode,
                    ca.sqlstate,
                    ca.tokens.join(" ")
                );
                if ca.sqlcode < 0 {
                    failed = true;
                    if !rc0 {
                        rc = rc.max(8);
                    }
                } else if ca.sqlcode > 0 && ca.sqlcode != 100 && !rc0 {
                    rc = rc.max(4);
                }
            }
        }
    }
    let _ = db2.end_uow(!failed);
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tso_commands() {
        let c = commands(&[
            "/* comment */".into(),
            "  DSN SYSTEM(DAZ1)".into(),
            "  RUN PROGRAM(DSNTEP4) -".into(),
            "  PLAN(DSNTEP4) -".into(),
            "  PARMS('/ALIGN(LHS) MIXED')".into(),
            " END".into(),
        ]);
        assert_eq!(c.len(), 3);
        assert_eq!(operand(&c[1], "PROGRAM").as_deref(), Some("DSNTEP4"));
        assert_eq!(
            operand(&c[1], "PARMS").as_deref(),
            Some("/ALIGN(LHS) MIXED")
        );
    }
}
