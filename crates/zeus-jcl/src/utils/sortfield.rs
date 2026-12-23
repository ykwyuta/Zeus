//! Fields of DFSORT / ICETOOL control statements: formats, comparison,
//! and the numeric editing (`Mn`, `EDIT=`, `SIGNS=`) and conversion
//! (`TO=`) of reformatted records. Rules: z/OS DFSORT Application
//! Programming Guide (SC23-6878), "OUTFIL control statements".

use std::cmp::Ordering;

use zeus_cobol::ebcdic;
use zeus_decimal::{packed, zoned};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fmt {
    Ch,
    Zd,
    Pd,
    Bi,
    Fi,
    /// CSF / FS: optional leading floating sign.
    Fs,
    /// Unsigned free form: the digits of the field.
    Uff,
    /// Signed free form.
    Sff,
}

impl Fmt {
    pub fn parse(s: &str) -> Option<Fmt> {
        Some(match s {
            "CH" | "AC" | "CSL" => Fmt::Ch,
            "ZD" => Fmt::Zd,
            "PD" => Fmt::Pd,
            "BI" => Fmt::Bi,
            "FI" => Fmt::Fi,
            "FS" | "CSF" => Fmt::Fs,
            "UFF" => Fmt::Uff,
            "SFF" => Fmt::Sff,
            _ => return None,
        })
    }

    fn is_text(self) -> bool {
        matches!(self, Fmt::Ch | Fmt::Fs | Fmt::Uff | Fmt::Sff)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Field {
    /// First byte, from 1 (the RDW is bytes 1-4 of a variable record).
    pub pos: usize,
    pub len: usize,
    pub fmt: Fmt,
}

impl Field {
    /// The bytes of the field; bytes beyond the record are padding.
    pub fn bytes(&self, r: &[u8]) -> Vec<u8> {
        slice(
            r,
            self.pos,
            self.len,
            if self.fmt.is_text() { ebcdic::SPACE } else { 0 },
        )
    }

    pub fn number(&self, r: &[u8]) -> i128 {
        let b = self.bytes(r);
        let signed = |v: u128, neg: bool| if neg { -(v as i128) } else { v as i128 };
        match self.fmt {
            Fmt::Zd => {
                let (v, neg) = zoned::decode_unchecked(&b, zoned::SignPosition::TrailingOverpunch);
                signed(v, neg)
            }
            Fmt::Pd => {
                let (v, neg) = packed::decode_unchecked(&b);
                signed(v, neg)
            }
            Fmt::Bi | Fmt::Ch => b
                .iter()
                .fold(0i128, |a, &x| a.wrapping_mul(256).wrapping_add(x as i128)),
            Fmt::Fi => {
                let negative = b.first().is_some_and(|x| x & 0x80 != 0);
                b.iter().fold(if negative { -1i128 } else { 0 }, |a, &x| {
                    a.wrapping_mul(256).wrapping_add(x as i128)
                })
            }
            Fmt::Fs => {
                // the digits at the right; the byte before them is the sign
                let n = b.iter().rev().take_while(|x| **x >= 0xF0 && **x <= 0xF9);
                let n = n.count();
                let v = decimal(&b[b.len() - n..]);
                let minus = ebcdic::encode("-")[0];
                if n < b.len() && b[b.len() - n - 1] == minus {
                    -v
                } else {
                    v
                }
            }
            Fmt::Uff => decimal(&b),
            Fmt::Sff => {
                let minus = ebcdic::encode("-)");
                if b.iter().any(|x| minus.contains(x)) {
                    -decimal(&b)
                } else {
                    decimal(&b)
                }
            }
        }
    }

    /// Whether the digits and the sign are valid (ICETOOL VERIFY; the
    /// fields that are summed, edited or converted).
    pub fn valid(&self, r: &[u8]) -> bool {
        let b = self.bytes(r);
        match self.fmt {
            Fmt::Zd => {
                let last = b.len().saturating_sub(1);
                b.iter().all(|x| x & 0x0F <= 9) && b.get(last).is_none_or(|x| x >> 4 >= 0xA)
            }
            Fmt::Pd => packed::is_valid(&b),
            _ => true,
        }
    }

    /// Whether the digits are valid, whatever the sign is.
    pub fn valid_digits(&self, r: &[u8]) -> bool {
        let b = self.bytes(r);
        let last = b.len().saturating_sub(1);
        match self.fmt {
            Fmt::Zd => b.iter().all(|x| x & 0x0F <= 9),
            Fmt::Pd => b
                .iter()
                .enumerate()
                .all(|(i, x)| x >> 4 <= 9 && (i == last || x & 0x0F <= 9)),
            _ => true,
        }
    }

    pub fn cmp(&self, a: &[u8], b: &[u8]) -> Ordering {
        match self.fmt {
            // unsigned binary collates as its bytes
            Fmt::Ch | Fmt::Bi => self.bytes(a).cmp(&self.bytes(b)),
            _ => self.number(a).cmp(&self.number(b)),
        }
    }

    /// Number of digits an edited or converted value of the field needs.
    pub fn digits(&self) -> usize {
        match self.fmt {
            Fmt::Pd => (2 * self.len).saturating_sub(1).clamp(1, 31),
            Fmt::Bi | Fmt::Fi => [3, 5, 8, 10, 13, 15, 17, 20][self.len.clamp(1, 8) - 1],
            _ => self.len.clamp(1, 31),
        }
    }

    /// Digits of a TOTAL of the field.
    pub fn total_digits(&self) -> usize {
        match self.fmt {
            Fmt::Pd => {
                if self.len <= 8 {
                    15
                } else {
                    31
                }
            }
            Fmt::Bi | Fmt::Fi => {
                if self.len <= 4 {
                    10
                } else {
                    20
                }
            }
            _ => {
                if self.len <= 15 {
                    15
                } else {
                    31
                }
            }
        }
    }

    /// The value as this field stores it; None when it does not fit.
    pub fn encode(&self, v: i128) -> Option<Vec<u8>> {
        let fits = match self.fmt {
            Fmt::Zd => digits_of(v) <= self.len,
            Fmt::Pd => digits_of(v) < 2 * self.len,
            Fmt::Bi => v >= 0 && (self.len >= 16 || v >> (8 * self.len) == 0),
            Fmt::Fi => {
                self.len >= 16 || {
                    let top = 1i128 << (8 * self.len - 1);
                    (-top..top).contains(&v)
                }
            }
            _ => false,
        };
        fits.then(|| convert(v, self.fmt, self.len))
    }
}

/// The number the EBCDIC digits of `b` form; other bytes are ignored.
fn decimal(b: &[u8]) -> i128 {
    b.iter()
        .filter(|x| (0xF0..=0xF9).contains(*x))
        .fold(0i128, |a, x| {
            a.wrapping_mul(10).wrapping_add((x & 0x0F) as i128)
        })
}

fn digits_of(v: i128) -> usize {
    if v == 0 {
        1
    } else {
        v.to_string().trim_start_matches('-').len()
    }
}

/// `len` bytes from position `pos` (from 1), padded with `pad`.
pub fn slice(r: &[u8], pos: usize, len: usize, pad: u8) -> Vec<u8> {
    let s = (pos - 1).min(r.len());
    let e = (pos - 1 + len).min(r.len());
    let mut out = r[s..e].to_vec();
    out.resize(len, pad);
    out
}

/// A value converted to `len` bytes: digits or bytes that do not fit are
/// lost on the left. ZD is produced with the positive sign F, PD with C.
fn convert(v: i128, to: Fmt, len: usize) -> Vec<u8> {
    let digits = |n: usize| {
        let s = format!("{:0>n$}", v.unsigned_abs());
        s.as_bytes()[s.len() - n..].to_vec()
    };
    match to {
        Fmt::Zd => {
            let mut out: Vec<u8> = digits(len).iter().map(|d| 0xC0 | d).collect();
            if v < 0
                && let Some(last) = out.last_mut()
            {
                *last = 0xD0 | (*last & 0x0F);
            }
            out
        }
        Fmt::Pd => {
            let mut nibbles: Vec<u8> = digits(2 * len - 1).iter().map(|d| d & 0x0F).collect();
            nibbles.push(if v < 0 { 0xD } else { 0xC });
            nibbles.chunks(2).map(|p| p[0] << 4 | p[1]).collect()
        }
        Fmt::Fs | Fmt::Uff | Fmt::Sff | Fmt::Ch => {
            let t = format!("{}{}", if v < 0 { "-" } else { "" }, v.unsigned_abs());
            fit_left(ebcdic::encode(&t), len, ebcdic::SPACE)
        }
        Fmt::Bi => {
            let v = v.unsigned_abs().min(u64::MAX as u128) as u64;
            fit_left(v.to_be_bytes().to_vec(), len, 0)
        }
        Fmt::Fi => {
            let v = v.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
            fit_left(v.to_be_bytes().to_vec(), len, if v < 0 { 0xFF } else { 0 })
        }
    }
}

/// Truncates or pads on the left.
fn fit_left(b: Vec<u8>, len: usize, pad: u8) -> Vec<u8> {
    if b.len() >= len {
        return b[b.len() - len..].to_vec();
    }
    let mut out = vec![pad; len - b.len()];
    out.extend(b);
    out
}

/// The signs of an edit pattern: leading positive / negative, trailing
/// positive / negative.
type Signs = [char; 4];

/// The pre-defined edit masks: pattern (S: sign) and signs.
fn mask(n: usize) -> Option<(String, Signs)> {
    let groups = |sep: char, tail: &str| {
        let mut p = String::from("II");
        for _ in 0..8 {
            p.push(sep);
            p.push_str("III");
        }
        p.push(sep);
        p + tail
    };
    let whole = |sep: char| {
        let mut p = String::from("I");
        for _ in 0..9 {
            p.push(sep);
            p.push_str("III");
        }
        p.push(sep);
        p + "IIT"
    };
    let minus = [' ', '-', ' ', ' '];
    let trailing = [' ', ' ', ' ', '-'];
    let parens = [' ', '(', ' ', ')'];
    let none = [' '; 4];
    Some(match n {
        0 => ("I".repeat(30) + "TS", trailing),
        1 => ("T".repeat(31) + "S", trailing),
        2 => (groups(',', "IIT.TT") + "S", trailing),
        3 => (groups(',', "IIT.TT") + "CR", none),
        4 => (
            "S".to_string() + &groups(',', "IIT.TT"),
            ['+', '-', ' ', ' '],
        ),
        5 => ("S".to_string() + &groups(',', "IIT.TT") + "S", parens),
        6 => ("III-TTT-TTTT".into(), none),
        7 => ("TTT-TT-TTTT".into(), none),
        8 => ("IT:TT:TT".into(), none),
        9 => ("IT/TT/TT".into(), none),
        10 => ("I".repeat(30) + "T", none),
        11 => ("T".repeat(31), none),
        12 => ("S".to_string() + &whole(','), minus),
        13 => ("S".to_string() + &whole('.'), minus),
        14 => ("S".to_string() + &whole(' ') + "S", parens),
        15 => (whole(' ') + "S", trailing),
        16 => ("S".to_string() + &whole(' '), minus),
        17 => ("S".to_string() + &whole('\''), minus),
        18 => ("S".to_string() + &groups(',', "IIT.TT"), minus),
        19 => ("S".to_string() + &groups('.', "IIT,TT"), minus),
        20 => ("S".to_string() + &groups(' ', "IIT,TT") + "S", parens),
        21 => (groups(' ', "IIT,TT") + "S", trailing),
        22 => ("S".to_string() + &groups(' ', "IIT,TT"), minus),
        23 => ("S".to_string() + &groups('\'', "IIT.TT"), minus),
        24 => ("S".to_string() + &groups('\'', "IIT,TT"), minus),
        25 => ("S".to_string() + &"I".repeat(30) + "T", minus),
        26 => ("S".to_string() + &"T".repeat(31), ['+', '-', ' ', ' ']),
        _ => return None,
    })
}

/// How a number appears in a reformatted record.
#[derive(Debug, Clone)]
pub struct Change {
    kind: Kind,
    len: Option<usize>,
}

#[derive(Debug, Clone)]
enum Kind {
    Mask(usize, Option<Signs>),
    /// `EDIT=`; an `S` at the ends is a sign only with `SIGNS=`.
    Edit(String, Option<Signs>),
    To(Fmt),
}

impl Default for Change {
    /// M0, used when a numeric field has no edit or conversion.
    fn default() -> Change {
        Change {
            kind: Kind::Mask(0, None),
            len: None,
        }
    }
}

/// Removes one pair of parentheses.
pub fn strip_parens(s: &str) -> &str {
    s.strip_prefix('(')
        .and_then(|x| x.strip_suffix(')'))
        .unwrap_or(s)
}

fn signs(s: &str) -> Signs {
    let mut out = [' '; 4];
    for (i, x) in super::sort::split_top(strip_parens(s))
        .iter()
        .take(4)
        .enumerate()
    {
        let x = x.trim();
        let c = if x.len() > 2 && x.starts_with('\'') {
            x.chars().nth(1)
        } else {
            x.chars().next()
        };
        out[i] = c.unwrap_or(' ');
    }
    out
}

impl Change {
    /// Reads the edit / conversion operands from `items[*i]` on.
    pub fn read(items: &[String], i: &mut usize) -> Result<Option<Change>, String> {
        let (mut m, mut edit, mut sign, mut to, mut len) = (None, None, None, None, None);
        while let Some(t) = items.get(*i).map(|t| t.trim()) {
            if let Some(n) = t
                .strip_prefix('M')
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|&n| n <= 26)
            {
                m = Some(n);
            } else if let Some(p) = t.strip_prefix("EDIT=") {
                let p = strip_parens(p);
                edit = Some(
                    match p.strip_prefix('\'').and_then(|q| q.strip_suffix('\'')) {
                        Some(q) => q.replace("''", "'"),
                        None => p.to_string(),
                    },
                );
            } else if let Some(s) = t.strip_prefix("SIGNS=") {
                sign = Some(signs(s));
            } else if let Some(n) = t.strip_prefix("LENGTH=") {
                len = Some(
                    strip_parens(n)
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=44).contains(n))
                        .ok_or_else(|| format!("bad {t}"))?,
                );
            } else if let Some(f) = t.strip_prefix("TO=") {
                to = Some(Self::target(strip_parens(f)).ok_or_else(|| format!("bad {t}"))?);
            } else if let Some(f) = Self::target(t) {
                to = Some(f);
            } else {
                break;
            }
            *i += 1;
        }
        let kind = match (m, edit, to) {
            (Some(n), None, None) => Kind::Mask(n, sign),
            (None, Some(p), None) => {
                let slots = p.chars().filter(|c| matches!(c, 'I' | 'T')).count();
                if slots == 0 || slots > 31 {
                    return Err(format!("bad EDIT pattern {p}"));
                }
                Kind::Edit(p, sign)
            }
            (None, None, Some(f)) => Kind::To(f),
            (None, None, None) if len.is_none() && sign.is_none() => return Ok(None),
            (None, None, None) => Kind::Mask(0, sign),
            _ => return Err("more than one of Mn, EDIT and TO".into()),
        };
        Ok(Some(Change { kind, len }))
    }

    /// The output formats of a conversion.
    fn target(s: &str) -> Option<Fmt> {
        Fmt::parse(s).filter(|f| matches!(f, Fmt::Bi | Fmt::Fi | Fmt::Pd | Fmt::Zd | Fmt::Fs))
    }

    /// The bytes of `v`, a value of up to `digits` digits.
    pub fn apply(&self, v: i128, digits: usize) -> Vec<u8> {
        let out = match &self.kind {
            Kind::To(f) => {
                let implied = match f {
                    Fmt::Bi | Fmt::Fi if digits <= 9 => 4,
                    Fmt::Bi | Fmt::Fi => 8,
                    Fmt::Pd => digits / 2 + 1,
                    Fmt::Fs => digits + 1,
                    _ => digits,
                };
                return convert(v, *f, self.len.unwrap_or(implied));
            }
            Kind::Mask(n, signs) => {
                let (pattern, own) = mask(*n).expect("mask number checked");
                edit(
                    v,
                    &specific(&pattern, *n, digits),
                    Some(signs.unwrap_or(own)),
                )
            }
            Kind::Edit(p, signs) => edit(v, p, *signs),
        };
        match self.len {
            Some(n) => fit_left(out, n, ebcdic::SPACE),
            None => out,
        }
    }
}

/// The specific pattern of a mask: its signs and the rightmost `digits`
/// digits with the characters between them.
fn specific(pattern: &str, n: usize, digits: usize) -> String {
    if (6..=9).contains(&n) {
        return pattern.to_string();
    }
    let lead = pattern.starts_with('S');
    let body: Vec<char> = pattern.chars().skip(usize::from(lead)).collect();
    let mut from = body.len();
    let mut left = digits;
    while from > 0 && left > 0 {
        from -= 1;
        if matches!(body[from], 'I' | 'T') {
            left -= 1;
        }
    }
    let mut out = String::from(if lead { "S" } else { "" });
    out.extend(&body[from..]);
    out
}

/// Edits a number: digits map to `I` (blank while insignificant) and `T`;
/// characters before the first digit float to the first digit shown,
/// those after the last digit are blank unless the value is negative.
/// `S` at either end is a sign when signs are given.
fn edit(v: i128, pattern: &str, signs: Option<Signs>) -> Vec<u8> {
    let mut p: Vec<char> = pattern.chars().collect();
    let negative = v < 0;
    let mut tail = String::new();
    let mut lead = String::new();
    if let Some([lp, ln, tp, tn]) = signs {
        if p.len() > 1 && p.last() == Some(&'S') {
            p.pop();
            tail.push(if negative { tn } else { tp });
        }
        if p.first() == Some(&'S') {
            p.remove(0);
            lead.push(if negative { ln } else { lp });
        }
    }
    let is_digit = |c: &char| matches!(c, 'I' | 'T');
    let first = p.iter().position(is_digit).unwrap_or(0);
    let last = p.iter().rposition(is_digit).unwrap_or(0);
    lead.extend(&p[..first]);
    let after: String = p[last + 1..]
        .iter()
        .map(|c| if negative { *c } else { ' ' })
        .collect();
    let slots = p.iter().filter(|c| is_digit(c)).count();
    let digits = format!("{:0>slots$}", v.unsigned_abs());
    let mut digits = digits.as_bytes()[digits.len() - slots..].iter();
    let mut body = String::new();
    for c in &p[first..=last] {
        if is_digit(c) {
            let d = *digits.next().unwrap_or(&b'0') as char;
            if body.is_empty() && d == '0' && *c == 'I' {
                continue;
            }
            body.push(d);
        } else if !body.is_empty() {
            body.push(*c);
        }
    }
    let width = lead.chars().count() + last + 1 - first;
    let shown = lead + &body;
    let out = " ".repeat(width.saturating_sub(shown.chars().count())) + &shown + &after + &tail;
    ebcdic::encode(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(s: &str) -> Change {
        let items: Vec<String> = super::super::sort::split_top(s);
        let mut i = 0;
        let c = Change::read(&items, &mut i).unwrap().unwrap();
        assert_eq!(i, items.len());
        c
    }

    fn text(s: &str, v: i128, d: usize) -> String {
        ebcdic::decode(&change(s).apply(v, d))
    }

    /// The examples of the edit masks in the Programming Guide.
    #[test]
    fn edit_masks() {
        assert_eq!(text("M0", 1234, 5), " 1234 ");
        assert_eq!(text("M0", -1, 5), "    1-");
        assert_eq!(text("M1", -123, 5), "00123-");
        assert_eq!(text("M2", 123450, 6), "1,234.50 ");
        assert_eq!(text("M2", -20, 6), "    0.20-");
        assert_eq!(text("M3", -1234, 6), "   12.34CR");
        assert_eq!(text("M3", 123456, 6), "1,234.56  ");
        assert_eq!(text("M4", 123456, 7), " +1,234.56");
        assert_eq!(text("M4", -1234567, 7), "-12,345.67");
        assert_eq!(text("M5", -1234, 6), "   (12.34)");
        assert_eq!(text("M5", -3021, 7), "    (30.21)");
        assert_eq!(text("M4", 7, 1), "+7");
        assert_eq!(text("M6", 123456, 8), "    012-3456");
        assert_eq!(text("M7", 123456, 8), "000-12-3456");
        assert_eq!(text("M8", 30553, 6), " 3:05:53");
        assert_eq!(text("M10", 0, 5), "    0");
        assert_eq!(text("M11,LENGTH=4", 3, 15), "0003");
        assert_eq!(text("M12", -12345, 7), "   -12,345");
        assert_eq!(text("M26", -1, 5), "-00001");
    }

    #[test]
    fn edit_patterns() {
        assert_eq!(text("EDIT=(TTTTT.TT)", 1234, 5), "00012.34");
        assert_eq!(text("EDIT=(II,III,IIT.TT)", 1234567, 9), "    12,345.67");
        assert_eq!(text("EDIT=(**I/ITTTCR)", 1230, 5), "  **1230  ");
        assert_eq!(text("EDIT=(**I/ITTTCR)", -41, 5), "   **041CR");
        assert_eq!(text("EDIT=(SIIT.TT),SIGNS=(+,-)", -1234, 5), " -12.34");
        assert_eq!(text("EDIT=(IIT)", 12345, 5), "345");
        assert_eq!(text("EDIT=($IIT.TT),LENGTH=5", 12345, 5), "23.45");
        assert_eq!(text("EDIT=($IIT.TT),LENGTH=10", 12345, 5), "   $123.45");
    }

    #[test]
    fn conversions() {
        assert_eq!(
            change("TO=PD,LENGTH=3").apply(-12345678, 8),
            [0x45, 0x67, 0x8D]
        );
        assert_eq!(change("PD").apply(58, 8), [0, 0, 0, 0x05, 0x8C]);
        assert_eq!(change("TO=ZD").apply(58, 3), [0xF0, 0xF5, 0xF8]);
        assert_eq!(change("TO=ZD").apply(-58, 3), [0xF0, 0xF5, 0xD8]);
        assert_eq!(
            change("TO=FI,LENGTH=6").apply(-1234, 4),
            [0xFF, 0xFF, 0xFF, 0xFF, 0xFB, 0x2E]
        );
        assert_eq!(change("TO=BI").apply(-5000, 4), [0, 0, 0x13, 0x88]);
        assert_eq!(text("TO=FS", -12, 4), "  -12");
    }

    #[test]
    fn free_form_fields() {
        let f = |s: &str, fmt| {
            let r = ebcdic::encode(s);
            Field {
                pos: 1,
                len: r.len(),
                fmt,
            }
            .number(&r)
        };
        assert_eq!(f("   -12", Fmt::Fs), -12);
        assert_eq!(f("$1,234.56-", Fmt::Uff), 123456);
        assert_eq!(f("$1,234.56-", Fmt::Sff), -123456);
        assert_eq!(f("(1,234)", Fmt::Sff), -1234);
    }
}
