//! Conversions between data types, arithmetic and comparison.

use std::cmp::Ordering;

use super::value::{self, SPACE, Value};
use super::*;
use crate::types::{MAX_DEC, arith_bit_len, operand_arith};

pub(crate) fn ebcdic_text(b: &[u8]) -> String {
    zeus_cobol::ebcdic::decode(b)
}

fn ebcdic(s: &str) -> Vec<u8> {
    zeus_cobol::ebcdic::encode(s)
}

/// The blank of a GRAPHIC (DBCS) or WIDECHAR (UTF-16) string.
pub fn wide_space(graphic: bool) -> [u8; 2] {
    if graphic { [0x40, 0x40] } else { [0x00, 0x20] }
}

/// EBCDIC characters as GRAPHIC or WIDECHAR bytes.
pub fn to_wide(s: &[u8], graphic: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 * s.len());
    if graphic {
        for &c in s {
            out.extend(if c == SPACE { [0x40, 0x40] } else { [0x42, c] });
        }
    } else {
        for c in ebcdic_text(s).chars() {
            let mut u = [0u16; 2];
            for x in c.encode_utf16(&mut u) {
                out.extend(x.to_be_bytes());
            }
        }
    }
    out
}

/// Shift-out and shift-in around the DBCS part of a mixed string.
pub const SO: u8 = 0x0E;
pub const SI: u8 = 0x0F;

/// A mixed character string as GRAPHIC: SBCS characters become their DBCS
/// equivalents ('42xx'X, the blank '4040'X) and the pairs between SO and SI
/// are kept (LRM, GRAPHIC: "SBCS characters are converted to equivalent
/// DBCS characters", the content checked as for mixed constants). None
/// when the string is not a valid mixed string: an SI outside DBCS, no SI
/// after an SO, or an odd number of bytes between them.
pub fn mixed_to_graphic(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(2 * s.len());
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            SO => {
                let end = i + 1 + s[i + 1..].iter().position(|&c| c == SI)?;
                let dbcs = &s[i + 1..end];
                if !dbcs.len().is_multiple_of(2) || dbcs.contains(&SO) {
                    return None;
                }
                out.extend_from_slice(dbcs);
                i = end + 1;
            }
            SI => return None,
            SPACE => {
                out.extend([0x40, 0x40]);
                i += 1;
            }
            c => {
                out.extend([0x42, c]);
                i += 1;
            }
        }
    }
    Some(out)
}

/// GRAPHIC or WIDECHAR bytes as EBCDIC characters (those without a
/// single-byte form: SUB, X'3F').
pub fn from_wide(b: &[u8], graphic: bool) -> Vec<u8> {
    if graphic {
        return b
            .chunks(2)
            .map(|p| match p {
                [0x40, 0x40] => SPACE,
                [0x42, c] => *c,
                _ => 0x3F,
            })
            .collect();
    }
    let units: Vec<u16> = b
        .chunks(2)
        .map(|p| u16::from_be_bytes([p[0], *p.get(1).unwrap_or(&0)]))
        .collect();
    let mut out = Vec::new();
    for c in char::decode_utf16(units) {
        match c {
            Ok(c) => {
                let e = ebcdic(&c.to_string());
                // characters the code page lacks
                if e.len() == 1 && ebcdic_text(&e).starts_with(c) {
                    out.push(e[0]);
                } else {
                    out.push(0x3F);
                }
            }
            Err(_) => out.push(0x3F),
        }
    }
    out
}

impl Machine {
    /// The arithmetic value of a value of type `from` (pictures: their
    /// numeric value; strings: the constant they hold).
    fn arith_value(&mut self, v: Value, from: &Ty, act: usize) -> R<Value> {
        match (&v, from) {
            (Value::Char(img), Ty::Pic(p)) if p.float.is_some() => {
                match p.value_float(&ebcdic_text(img)) {
                    Some(f) => Ok(Value::Float(f)),
                    None => {
                        self.conversion(img, 612, act)?;
                        Ok(Value::Float(0.0))
                    }
                }
            }
            (Value::Char(img), Ty::Pic(p)) if p.numeric => {
                let text = ebcdic_text(img);
                match p.value(&text) {
                    Some(d) => Ok(Value::fixed(d.coef, d.scale as i16, true)),
                    None => {
                        self.conversion(img, 612, act)?;
                        Ok(Value::fixed(0, 0, true))
                    }
                }
            }
            (Value::Char(s), _) => {
                let text = ebcdic_text(s);
                match value::parse_number(&text) {
                    Some(v) => Ok(v),
                    None => {
                        let repaired = self.conversion(s, 612, act)?;
                        if repaired != *s {
                            self.arith_value(Value::Char(repaired), from, act)
                        } else {
                            Ok(Value::fixed(0, 0, true))
                        }
                    }
                }
            }
            (Value::Bit(b), _) => {
                // unsigned FIXED BIN(M,0): leftmost bits beyond M dropped
                let keep = b.len().saturating_sub(64);
                Ok(Value::fixed(
                    value::bits_to_u128(&b[keep..]) as i128,
                    0,
                    false,
                ))
            }
            _ => Ok(v),
        }
    }

    /// CONVERSION: raised for an invalid character string. `code` is the
    /// condition code of Messages and Codes: 612 character to arithmetic,
    /// 615 character to bit, 618 character to picture.
    fn conversion(&mut self, src: &[u8], code: i32, act: usize) -> R<Vec<u8>> {
        let bad = src
            .iter()
            .copied()
            .find(|c| !matches!(*c, 0xF0..=0xF9 | 0x40 | 0x4B | 0x60 | 0x4E | 0xC5))
            .unwrap_or(SPACE);
        let previous = PENDING_CONV.with(|p| p.replace(Some((src.to_vec(), bad))));
        let r = if self.enabled_now(act, cond::CONVERSION) {
            self.raise(Cond::Conversion, code, act)
        } else {
            Ok(())
        };
        let repaired = PENDING_CONV
            .with(|p| p.replace(previous))
            .map(|v| v.0)
            .unwrap_or_else(|| src.to_vec());
        r.map(|()| repaired)
    }

    /// High-order digits lost on assignment: SIZE when enabled.
    fn size_check(&mut self, act: usize) -> R<()> {
        if self.enabled_now(act, cond::SIZE) {
            self.raise(Cond::Size, 340, act)?;
        }
        Ok(())
    }

    /// Converts a value of type `from` to type `to` (assignment rules).
    pub fn convert(&mut self, v: Value, from: &Ty, to: &Ty, act: usize) -> R<Value> {
        // FLOAT DECIMAL under FLOAT(DFP)
        let dfp_target = self.module.dfp && matches!(to, Ty::Float { dec: true, .. });
        if dfp_target {
            let Ty::Float { p, .. } = to else {
                unreachable!()
            };
            let v = self.arith_value(v, from, act)?;
            let Some(d) = to_dfp(&v) else {
                return err(format!("cannot convert {v:?} to FLOAT DECIMAL"));
            };
            let (d, over) = d.round(super::dfp::fmt_for(*p));
            if over && self.enabled_now(act, cond::OVERFLOW) {
                self.raise(Cond::Overflow, 300, act)?;
            }
            return Ok(Value::Dfp(d));
        }
        if let Value::Dfp(d) = &v {
            let p = match from {
                Ty::Float { p, .. } => *p,
                _ => 16,
            };
            let string_target = matches!(
                to,
                Ty::Char { .. } | Ty::Wchar { .. } | Ty::Uchar { .. } | Ty::Pic(_)
            ) && !matches!(to, Ty::Pic(pic) if pic.numeric || pic.float.is_some());
            if string_target {
                let text = Value::Char(ebcdic(&d.text(p)));
                return self.convert(text, &crate::sema::expr::char_any(), to, act);
            }
            // other targets: through the exact decimal fixed-point value, or
            // a binary double when it does not fit
            let fixed = (d.is_finite() && d.exp <= 0 && -d.exp <= 127)
                .then(|| i128::try_from(d.coef).ok())
                .flatten()
                .filter(|_| matches!(to, Ty::Fixed { .. } | Ty::Bit { .. }));
            let (v, from) = match fixed {
                Some(c) => {
                    let digits = c.to_string().len().clamp(1, 31) as u8;
                    (
                        Value::fixed(if d.neg { -c } else { c }, (-d.exp) as i16, true),
                        Ty::fixed_dec(digits.max(((-d.exp) as u8).min(31)), (-d.exp) as i16),
                    )
                }
                None => (Value::Float(d.to_f64()), Ty::Float { dec: false, p: 53 }),
            };
            return self.convert(v, &from, to, act);
        }
        // UCHAR: to another UCHAR, fitted in characters; to WIDECHAR, as
        // UTF-16; to any other type, through CHARACTER in the code page,
        // CONVERSION when a character has no representation there (LRM)
        if let Ty::Uchar { .. } = from {
            let Value::Char(b) = v else {
                return err("uchar value");
            };
            return match to {
                Ty::Uchar { len, .. } => Ok(Value::Char(match len {
                    Ext::Const(n) if to.varying() == crate::types::Var::Fixed => {
                        uchar_fit(&b, *n as usize)
                    }
                    Ext::Const(n) => uchar_take(&b, *n as usize).0,
                    _ => b,
                })),
                Ty::Wchar { graphic: false, .. } => {
                    let text = std::string::String::from_utf8_lossy(&b).into_owned();
                    let w: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
                    self.convert(
                        Value::Char(w),
                        &Ty::Wchar {
                            len: Ext::Const(0),
                            var: crate::types::Var::Varying,
                            graphic: false,
                        },
                        to,
                        act,
                    )
                }
                _ => {
                    let text = std::string::String::from_utf8_lossy(&b).into_owned();
                    let mut out = Vec::new();
                    let mut bad = false;
                    for c in text.chars() {
                        let e = ebcdic(&c.to_string());
                        if e.len() == 1 && ebcdic_text(&e).starts_with(c) {
                            out.push(e[0]);
                        } else {
                            bad = true;
                            out.push(0x3F);
                        }
                    }
                    if bad && self.enabled_now(act, cond::CONVERSION) {
                        self.raise(Cond::Conversion, 600, act)?;
                    }
                    self.convert(Value::Char(out), &crate::sema::expr::char_any(), to, act)
                }
            };
        }
        if let Ty::Uchar { len, var } = to {
            let utf8: Vec<u8> = match (v, from) {
                (Value::Char(b), Ty::Wchar { graphic: false, .. }) => {
                    let units: Vec<u16> = b
                        .chunks(2)
                        .map(|p| u16::from_be_bytes([p[0], *p.get(1).unwrap_or(&0)]))
                        .collect();
                    std::string::String::from_utf16_lossy(&units).into_bytes()
                }
                (v, _) => {
                    let Value::Char(s) =
                        self.convert(v, from, &crate::sema::expr::char_any(), act)?
                    else {
                        return err("uchar value");
                    };
                    ebcdic_text(&s).into_bytes()
                }
            };
            return Ok(Value::Char(match len {
                Ext::Const(n) if *var == crate::types::Var::Fixed => uchar_fit(&utf8, *n as usize),
                Ext::Const(n) => uchar_take(&utf8, *n as usize).0,
                _ => utf8,
            }));
        }
        // GRAPHIC and WIDECHAR: through CHARACTER unless of the same kind
        if let Ty::Wchar { graphic: fg, .. } = from {
            let same = matches!(to, Ty::Wchar { graphic, .. } if graphic == fg);
            if !same {
                let Value::Char(b) = v else {
                    return err("wide string value");
                };
                // a DBCS character without an SBCS equivalent: CONVERSION
                // (LRM, CHARACTER: "If a DBCS character cannot be translated
                // to an SBCS equivalent, the CONVERSION condition is raised")
                if *fg
                    && b.chunks(2).any(|p| !matches!(p, [0x40, 0x40] | [0x42, _]))
                    && self.enabled_now(act, cond::CONVERSION)
                {
                    self.raise(Cond::Conversion, 600, act)?;
                }
                let c = Value::Char(from_wide(&b, *fg));
                return self.convert(c, &crate::sema::expr::char_any(), to, act);
            }
        }
        // COMPLEX: by parts; to a real type, the real part; to a string,
        // re+imI
        if let Ty::Complex(ft) = from {
            let Value::Cplx(c) = v else {
                return err("complex value");
            };
            let (re, im) = *c;
            return match to {
                Ty::Complex(tt) => Ok(Value::cplx(
                    self.convert(re, ft, tt, act)?,
                    self.convert(im, ft, tt, act)?,
                )),
                Ty::Char { .. } | Ty::Wchar { .. } => {
                    let r = self.arith_text(&re, ft);
                    let i = self.arith_text(&im, ft);
                    let i = i.trim_start();
                    let sign = if i.starts_with('-') { "" } else { "+" };
                    let text = Value::Char(ebcdic(&format!("{r}{sign}{i}I")));
                    self.convert(text, &crate::sema::expr::char_any(), to, act)
                }
                _ => self.convert(re, ft, to, act),
            };
        }
        if let Ty::Complex(tt) = to {
            let re = self.convert(v, from, tt, act)?;
            let im = self.convert(Value::int(0), &Ty::fixed_bin(15, 0), tt, act)?;
            return Ok(Value::cplx(re, im));
        }
        match to {
            Ty::Wchar { len, var, graphic } => {
                let b = match (v, from) {
                    (Value::Char(b), Ty::Wchar { .. }) => b,
                    (v, _) => {
                        let Value::Char(s) =
                            self.convert(v, from, &crate::sema::expr::char_any(), act)?
                        else {
                            return err("wide string value");
                        };
                        if *graphic {
                            match mixed_to_graphic(&s) {
                                Some(g) => g,
                                None => {
                                    // not a valid mixed string: CONVERSION,
                                    // then byte by byte (the code of the
                                    // condition is not compared with z/OS)
                                    if self.enabled_now(act, cond::CONVERSION) {
                                        self.raise(Cond::Conversion, 600, act)?;
                                    }
                                    to_wide(&s, true)
                                }
                            }
                        } else {
                            to_wide(&s, false)
                        }
                    }
                };
                // fit to the length in characters
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => b.len() / 2,
                };
                let mut b = b;
                b.truncate(2 * n);
                if *var == Varying::Fixed {
                    while b.len() < 2 * n {
                        b.extend(wide_space(*graphic));
                    }
                }
                Ok(Value::Char(b))
            }
            Ty::Fixed {
                dec,
                p,
                q,
                unsigned,
            } => {
                let v = self.arith_value(v, from, act)?;
                let m = match &v {
                    Value::Fixed { m, q: fq, dec: fd } => {
                        value::convert_base(*m, *fq, *fd, *q, *dec).unwrap_or(0)
                    }
                    Value::Float(f) => {
                        let b: f64 = if *dec { 10.0 } else { 2.0 };
                        let x = f * b.powi(i32::from(*q));
                        if !x.is_finite() || x.abs() > 1e37 {
                            0
                        } else {
                            x.trunc() as i128
                        }
                    }
                    Value::Ptr(p) => i128::from(*p),
                    other => return err(format!("cannot convert {other:?} to FIXED")),
                };
                let limit: i128 = if *dec {
                    10i128.pow(u32::from(*p))
                } else {
                    1i128 << (u32::from(*p) + u32::from(*unsigned))
                };
                let m = if m.abs() >= limit || (*unsigned && m < 0) {
                    self.size_check(act)?;
                    if *dec { m % limit } else { m }
                } else {
                    m
                };
                Ok(Value::fixed(m, *q, *dec))
            }
            Ty::Float { .. } => {
                let v = self.arith_value(v, from, act)?;
                Ok(Value::Float(v.as_f64()))
            }
            Ty::Char { len, var } => {
                let s: Vec<u8> = match (&v, from) {
                    (Value::Char(s), _) => s.clone(),
                    (Value::Bit(b), _) => b.iter().map(|&x| if x { 0xF1 } else { 0xF0 }).collect(),
                    (Value::Fixed { .. } | Value::Float(_), _) => {
                        ebcdic(&self.arith_text(&v, from))
                    }
                    (Value::Ptr(p), _) => ebcdic(&format!("{p:08X}")),
                    (other, _) => return err(format!("cannot convert {other:?} to CHARACTER")),
                };
                Ok(Value::Char(fit_chars(s, *len, *var)))
            }
            Ty::Bit { len, var, .. } => {
                let b: Vec<bool> = match (&v, from) {
                    (Value::Bit(b), _) => b.clone(),
                    (Value::Char(s), Ty::Pic(p)) if p.numeric => {
                        let a = self.arith_value(v.clone(), from, act)?;
                        int_bits(&a, arith_bit_len(&p.arith()))
                    }
                    (Value::Char(s), _) => {
                        let mut out = Vec::new();
                        for &c in s {
                            match c {
                                0xF0 => out.push(false),
                                0xF1 => out.push(true),
                                _ => {
                                    self.conversion(s, 615, act)?;
                                    return Ok(Value::Bit(Vec::new()));
                                }
                            }
                        }
                        out
                    }
                    (Value::Fixed { .. } | Value::Float(_), t) => {
                        int_bits(&v, arith_bit_len(&operand_arith(t)))
                    }
                    (other, _) => return err(format!("cannot convert {other:?} to BIT")),
                };
                Ok(Value::Bit(fit_bits(b, *len, *var)))
            }
            Ty::Pic(p) => {
                if !p.numeric {
                    let s = match self.convert(v, from, &crate::sema::expr::char_any(), act)? {
                        Value::Char(s) => s,
                        _ => Vec::new(),
                    };
                    let s = fit_chars(s, Ext::Const(p.len as u32), Varying::Fixed);
                    if !p.valid_char(&ebcdic_text(&s)) {
                        self.conversion(&s, 618, act)?;
                    }
                    return Ok(Value::Char(s));
                }
                let a = p.arith();
                let v = self.convert(v, from, &a, act)?;
                if p.float.is_some() {
                    let (text, lost) = p.edit_float(v.as_f64());
                    if lost {
                        self.size_check(act)?;
                    }
                    return Ok(Value::Char(ebcdic(&text)));
                }
                let Value::Fixed { m, q, .. } = v else {
                    return err("picture value");
                };
                let (text, lost) = p.edit(zeus_decimal::Dec::new(m, q.max(0) as u32));
                if lost {
                    self.size_check(act)?;
                }
                Ok(Value::Char(ebcdic(&text)))
            }
            // an offset from or to a pointer: through the base of its area
            Ty::Offset(Some(a)) if matches!(from, Ty::Pointer) => match v {
                Value::Ptr(p) if p == NULL || p == 0 => Ok(Value::Ptr(NULL)),
                Value::Ptr(p) => Ok(Value::Ptr(p.wrapping_sub(self.area_base(*a, act)?))),
                other => err(format!("cannot convert {other:?} to OFFSET")),
            },
            Ty::Pointer if matches!(from, Ty::Offset(Some(_))) => {
                let Ty::Offset(Some(a)) = from else {
                    unreachable!()
                };
                match v {
                    Value::Ptr(o) if o == NULL => Ok(Value::Ptr(NULL)),
                    Value::Ptr(o) => Ok(Value::Ptr(self.area_base(*a, act)?.wrapping_add(o))),
                    other => err(format!("cannot convert {other:?} to POINTER")),
                }
            }
            Ty::Area(_) => match v {
                Value::Char(b) => Ok(Value::Char(b)),
                other => err(format!("cannot convert {other:?} to AREA")),
            },
            Ty::Pointer | Ty::Offset(_) => match v {
                Value::Ptr(p) => Ok(Value::Ptr(p)),
                Value::Char(s) if s.is_empty() => Ok(Value::Ptr(NULL)),
                Value::Bit(b) if b.is_empty() => Ok(Value::Ptr(NULL)),
                other => err(format!("cannot convert {other:?} to POINTER")),
            },
            _ => Ok(v),
        }
    }

    /// Arithmetic on COMPLEX operands with parts of type `ct`.
    #[allow(clippy::too_many_arguments)]
    fn complex_arith(
        &mut self,
        op: ArOp,
        x: Value,
        xt: &Ty,
        y: Value,
        yt: &Ty,
        ct: &Ty,
        act: usize,
    ) -> R<Value> {
        let rt = Ty::Complex(Box::new(ct.clone()));
        let parts = |v: Value| match v {
            Value::Cplx(c) => *c,
            v => (v, Value::int(0)),
        };
        let (a, b) = parts(self.convert(x, xt, &rt, act)?);
        let (c, d) = parts(self.convert(y, yt, &rt, act)?);
        if matches!(op, ArOp::Add | ArOp::Sub) {
            let re = self.arith(op, a, ct, c, ct, ct, act)?;
            let im = self.arith(op, b, ct, d, ct, ct, act)?;
            return Ok(Value::cplx(re, im));
        }
        let (a, b, c, d) = (a.as_f64(), b.as_f64(), c.as_f64(), d.as_f64());
        let (re, im) = match op {
            ArOp::Mul => (a * c - b * d, a * d + b * c),
            ArOp::Div => {
                let den = c * c + d * d;
                if den == 0.0 {
                    self.zero_divide(act)?;
                    (0.0, 0.0)
                } else {
                    ((a * c + b * d) / den, (b * c - a * d) / den)
                }
            }
            _ => {
                // z ** w = exp(w log z)
                let (r, t) = ((a * a + b * b).sqrt(), b.atan2(a));
                if r == 0.0 {
                    (0.0, 0.0)
                } else {
                    let (lr, li) = (r.ln(), t);
                    let (er, ei) = (c * lr - d * li, c * li + d * lr);
                    let m = er.exp();
                    (m * ei.cos(), m * ei.sin())
                }
            }
        };
        let ft = Ty::Float { dec: false, p: 53 };
        Ok(Value::cplx(
            self.convert(Value::Float(re), &ft, ct, act)?,
            self.convert(Value::Float(im), &ft, ct, act)?,
        ))
    }

    /// A FLOAT DECIMAL operation under FLOAT(DFP): exact, then rounded to
    /// the format of the result (ties to even). ** goes through binary
    /// floating point (not an IEEE decimal operation).
    fn dfp_arith(&mut self, op: ArOp, x: &Value, y: &Value, p: u8, act: usize) -> R<Value> {
        use super::dfp::Dfp;
        let f = super::dfp::fmt_for(p);
        let (Some(a), Some(b)) = (to_dfp(x), to_dfp(y)) else {
            return err("FLOAT DECIMAL operands");
        };
        let r = match op {
            ArOp::Add => a.add(b),
            ArOp::Sub => a.add(b.neg()),
            ArOp::Mul => a.mul(b),
            ArOp::Div => {
                if b.is_zero() {
                    self.zero_divide(act)?;
                    return Ok(Value::Dfp(Dfp::finite(false, 0, 0)));
                }
                a.div(b, f.digits)
            }
            ArOp::Pow => {
                let (fa, fb) = (a.to_f64(), b.to_f64());
                Some(Dfp::from_f64(if fb.fract() == 0.0 {
                    fa.powi(fb as i32)
                } else {
                    fa.powf(fb)
                }))
            }
        };
        let Some(r) = r else {
            return err(
                "FLOAT DECIMAL extended precision (more than 16 digits) under FLOAT(DFP) is not supported",
            );
        };
        let (r, over) = r.round(f);
        if over && self.enabled_now(act, cond::OVERFLOW) {
            self.raise(Cond::Overflow, 300, act)?;
        }
        Ok(Value::Dfp(r))
    }

    /// Character form of an arithmetic value.
    pub fn arith_text(&self, v: &Value, from: &Ty) -> String {
        let a = operand_arith(from);
        if let Value::Dfp(d) = v {
            let p = match &a {
                Ty::Float { p, .. } => *p,
                _ => 16,
            };
            return d.text(p);
        }
        match (v, &a) {
            (Value::Fixed { m, q, dec: true }, Ty::Fixed { p, .. }) => {
                value::fixed_dec_text(*m, *p, *q)
            }
            (Value::Fixed { m, q, dec: false }, Ty::Fixed { p, q: tq, .. }) => {
                let (dp, dq) = crate::types::bin_as_dec(*p, *tq);
                let dm = value::convert_base(*m, *q, false, dq as i16, true).unwrap_or(0);
                value::fixed_dec_text(dm, dp.clamp(1, 255) as u8, dq as i16)
            }
            (Value::Float(f), Ty::Float { dec: true, p }) => value::float_text(*f, *p),
            (Value::Float(f), Ty::Float { dec: false, p }) => value::float_text(
                *f,
                crate::types::bin_to_dec_digits(i32::from(*p)).max(1) as u8,
            ),
            (Value::Fixed { m, q, dec }, _) => {
                let (p, _) = a.precision();
                if *dec {
                    value::fixed_dec_text(*m, p.max(value::digits(*m) as u8), *q)
                } else {
                    value::fixed_dec_text(*m, 11, 0)
                }
            }
            (Value::Float(f), _) => value::float_text(*f, 6),
            _ => String::new(),
        }
    }

    /// An infix arithmetic operation with result type `rt`.
    #[allow(clippy::too_many_arguments)]
    pub fn arith(
        &mut self,
        op: ArOp,
        x: Value,
        xt: &Ty,
        y: Value,
        yt: &Ty,
        rt: &Ty,
        act: usize,
    ) -> R<Value> {
        if let Ty::Complex(ct) = rt {
            return self.complex_arith(op, x, xt, y, yt, ct, act);
        }
        let x = self.arith_value(x, xt, act)?;
        let y = self.arith_value(y, yt, act)?;
        if self.module.dfp
            && let Ty::Float { dec: true, p } = rt
        {
            return self.dfp_arith(op, &x, &y, *p, act);
        }
        match rt {
            Ty::Float { .. } => {
                let (a, b) = (x.as_f64(), y.as_f64());
                let r = match op {
                    ArOp::Add => a + b,
                    ArOp::Sub => a - b,
                    ArOp::Mul => a * b,
                    ArOp::Div => {
                        if b == 0.0 {
                            self.zero_divide(act)?;
                            return Ok(Value::Float(0.0));
                        }
                        a / b
                    }
                    ArOp::Pow => {
                        if a == 0.0 && b <= 0.0 {
                            self.raise(Cond::Error, 1550, act)?;
                            return Ok(Value::Float(0.0));
                        }
                        if matches!(y, Value::Fixed { q: 0, .. }) || b.fract() == 0.0 {
                            a.powi(b as i32)
                        } else {
                            a.powf(b)
                        }
                    }
                };
                // Floating point is hexadecimal (HFP): a normalized value is below
                // 16**63 and at least 16**-65 in magnitude (Principles of Operation).
                // The arithmetic runs in f64, so the HFP range is checked here; the
                // f64 range alone would let 1E70*1E70 pass without OVERFLOW.
                if (!r.is_finite() || r.abs() >= 16f64.powi(63))
                    && self.enabled_now(act, cond::OVERFLOW)
                {
                    self.raise(Cond::Overflow, 300, act)?;
                }
                if r != 0.0 && r.abs() < 16f64.powi(-65) && self.enabled_now(act, cond::UNDERFLOW) {
                    // LRM UNDERFLOW: the result is set to zero
                    self.raise(Cond::Underflow, 330, act)?;
                    return Ok(Value::Float(0.0));
                }
                Ok(Value::Float(r))
            }
            Ty::Fixed { dec, p, q, .. } => {
                let (Value::Fixed { m: m1, q: q1, .. }, Value::Fixed { m: m2, q: q2, .. }) =
                    (&x, &y)
                else {
                    // operands not fixed: compute in float then convert
                    let f = Value::Float(match op {
                        ArOp::Add => x.as_f64() + y.as_f64(),
                        ArOp::Sub => x.as_f64() - y.as_f64(),
                        ArOp::Mul => x.as_f64() * y.as_f64(),
                        ArOp::Div => x.as_f64() / y.as_f64(),
                        ArOp::Pow => x.as_f64().powf(y.as_f64()),
                    });
                    return self.convert(f, &Ty::Float { dec: true, p: 16 }, rt, act);
                };
                let b: i128 = if *dec { 10 } else { 2 };
                let (m, mq): (Option<i128>, i16) = match op {
                    ArOp::Add | ArOp::Sub => {
                        let s = (*q1).max(*q2);
                        let a = value::rescale(*m1, *q1, s, *dec);
                        let c = value::rescale(*m2, *q2, s, *dec);
                        let r = match (a, c) {
                            (Some(a), Some(c)) => {
                                if op == ArOp::Add {
                                    a.checked_add(c)
                                } else {
                                    a.checked_sub(c)
                                }
                            }
                            _ => None,
                        };
                        (r, s)
                    }
                    ArOp::Mul => (m1.checked_mul(*m2), q1 + q2),
                    ArOp::Div => {
                        if *m2 == 0 {
                            self.zero_divide(act)?;
                            return Ok(Value::fixed(0, *q, *dec));
                        }
                        let e = i32::from(*q) - i32::from(*q1) + i32::from(*q2);
                        let r = if e >= 0 {
                            b.checked_pow(e as u32)
                                .and_then(|f| m1.checked_mul(f))
                                .map(|n| n / m2)
                        } else {
                            b.checked_pow((-e) as u32)
                                .and_then(|f| m2.checked_mul(f))
                                .map(|d| m1 / d)
                        };
                        (r, *q)
                    }
                    ArOp::Pow => {
                        let n = y.as_i64();
                        if n < 0 {
                            let f = x.as_f64().powi(n as i32);
                            return self.convert(
                                Value::Float(f),
                                &Ty::Float { dec: true, p: 16 },
                                rt,
                                act,
                            );
                        }
                        (m1.checked_pow(n as u32), (i64::from(*q1) * n) as i16)
                    }
                };
                let Some(m) = m else {
                    if *dec {
                        self.fofl(act)?;
                    }
                    return Ok(Value::fixed(0, *q, *dec));
                };
                let m = value::rescale(m, mq, *q, *dec).unwrap_or(0);
                // FIXEDOVERFLOW: a decimal result beyond the maximum
                // precision; SIZE: beyond the result precision
                let limit = if *dec {
                    10i128.pow(u32::from(*p))
                } else {
                    1i128 << u32::from((*p).min(126))
                };
                if m.abs() >= limit {
                    if *dec {
                        if *p >= MAX_DEC || value::digits(m) > u32::from(MAX_DEC) {
                            self.fofl(act)?;
                        } else {
                            self.size_check(act)?;
                        }
                        return Ok(Value::fixed(m % limit, *q, *dec));
                    }
                    self.size_check(act)?;
                }
                Ok(Value::fixed(m, *q, *dec))
            }
            _ => err("arithmetic with a non-arithmetic result"),
        }
    }

    fn zero_divide(&mut self, act: usize) -> R<()> {
        if self.enabled_now(act, cond::ZERODIVIDE) {
            self.raise(Cond::ZeroDivide, 320, act)?;
        }
        Ok(())
    }

    fn fofl(&mut self, act: usize) -> R<()> {
        if self.enabled_now(act, cond::FIXEDOVERFLOW) {
            self.raise(Cond::FixedOverflow, 310, act)?;
        }
        Ok(())
    }

    /// Adds two arithmetic values with the language's result attributes
    /// (DO increments).
    pub fn add_values(
        &mut self,
        a: &Value,
        at: &Ty,
        b: &Value,
        bt: &Ty,
        act: usize,
    ) -> R<(Value, Ty)> {
        let ta = operand_arith(at);
        let tb = operand_arith(bt);
        let rt = crate::types::arith_result("+", &ta, &tb);
        let v = self.arith(ArOp::Add, a.clone(), at, b.clone(), bt, &rt, act)?;
        Ok((v, rt))
    }

    pub fn cmp_arith(&mut self, a: &Value, at: &Ty, b: &Value, bt: &Ty) -> R<Ordering> {
        let x = self.arith_value(a.clone(), at, 0)?;
        let y = self.arith_value(b.clone(), bt, 0)?;
        Ok(cmp_num(&x, &y))
    }

    /// Compares two values converted to a common class by the compiler.
    pub fn compare(&mut self, a: &Value, at: &Ty, b: &Value, bt: &Ty) -> R<Ordering> {
        Ok(match (a, b) {
            // UCHAR: UTF-8 bytes in order, the shorter padded with uchar
            // blanks ('20'ux)
            (Value::Char(x), Value::Char(y))
                if matches!(at, Ty::Uchar { .. }) || matches!(bt, Ty::Uchar { .. }) =>
            {
                let n = x.len().max(y.len());
                let mut x = x.clone();
                let mut y = y.clone();
                x.resize(n, 0x20);
                y.resize(n, 0x20);
                x.cmp(&y)
            }
            (Value::Char(x), Value::Char(y)) if !(at.arith().is_some() && bt.arith().is_some()) => {
                let n = x.len().max(y.len());
                let mut x = x.clone();
                let mut y = y.clone();
                x.resize(n, SPACE);
                y.resize(n, SPACE);
                x.cmp(&y)
            }
            (Value::Bit(x), Value::Bit(y)) => {
                let n = x.len().max(y.len());
                let mut x = x.clone();
                let mut y = y.clone();
                x.resize(n, false);
                y.resize(n, false);
                x.cmp(&y)
            }
            (Value::Ptr(x), Value::Ptr(y)) => x.cmp(y),
            (Value::Label(x, _), Value::Label(y, _)) => x.cmp(y),
            (Value::Entry(x, _), Value::Entry(y, _)) => x.cmp(y),
            (Value::File(x), Value::File(y)) => x.cmp(y),
            // COMPLEX: equal or not
            (Value::Cplx(x), Value::Cplx(y)) => {
                let (Some(xt), Some(yt)) = (at.complex_part(), bt.complex_part()) else {
                    return err("complex comparison");
                };
                let r = self.compare(&x.0, xt, &y.0, yt)?;
                let i = self.compare(&x.1, xt, &y.1, yt)?;
                if r == Ordering::Equal && i == Ordering::Equal {
                    Ordering::Equal
                } else {
                    Ordering::Less
                }
            }
            (Value::Dfp(_), _) | (_, Value::Dfp(_)) => {
                let a = self.arith_value(a.clone(), at, 0)?;
                let b = self.arith_value(b.clone(), bt, 0)?;
                match (to_dfp(&a), to_dfp(&b)) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    _ => return self.cmp_arith(&a, at, &b, bt),
                }
            }
            _ => return self.cmp_arith(a, at, b, bt),
        })
    }
}

/// Exact comparison of two arithmetic values.
pub fn cmp_num(x: &Value, y: &Value) -> Ordering {
    match (x, y) {
        (
            Value::Fixed {
                m: m1,
                q: q1,
                dec: d1,
            },
            Value::Fixed {
                m: m2,
                q: q2,
                dec: d2,
            },
        ) if d1 == d2 => {
            let s = (*q1).max(*q2);
            match (
                value::rescale(*m1, *q1, s, *d1),
                value::rescale(*m2, *q2, s, *d2),
            ) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => x
                    .as_f64()
                    .partial_cmp(&y.as_f64())
                    .unwrap_or(Ordering::Equal),
            }
        }
        _ => x
            .as_f64()
            .partial_cmp(&y.as_f64())
            .unwrap_or(Ordering::Equal),
    }
}

/// The integer magnitude of an arithmetic value as `n` bits.
fn int_bits(v: &Value, n: u32) -> Vec<bool> {
    let i = v.as_f64().abs().trunc();
    let mut m: u128 = if i >= 3.4e38 { u128::MAX } else { i as u128 };
    if let Value::Fixed { m: mm, q, dec } = v {
        m = (value::rescale(*mm, *q, 0, *dec).unwrap_or(0)).unsigned_abs();
    }
    (0..n)
        .rev()
        .map(|k| if k >= 128 { false } else { m >> k & 1 == 1 })
        .collect()
}

/// A character string fitted to a length: padded with blanks or
/// truncated (VARYING: truncated to the maximum).
pub fn fit_chars(mut s: Vec<u8>, len: Ext, var: Varying) -> Vec<u8> {
    match (len, var) {
        (Ext::Const(n), Varying::Fixed) => {
            s.resize(n as usize, SPACE);
            s
        }
        (Ext::Const(n), _) => {
            s.truncate(n as usize);
            s
        }
        _ => s,
    }
}

pub fn fit_bits(mut b: Vec<bool>, len: Ext, var: Varying) -> Vec<bool> {
    match (len, var) {
        (Ext::Const(n), Varying::Fixed) => {
            b.resize(n as usize, false);
            b
        }
        (Ext::Const(n), _) => {
            b.truncate(n as usize);
            b
        }
        _ => b,
    }
}

/// Byte width of the UTF-8 character starting with `lead` (an invalid lead
/// byte counts as one byte).
pub fn utf8_width(lead: u8) -> usize {
    match lead {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// The first `n` UTF-8 characters of `b` (fewer if `b` ends first) and how
/// many there are.
pub fn uchar_take(b: &[u8], n: usize) -> (Vec<u8>, usize) {
    let mut i = 0;
    let mut k = 0;
    while k < n && i < b.len() {
        let w = utf8_width(b[i]).min(b.len() - i);
        i += w;
        k += 1;
    }
    (b[..i].to_vec(), k)
}

/// The number of UTF-8 characters in `b`.
pub fn uchar_count(b: &[u8]) -> usize {
    uchar_take(b, usize::MAX).1
}

/// `b` made exactly `n` UTF-8 characters: truncated on the right, or padded
/// with uchar blanks ('20'ux) (LRM, string length conversion).
pub fn uchar_fit(b: &[u8], n: usize) -> Vec<u8> {
    let (mut out, k) = uchar_take(b, n);
    out.resize(out.len() + (n - k), 0x20);
    out
}

/// An arithmetic value as a decimal floating-point value (exact for
/// decimal fixed point; a binary double by its shortest decimal form).
pub fn to_dfp(v: &Value) -> Option<super::dfp::Dfp> {
    use super::dfp::Dfp;
    Some(match v {
        Value::Dfp(d) => *d,
        Value::Fixed { m, q, dec: true } => Dfp::finite(*m < 0, m.unsigned_abs(), -i32::from(*q)),
        Value::Fixed { m, q, dec: false } if *q <= 0 => {
            match m.checked_mul(2i128.checked_pow((-*q) as u32)?) {
                Some(x) => Dfp::finite(x < 0, x.unsigned_abs(), 0),
                None => Dfp::from_f64(v.as_f64()),
            }
        }
        Value::Fixed { m, q, dec: false } => {
            match 5i128.checked_pow(*q as u32).and_then(|f| m.checked_mul(f)) {
                // m / 2^q = m * 5^q / 10^q
                Some(x) => Dfp::finite(x < 0, x.unsigned_abs(), -i32::from(*q)),
                None => Dfp::from_f64(v.as_f64()),
            }
        }
        Value::Float(f) => Dfp::from_f64(*f),
        Value::Cplx(c) => return to_dfp(&c.0),
        _ => return None,
    })
}
