//! IEBGENER: copies SYSUT1 to SYSUT2, editing the records with the
//! control statements GENERATE and RECORD (IDENT=, FIELD=). A record
//! group ends with the record IDENT names; the MAXFLDS, MAXGPS and
//! MAXLITS values must cover what is used. MEMBER and labels are not
//! supported.

use std::io::Write;

use zeus_cobol::ebcdic;
use zeus_ds::catalog::WriteMode;

use super::sort::{is_variable, split_top};
use super::sortfield::{Field as Place, Fmt, slice, strip_parens};
use crate::job::{Outcome, ProgramResult, StepCtx};

#[derive(Debug)]
enum Source {
    Literal(Vec<u8>),
    /// Position from 1.
    Input(usize),
    /// Packed to zoned.
    Pz(usize),
    /// Zoned to packed.
    Zp(usize),
}

#[derive(Debug)]
struct Field {
    len: usize,
    source: Source,
    /// Output position from 1.
    to: usize,
}

#[derive(Debug, Default)]
struct Group {
    /// The bytes and position that mark the last record of the group.
    ident: Option<(Vec<u8>, usize)>,
    fields: Vec<Field>,
}

fn literal(s: &str) -> Option<Vec<u8>> {
    if let Some(h) = s.strip_prefix("X'").and_then(|h| h.strip_suffix('\'')) {
        return (0..h.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(h.get(i..i + 2)?, 16).ok())
            .collect();
    }
    let t = s.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(ebcdic::encode(&t.replace("''", "'")))
}

fn field(v: &str) -> Result<Field, String> {
    let p = split_top(strip_parens(v));
    let part = |i: usize| p.get(i).map_or("", |s| s.trim());
    let bad = || format!("FIELD={v} IS NOT VALID");
    let number = |s: &str, default: Option<usize>| -> Result<usize, String> {
        if s.is_empty() {
            return default.ok_or_else(bad);
        }
        s.parse().ok().filter(|n| *n > 0).ok_or_else(bad)
    };
    let to = number(part(3), Some(1))?;
    if let Some(mut l) = literal(part(1)) {
        let len = number(part(0), Some(l.len()))?;
        l.resize(len, ebcdic::SPACE);
        return Ok(Field {
            len,
            source: Source::Literal(l),
            to,
        });
    }
    let from = number(part(1), Some(1))?;
    Ok(Field {
        len: number(part(0), Some(80))?,
        source: match part(2).to_ascii_uppercase().as_str() {
            "" => Source::Input(from),
            "PZ" => Source::Pz(from),
            "ZP" => Source::Zp(from),
            c => return Err(format!("CONVERSION {c} IS NOT SUPPORTED")),
        },
        to,
    })
}

fn parse(lines: &[String]) -> Result<Vec<Group>, String> {
    // operands continue after a comma
    let mut stmts: Vec<String> = Vec::new();
    let mut open = false;
    for l in lines {
        let l: String = l.chars().take(71).collect();
        let t = l.trim();
        if t.is_empty() || l.starts_with("/*") {
            continue;
        }
        match stmts.last_mut().filter(|_| open) {
            Some(s) => s.push_str(t),
            None => stmts.push(t.to_string()),
        }
        open = t.ends_with(',');
    }
    let mut max = [0usize; 3];
    let mut out = Vec::new();
    for s in &stmts {
        let (op, rest) = s.split_once(' ').unwrap_or((s, ""));
        let mut g = Group::default();
        for o in split_top(rest.trim()) {
            let (k, v) = o.split_once('=').unwrap_or((&o, ""));
            let k = k.trim().to_ascii_uppercase();
            match (op.to_ascii_uppercase().as_str(), k.as_str()) {
                ("GENERATE", "MAXFLDS" | "MAXGPS" | "MAXLITS") => {
                    let i = ["MAXFLDS", "MAXGPS", "MAXLITS"]
                        .iter()
                        .position(|x| *x == k)
                        .unwrap_or(0);
                    max[i] = v.trim().parse().map_err(|_| format!("{o} IS NOT VALID"))?;
                }
                ("GENERATE", "") => {}
                ("RECORD", "IDENT") => {
                    let p = split_top(strip_parens(v.trim()));
                    let [len, name, at] = p.as_slice() else {
                        return Err(format!("{o} IS NOT VALID"));
                    };
                    let mut name = literal(name).ok_or_else(|| format!("{o} IS NOT VALID"))?;
                    let number = |s: &String| s.trim().parse::<usize>().ok().filter(|n| *n > 0);
                    let (Some(len), Some(at)) = (number(len), number(at)) else {
                        return Err(format!("{o} IS NOT VALID"));
                    };
                    name.resize(len, ebcdic::SPACE);
                    g.ident = Some((name, at));
                }
                ("RECORD", "FIELD") => g.fields.push(field(v.trim())?),
                (op, k) => return Err(format!("{op} {k} IS NOT SUPPORTED")),
            }
        }
        match op.to_ascii_uppercase().as_str() {
            "GENERATE" => {}
            "RECORD" => out.push(g),
            op => return Err(format!("STATEMENT {op} IS NOT SUPPORTED")),
        }
    }
    let used = [
        out.iter().map(|g| g.fields.len()).sum(),
        out.iter().filter(|g| g.ident.is_some()).count(),
        out.iter()
            .flat_map(|g| &g.fields)
            .map(|f| match &f.source {
                Source::Literal(l) => l.len(),
                _ => 0,
            })
            .sum(),
    ];
    for (i, k) in ["MAXFLDS", "MAXGPS", "MAXLITS"].iter().enumerate() {
        if max[i] < used[i] {
            return Err(format!("{k} IS TOO SMALL: {} USED", used[i]));
        }
    }
    Ok(out)
}

fn edit(g: &Group, r: &[u8]) -> Result<Vec<u8>, String> {
    if g.fields.is_empty() {
        return Ok(r.to_vec());
    }
    let mut out: Vec<u8> = Vec::new();
    for f in &g.fields {
        let decimal = |pos, fmt| {
            let p = Place {
                pos,
                len: f.len,
                fmt,
            };
            if p.valid(r) {
                Ok(p.bytes(r))
            } else {
                Err(format!("FIELD AT {pos} IS NOT A DECIMAL VALUE"))
            }
        };
        let b = match &f.source {
            Source::Literal(l) => l.clone(),
            Source::Input(p) => slice(r, *p, f.len, ebcdic::SPACE),
            Source::Pz(p) => {
                // the sign of the packed number becomes the zone
                let n: Vec<u8> = decimal(*p, Fmt::Pd)?
                    .iter()
                    .flat_map(|b| [b >> 4, b & 0x0F])
                    .collect();
                let (sign, digits) = n.split_last().map_or((0xC, &n[..]), |(s, d)| (*s, d));
                let mut z: Vec<u8> = digits.iter().map(|d| 0xF0 | d).collect();
                if let Some(l) = z.last_mut() {
                    *l = sign << 4 | (*l & 0x0F);
                }
                z
            }
            Source::Zp(p) => {
                let z = decimal(*p, Fmt::Zd)?;
                let mut n: Vec<u8> = z.iter().map(|b| b & 0x0F).collect();
                n.push(z.last().map_or(0xC, |b| b >> 4));
                if n.len() % 2 == 1 {
                    n.insert(0, 0);
                }
                n.chunks(2).map(|p| p[0] << 4 | p[1]).collect()
            }
        };
        let end = f.to - 1 + b.len();
        if out.len() < end {
            out.resize(end, ebcdic::SPACE);
        }
        out[f.to - 1..end].copy_from_slice(&b);
    }
    Ok(out)
}

fn generate(groups: &[Group], recs: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    for r in recs {
        let g = &groups[at];
        out.push(edit(g, r)?);
        // the record that IDENT names is the last one of its group
        if let Some((name, pos)) = &g.ident
            && at + 1 < groups.len()
            && slice(r, *pos, name.len(), 0) == *name
        {
            at += 1;
        }
    }
    Ok(out)
}

pub fn run(ctx: &mut StepCtx) -> ProgramResult {
    let mut print = ctx.sysout("SYSPRINT").map_err(Outcome::JclError)?;
    let _ = writeln!(print, "DATA SET UTILITY - GENERATE");
    let lines = match ctx.dd("SYSIN") {
        Some(_) => ctx.read_text("SYSIN").unwrap_or_default(),
        None => Vec::new(),
    };
    let read = parse(&lines).and_then(|g| Ok((g, ctx.read("SYSUT1")?)));
    let (groups, mut recs) = match read {
        Ok(x) => x,
        Err(e) => {
            let _ = writeln!(print, "IEB311I {e}");
            return Ok(12);
        }
    };
    if !groups.is_empty() {
        if is_variable(ctx, "SYSUT1") {
            let _ = writeln!(print, "IEB311I VARIABLE-LENGTH RECORDS CANNOT BE EDITED");
            return Ok(12);
        }
        recs = match generate(&groups, &recs) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(print, "IEB311I {e}");
                return Ok(12);
            }
        };
    }
    ctx.inherit_attributes("SYSUT2", "SYSUT1", &recs);
    match ctx.write("SYSUT2", &recs, WriteMode::Replace) {
        Ok(_) => {
            let _ = writeln!(print, "PROCESSING ENDED AT EOD ({} RECORDS)", recs.len());
            Ok(0)
        }
        Err(e) => {
            let _ = writeln!(print, "IEB311I {e}");
            Ok(12)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn groups_literals_and_conversions() {
        let g = parse(&lines(&[
            " GENERATE MAXFLDS=4,MAXGPS=1,MAXLITS=5",
            " RECORD IDENT=(3,'END',1),FIELD=(3,1,,4),",
            "               FIELD=(3,'HD ',,1)",
            " RECORD FIELD=(2,1,PZ,1),FIELD=(2,'**',,5)",
        ]))
        .unwrap();
        let mut packed = vec![0x12, 0x3D];
        packed.extend(ebcdic::encode("X"));
        let out = generate(&g, &[ebcdic::encode("ABC"), ebcdic::encode("END"), packed]).unwrap();
        assert_eq!(out[0], ebcdic::encode("HD ABC"));
        assert_eq!(out[1], ebcdic::encode("HD END"));
        assert_eq!(out[2], ebcdic::encode("12L **"));
        let e = parse(&lines(&[" GENERATE MAXFLDS=0", " RECORD FIELD=(1,1,,1)"]));
        assert!(e.is_err());
    }
}
