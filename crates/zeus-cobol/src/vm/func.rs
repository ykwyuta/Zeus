//! Intrinsic functions.

use zeus_decimal::{Dec, Rounding};

use super::eval::{Val, civil_from_days, days_from_civil};
use super::{Machine, RResult, err};
use crate::ebcdic;
use crate::zir::{Arg, DataType, Ex, Func};

pub(crate) fn timestamp() -> String {
    let now = crate::clock::now();
    let seconds = now.as_secs() as i64;
    let (y, m, d) = civil_from_days(seconds / 86400);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}{:02}{:02}+0000",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        now.subsec_millis() / 10
    )
}

/// Integer date (day 1 = 1601-01-01) to days since 1970-01-01.
fn int_to_unix_days(n: i64) -> i64 {
    n - 1 + days_from_civil(1601, 1, 1)
}

fn unix_days_to_int(d: i64) -> i64 {
    d - days_from_civil(1601, 1, 1) + 1
}

/// The 100-year interval ends at current_year + window (IBM LR YEAR-TO-YYYY).
fn expand_year(yy: i64, window: i64, current_year: i64) -> RResult<i64> {
    let Some(end) = current_year
        .checked_add(window)
        .filter(|y| (1700..10000).contains(y))
    else {
        return err("year window must end between 1700 and 9999");
    };
    if !(0..100).contains(&yy) {
        return err("windowed year must be between 0 and 99");
    }
    let year = end / 100 * 100 + yy;
    Ok(if year > end { year - 100 } else { year })
}

fn f(v: f64) -> RResult<Dec> {
    Dec::from_f64(v, 18)
        .map(|d| d.normalize())
        .ok_or_else(|| super::RunError("function result out of range".into()))
}

impl Machine {
    /// Whether the first argument of a U function is national (UTF-16).
    fn unicode_national(&self, cur: usize, args: &[Arg]) -> bool {
        use crate::zir::Src;
        args.first().is_some_and(|arg| match arg {
            Arg::Src(Src::National(_)) => true,
            Arg::Src(Src::Loc(loc)) => self.loc_type(cur, loc).is_national(),
            Arg::Src(Src::Func(func, args, _)) => self.function_national(cur, *func, args),
            _ => false,
        })
    }

    /// The bytes of a U function argument: national as UTF-16, others as
    /// they are stored (UTF-8 data in an alphanumeric item).
    fn unicode_bytes(&mut self, cur: usize, v: Option<&Val>, national: bool) -> RResult<Vec<u8>> {
        let Some(v) = v else { return Ok(Vec::new()) };
        if national {
            self.national_bytes(cur, v)
        } else {
            self.alnum_bytes(cur, v, 0)
        }
    }

    pub(super) fn function_national(&self, cur: usize, func: Func, args: &[Arg]) -> bool {
        use crate::zir::Src;
        func == Func::NationalOf
            || matches!(
                func,
                Func::UpperCase
                    | Func::LowerCase
                    | Func::Reverse
                    | Func::Usubstr
                    | Func::Trim
                    | Func::TrimL
                    | Func::TrimR
                    | Func::Max
                    | Func::Min
            ) && args.first().is_some_and(|arg| match arg {
                Arg::Src(Src::National(_)) => true,
                Arg::Src(Src::Loc(loc)) | Arg::All(loc) | Arg::Table { loc, .. } => {
                    self.loc_type(cur, loc).is_national()
                }
                Arg::Src(Src::Func(func, args, _)) => self.function_national(cur, *func, args),
                _ => false,
            })
    }
    fn numeric_text_arguments(
        &mut self,
        cur: usize,
        func: Func,
        args: &[Arg],
    ) -> RResult<Result<String, usize>> {
        let values = self.arg_values(cur, args)?;
        let currency = matches!(func, Func::NumValC | Func::TestNumValC);
        if values.is_empty() || values.len() > if currency { 2 } else { 1 } {
            return err("NUMVAL/TEST-NUMVAL argument count mismatch");
        }
        let text = |value: &Val| -> RResult<(String, bool)> {
            Ok(match value {
                Val::Item(ty, bytes) if ty.is_national() => {
                    let units = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect::<Vec<_>>();
                    (
                        String::from_utf16(&units).map_err(|e| super::RunError(e.to_string()))?,
                        true,
                    )
                }
                Val::Item(
                    DataType::Alphanumeric { .. } | DataType::Alphabetic { .. } | DataType::Group,
                    bytes,
                )
                | Val::Alnum(bytes) => (ebcdic::decode(bytes), false),
                _ => return err("NUMVAL requires alphanumeric or national arguments"),
            })
        };
        let (argument, national) = text(&values[0])?;
        let symbol = if let Some(value) = values.get(1) {
            let (symbol, other_national) = text(value)?;
            if national != other_national
                || symbol.starts_with(' ')
                || symbol.ends_with(' ')
                || symbol
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | ','))
            {
                return err("NUMVAL-C currency argument has an invalid class or value");
            }
            symbol
        } else {
            self.instances[cur]
                .code
                .currency_sign
                .clone()
                .unwrap_or_else(|| "$".into())
        };
        let settings = self.instances[cur].code.numeric.unwrap_or_default();
        Ok(crate::numeric::text::parse(
            &argument,
            currency.then_some(symbol.as_str()),
            self.instances[cur].code.decimal_comma,
            settings.operand_digits() as usize,
        ))
    }

    pub(super) fn numval_number(
        &mut self,
        cur: usize,
        func: Func,
        args: &[Arg],
    ) -> RResult<crate::numeric::number::Number> {
        let text = self
            .numeric_text_arguments(cur, func, args)?
            .map_err(|position| {
                super::RunError(format!("invalid NUMVAL argument at character {position}"))
            })?;
        crate::numeric::number::Number::parse(&text)
            .and_then(|n| {
                n.as_float(
                    self.instances[cur]
                        .code
                        .numeric
                        .unwrap_or_default()
                        .float_width(),
                    true,
                )
            })
            .map_err(super::RunError)
    }
    /// All values of the arguments (ALL subscripts expanded).
    fn arg_values(&mut self, cur: usize, args: &[Arg]) -> RResult<Vec<Val>> {
        let mut out = Vec::new();
        for a in args {
            match a {
                Arg::Num(e) => out.push(Val::Num(self.eval_ex(cur, e)?)),
                Arg::Src(s) => out.push(self.eval_src(cur, s)?),
                Arg::All(loc) => {
                    for l in self.all_locations(cur, loc)? {
                        out.push(self.eval_src(cur, &crate::zir::Src::Loc(l))?);
                    }
                }
                Arg::Table { loc, subs } => {
                    for loc in self.table_locations(cur, loc, subs)? {
                        out.push(self.eval_src(cur, &crate::zir::Src::Loc(loc))?);
                    }
                }
            }
        }
        Ok(out)
    }

    fn nums(&mut self, cur: usize, args: &[Arg]) -> RResult<Vec<Dec>> {
        let vals = self.arg_values(cur, args)?;
        Ok(vals.iter().map(|v| self.val_num(v)).collect())
    }

    pub(super) fn func_num(&mut self, cur: usize, func: Func, args: &[Arg]) -> RResult<Dec> {
        if self.instances[cur].code.numeric.is_some() {
            if func == Func::Random {
                return self
                    .wide_expression(cur, &Ex::Func(func, args.to_vec()), 0, false)?
                    .to_dec()
                    .ok_or_else(|| {
                        super::RunError("RANDOM result outside fixed-point range".into())
                    });
            }
            if matches!(func, Func::NumVal | Func::NumValC) {
                return self
                    .numval_number(cur, func, args)?
                    .to_dec()
                    .ok_or_else(|| {
                        super::RunError("NUMVAL result outside fixed-point range".into())
                    });
            }
            if matches!(func, Func::TestNumVal | Func::TestNumValC) {
                return Ok(Dec::from_i64(
                    self.numeric_text_arguments(cur, func, args)?
                        .err()
                        .unwrap_or(0) as i64,
                ));
            }
        }
        if self.instances[cur].code.numeric.is_some()
            && (matches!(
                func,
                Func::Sqrt
                    | Func::Log
                    | Func::Log10
                    | Func::Sin
                    | Func::Cos
                    | Func::Tan
                    | Func::Asin
                    | Func::Acos
                    | Func::Atan
            ) || self.wide_numeric_function(cur, func, args))
        {
            return self
                .wide_expression(cur, &Ex::Func(func, args.to_vec()), 0, false)?
                .to_dec()
                .ok_or_else(|| {
                    super::RunError("function result outside fixed-point range".into())
                });
        }
        let need = |v: &Vec<Dec>, n: usize| -> RResult<()> {
            if v.len() < n {
                return err(format!("function {func:?} needs {n} argument(s)"));
            }
            Ok(())
        };
        Ok(match func {
            Func::Length | Func::ByteLength => {
                let vals = self.arg_values(cur, args)?;
                let n = match vals.first() {
                    // national data: characters (two bytes each)
                    Some(Val::Item(ty, b)) if ty.is_national() && func == Func::Length => {
                        b.len() / 2
                    }
                    // UTF-8: n for PIC U(n); the characters in the data for
                    // BYTE-LENGTH items and literals (LRM, LENGTH function)
                    Some(Val::Item(DataType::Utf8 { chars }, b)) if func == Func::Length => {
                        chars.map_or_else(|| super::data::utf8_count(b), |n| n as usize)
                    }
                    Some(Val::Item(DataType::Numeric(_), b) | Val::Item(_, b)) => b.len(),
                    Some(Val::Alnum(b) | Val::All(b)) => b.len(),
                    Some(Val::NumLit(_, d)) => d.len(),
                    Some(Val::Fig(_)) => 1,
                    Some(Val::Num(_)) | None => 0,
                };
                Dec::from_i64(n as i64)
            }
            // positions and widths count bytes for UTF-8 (alphanumeric)
            // and for UTF-16 (national), except USUPPLEMENTARY and UVALID
            // of national data, which count encoding units (Language
            // Reference, ULENGTH ... UWIDTH)
            Func::Ulength | Func::Upos | Func::Uwidth | Func::Usupplementary | Func::Uvalid => {
                let national = self.unicode_national(cur, args);
                let vals = self.arg_values(cur, args)?;
                let bytes = self.unicode_bytes(cur, vals.first(), national)?;
                let unit = if national { 2 } else { 1 };
                if func == Func::Uvalid {
                    return Ok(Dec::from_i64(match unicode_chars(&bytes, national) {
                        Ok(_) => 0,
                        Err(at) => (at / unit + 1) as i64,
                    }));
                }
                let chars = unicode_chars(&bytes, national).map_err(|at| {
                    super::RunError(format!(
                        "FUNCTION {func:?}: invalid {} data at byte {}",
                        if national { "UTF-16" } else { "UTF-8" },
                        at + 1
                    ))
                })?;
                let nth = |me: &mut Self| -> RResult<Option<(usize, usize)>> {
                    let n = super::data::to_raw(me.val_num(&vals[1]), 0, false);
                    Ok(usize::try_from(n)
                        .ok()
                        .filter(|n| *n >= 1)
                        .and_then(|n| chars.get(n - 1).copied()))
                };
                Dec::from_i64(match func {
                    Func::Ulength => chars.len() as i64,
                    Func::Upos => nth(self)?.map_or(0, |(at, _)| at as i64 + 1),
                    Func::Uwidth => nth(self)?.map_or(0, |(_, w)| w as i64),
                    _ => chars
                        .iter()
                        .find(|(_, w)| *w == 4)
                        .map_or(0, |(at, _)| (at / unit) as i64 + 1),
                })
            }
            Func::Ord => {
                let vals = self.arg_values(cur, args)?;
                let b = match vals.first() {
                    Some(v) => self.alnum_bytes(cur, v, 1)?,
                    None => vec![0],
                };
                let coll = self.instances[cur].code.collating.clone();
                let w = match coll {
                    Some(c) => c[b[0] as usize] as i64,
                    None => b[0] as i64,
                };
                Dec::from_i64(w + 1)
            }
            Func::OrdMax | Func::OrdMin => {
                let vals = self.arg_values(cur, args)?;
                if vals.is_empty() {
                    return err("ORD-MAX/ORD-MIN requires an argument");
                }
                let numeric = vals.iter().all(|v| {
                    matches!(
                        v,
                        Val::Num(_) | Val::NumLit(..) | Val::Item(DataType::Numeric(_), _)
                    )
                });
                let mut best = 0usize;
                for i in 1..vals.len() {
                    let ord = if numeric {
                        self.val_num(&vals[i]).cmp(&self.val_num(&vals[best]))
                    } else if matches!(&vals[0], Val::Item(ty, _) if ty.is_national()) {
                        cmp_national(
                            &self.national_bytes(cur, &vals[i])?,
                            &self.national_bytes(cur, &vals[best])?,
                        )
                    } else {
                        let a = self.alnum_bytes(cur, &vals[i], 0)?;
                        let b = self.alnum_bytes(cur, &vals[best], 0)?;
                        let coll = self.instances[cur].code.collating.clone();
                        cmp_padded(&a, &b, coll.as_deref())
                    };
                    let better = if func == Func::OrdMax {
                        ord == std::cmp::Ordering::Greater
                    } else {
                        ord == std::cmp::Ordering::Less
                    };
                    if better {
                        best = i;
                    }
                }
                Dec::from_i64(best as i64 + 1)
            }
            Func::TestNumVal | Func::TestNumValC => {
                let vals = self.arg_values(cur, args)?;
                let b = match vals.first() {
                    Some(v) => self.alnum_bytes(cur, v, 0)?,
                    None => vec![],
                };
                let s: String = ebcdic::decode_latin1(&b)
                    .iter()
                    .map(|&c| c as char)
                    .collect();
                Dec::from_i64(test_numval(&s, func == Func::TestNumValC) as i64)
            }
            Func::NumVal | Func::NumValC => {
                let vals = self.arg_values(cur, args)?;
                let b = match vals.first() {
                    Some(v) => self.alnum_bytes(cur, v, 0)?,
                    None => vec![],
                };
                let s: String = ebcdic::decode_latin1(&b)
                    .iter()
                    .map(|&c| c as char)
                    .collect();
                numval(&s, func == Func::NumValC)
            }
            Func::Random => {
                // a linear congruential generator: RANDOM(seed) starts a
                // sequence, RANDOM continues it
                let v = self.nums(cur, args)?;
                if let Some(seed) = v.first() {
                    let seed = seed
                        .rescale(0, zeus_decimal::Rounding::Truncate)
                        .map_or(0, |d| d.coef) as u64;
                    self.random = seed ^ 0x0005_DEEC_E66D;
                }
                self.random = self
                    .random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let x = (self.random >> 11) as f64 / (1u64 << 53) as f64;
                Dec::from_f64(x, 18).unwrap_or(Dec::ZERO)
            }
            Func::Max | Func::Min => {
                let v = self.nums(cur, args)?;
                need(&v, 1)?;
                let it = v.iter().copied();
                if func == Func::Max {
                    it.max().unwrap()
                } else {
                    it.min().unwrap()
                }
            }
            Func::NumValF | Func::TestNumValF => {
                let vals = self.arg_values(cur, args)?;
                let s = self.text_arg(cur, vals.first())?;
                if func == Func::TestNumValF {
                    Dec::from_i64(super::func6::test_numval_f(&s) as i64)
                } else {
                    super::func6::numval_f(&s)?
                }
            }
            Func::IntegerOfFormattedDate
            | Func::SecondsFromFormattedTime
            | Func::TestFormattedDatetime => {
                let vals = self.arg_values(cur, args)?;
                let format = self.text_arg(cur, vals.first())?;
                let text = self.text_arg(cur, vals.get(1))?;
                match func {
                    Func::IntegerOfFormattedDate => {
                        Dec::from_i64(super::func6::integer_of_formatted_date(&format, &text)?)
                    }
                    Func::SecondsFromFormattedTime => {
                        super::func6::seconds_from_formatted_time(&format, &text)?
                    }
                    _ => Dec::from_i64(super::func6::test_formatted_datetime(&format, &text)?),
                }
            }
            _ => {
                let v = self.nums(cur, args)?;
                numeric_function(func, &v)?
            }
        })
    }

    /// The text of an alphanumeric argument (EBCDIC decoded).
    fn text_arg(&mut self, cur: usize, v: Option<&Val>) -> RResult<String> {
        let b = match v {
            Some(v) => self.alnum_bytes(cur, v, 0)?,
            None => vec![],
        };
        Ok(ebcdic::decode_latin1(&b)
            .iter()
            .map(|&c| c as char)
            .collect())
    }

    pub(super) fn func_alnum(&mut self, cur: usize, func: Func, args: &[Arg]) -> RResult<Vec<u8>> {
        let vals = self.arg_values(cur, args)?;
        let national = self.function_national(cur, func, args);
        Ok(match func {
            // the code page: the second argument (a CCSID), else the
            // program's
            Func::NationalOf | Func::DisplayOf => {
                // CCSID 1208 is UTF-8; it is also the source code page of
                // NATIONAL-OF for a UTF-8 argument when argument-2 is
                // omitted (LRM, NATIONAL-OF and DISPLAY-OF)
                let ccsid = match vals.get(1) {
                    Some(v) => Some(super::data::to_raw(self.val_num(v), 0, false)),
                    None => None,
                };
                let utf8_arg = matches!(vals.first(), Some(Val::Item(DataType::Utf8 { .. }, _)));
                if ccsid == Some(1208) || (ccsid.is_none() && utf8_arg && func == Func::NationalOf)
                {
                    return Ok(match (func, vals.first()) {
                        (Func::NationalOf, Some(Val::Item(DataType::Utf8 { .. }, b))) => {
                            super::data::national_of_utf8(b)
                        }
                        (Func::NationalOf, Some(v)) => {
                            super::data::national_of_utf8(&self.alnum_bytes(cur, v, 0)?)
                        }
                        (Func::DisplayOf, Some(v)) => self.utf8_bytes(cur, v)?,
                        _ => vec![],
                    });
                }
                let cp = match vals.get(1) {
                    Some(v) => {
                        let c = super::data::to_raw(self.val_num(v), 0, false);
                        crate::codepage::get(c as u32)
                            .ok_or_else(|| super::RunError(format!("CCSID {c} is not supported")))?
                    }
                    None => crate::codepage::active(),
                };
                match (func, vals.first()) {
                    (Func::NationalOf, Some(Val::Item(ty, b))) if ty.is_national() => b.clone(),
                    (Func::NationalOf, Some(Val::Item(DataType::Dbcs, b))) => {
                        super::data::utf16(&cp.decode_dbcs(b))
                    }
                    (Func::NationalOf, Some(v)) => {
                        let b = self.alnum_bytes(cur, v, 0)?;
                        super::data::utf16(&cp.decode(&b))
                    }
                    (Func::DisplayOf, Some(v)) => {
                        let b = self.national_bytes(cur, v)?;
                        cp.encode(&super::data::from_utf16(&b))
                    }
                    _ => vec![],
                }
            }
            Func::HexOf | Func::BitOf => {
                // the bytes of the argument as stored, whatever its category
                let b = match vals.first() {
                    Some(Val::Item(_, b)) => b.clone(),
                    Some(v) => self.alnum_bytes(cur, v, 0)?,
                    None => vec![],
                };
                ebcdic::encode(&if func == Func::HexOf {
                    super::func6::hex_of(&b)
                } else {
                    super::func6::bit_of(&b)
                })
            }
            Func::HexToChar | Func::BitToChar => {
                let s = self.text_arg(cur, vals.first())?;
                if func == Func::HexToChar {
                    super::func6::hex_to_char(&s)?
                } else {
                    super::func6::bit_to_char(&s)?
                }
            }
            Func::FormattedCurrentDate => {
                // the clock CURRENT-DATE uses (UTC, offset +0000)
                let format = self.text_arg(cur, vals.first())?;
                let now = crate::clock::now();
                let secs = now.as_secs() as i64;
                let date = unix_days_to_int(secs.div_euclid(86400));
                let seconds = Dec::new(
                    i128::from(secs.rem_euclid(86400) as i32) * 1000
                        + i128::from(now.subsec_millis()),
                    3,
                );
                ebcdic::encode(&super::func6::formatted_datetime(&format, date, seconds)?)
            }
            Func::FormattedDate | Func::FormattedTime | Func::FormattedDatetime => {
                let format = self.text_arg(cur, vals.first())?;
                let num =
                    |m: &Self, i: usize| vals.get(i).map(|v| m.val_num(v)).unwrap_or(Dec::ZERO);
                let int = |d: Dec| {
                    d.rescale(0, Rounding::Truncate)
                        .map_or(0, |x| x.coef as i64)
                };
                ebcdic::encode(&match func {
                    Func::FormattedDate => {
                        super::func6::formatted_date(&format, int(num(self, 1)))?
                    }
                    Func::FormattedTime => super::func6::formatted_time(&format, num(self, 1))?,
                    _ => {
                        super::func6::formatted_datetime(&format, int(num(self, 1)), num(self, 2))?
                    }
                })
            }
            Func::Char => {
                let n = vals.first().map(|v| self.val_num(v)).unwrap_or(Dec::ZERO);
                let n = super::data::to_raw(n, 0, false);
                let w = (n - 1).clamp(0, 255) as u16;
                // the character at ordinal position n of the program
                // collating sequence
                let b = match &self.instances[cur].code.collating {
                    Some(c) => (0..=255u8).find(|&b| c[b as usize] == w).unwrap_or(w as u8),
                    None => w as u8,
                };
                vec![b]
            }
            Func::Trim | Func::TrimL | Func::TrimR => {
                let b = match vals.first() {
                    Some(v) if national => self.national_bytes(cur, v)?,
                    Some(v) => self.alnum_bytes(cur, v, 0)?,
                    None => vec![],
                };
                let mode = match vals.get(1) {
                    Some(v) => self.alnum_bytes(cur, v, 0)?.first().copied(),
                    None => None,
                };
                let (lead, trail) = match (func, mode) {
                    (Func::TrimL, _) | (_, Some(0xD3)) => (true, false), // L
                    (Func::TrimR, _) | (_, Some(0xE3)) => (false, true), // T
                    _ => (true, true),
                };
                let width = if national { 2 } else { 1 };
                let space: &[u8] = if national {
                    &[0, 0x20]
                } else {
                    &[ebcdic::SPACE]
                };
                let s = if lead {
                    b.chunks_exact(width)
                        .position(|c| c != space)
                        .map_or(b.len(), |i| i * width)
                } else {
                    0
                };
                let e = if trail {
                    b.chunks_exact(width)
                        .rposition(|c| c != space)
                        .map_or(s, |i| (i + 1) * width)
                } else {
                    b.len()
                };
                // all spaces: a zero-length value (CardDemo tests
                // FUNCTION LENGTH(FUNCTION TRIM(x)) = 0 for blank fields)
                if s >= e { Vec::new() } else { b[s..e].to_vec() }
            }
            Func::UpperCase | Func::LowerCase | Func::Reverse => {
                if national && func != Func::Reverse {
                    let bytes = self.national_bytes(cur, &vals[0])?;
                    let units = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_be_bytes([b[0], b[1]]));
                    let mut output = Vec::with_capacity(bytes.len());
                    for character in char::decode_utf16(units) {
                        let character = character.map_err(|_| {
                            super::RunError("case conversion requires valid UTF-16".into())
                        })?;
                        let mapped = super::unicode_case::map(character, func == Func::UpperCase);
                        let mut buffer = [0; 2];
                        for unit in mapped.encode_utf16(&mut buffer) {
                            output.extend_from_slice(&unit.to_be_bytes());
                        }
                    }
                    return Ok(output);
                }
                if national && func == Func::Reverse {
                    let bytes = self.national_bytes(cur, &vals[0])?;
                    let units = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_be_bytes([b[0], b[1]]))
                        .collect::<Vec<_>>();
                    let mut characters = Vec::new();
                    let mut index = 0;
                    while index < units.len() {
                        let paired = (0xD800..=0xDBFF).contains(&units[index])
                            && units
                                .get(index + 1)
                                .is_some_and(|u| (0xDC00..=0xDFFF).contains(u));
                        let end = index + if paired { 2 } else { 1 };
                        characters.push(&units[index..end]);
                        index = end;
                    }
                    return Ok(characters
                        .into_iter()
                        .rev()
                        .flat_map(|c| c.iter().flat_map(|u| u.to_be_bytes()))
                        .collect());
                }
                let mut b = match vals.first() {
                    Some(v) => self.alnum_bytes(cur, v, 0)?,
                    None => vec![],
                };
                match func {
                    Func::Reverse => b.reverse(),
                    Func::UpperCase => {
                        for x in &mut b {
                            if matches!(*x, 0x81..=0x89 | 0x91..=0x99 | 0xA2..=0xA9) {
                                *x += 0x40;
                            }
                        }
                    }
                    _ => {
                        for x in &mut b {
                            if matches!(*x, 0xC1..=0xC9 | 0xD1..=0xD9 | 0xE2..=0xE9) {
                                *x -= 0x40;
                            }
                        }
                    }
                }
                b
            }
            Func::WhenCompiled => ebcdic::encode(self.compilation_time(cur).ok_or_else(|| {
                super::RunError(
                    "WHEN-COMPILED is unavailable in this legacy module; recompile the source"
                        .into(),
                )
            })?),
            Func::WhenCompiledRegister => {
                let t = self
                    .compilation_time(cur)
                    .filter(|s| s.len() == 21 && s.is_ascii())
                    .ok_or_else(|| {
                        super::RunError(
                            "WHEN-COMPILED timestamp unavailable; recompile the source".into(),
                        )
                    })?;
                ebcdic::encode(&format!(
                    "{}/{}/{}{}.{}.{}",
                    &t[4..6],
                    &t[6..8],
                    &t[2..4],
                    &t[8..10],
                    &t[10..12],
                    &t[12..14]
                ))
            }
            // a version 4 UUID in lower-case hexadecimal (Language Reference,
            // UUID4: "4ed161b5-0d3c-4f06-8381-5f14678e13da"); random bits from a
            // generator seeded by the clock, so runs differ as on z/OS
            Func::Uuid4 => ebcdic::encode(&uuid4()),
            // USUBSTR(a, n, m): m characters from the nth
            Func::Usubstr => {
                let bytes = self.unicode_bytes(cur, vals.first(), national)?;
                let chars = unicode_chars(&bytes, national).map_err(|at| {
                    super::RunError(format!("FUNCTION USUBSTR: invalid data at byte {}", at + 1))
                })?;
                let n = super::data::to_raw(self.val_num(&vals[1]), 0, false);
                let m = super::data::to_raw(self.val_num(&vals[2]), 0, false);
                if n < 1 || m < 0 || (n + m - 1) as usize > chars.len() {
                    return Err(super::RunError(
                        "FUNCTION USUBSTR: the substring is outside the argument".into(),
                    ));
                }
                if m == 0 {
                    Vec::new()
                } else {
                    let (start, _) = chars[n as usize - 1];
                    let (last, w) = chars[(n + m - 2) as usize];
                    bytes[start..last + w].to_vec()
                }
            }
            Func::CurrentDate => {
                let now = crate::clock::now().as_secs_f64();
                let days = (now / 86400.0).floor() as i64;
                let secs = now - days as f64 * 86400.0;
                let (y, m, d) = civil_from_days(days);
                let h = (secs / 3600.0) as i64;
                let mi = ((secs % 3600.0) / 60.0) as i64;
                let s = (secs % 60.0) as i64;
                let hs = ((secs * 100.0) as i64) % 100;
                let text = format!("{y:04}{m:02}{d:02}{h:02}{mi:02}{s:02}{hs:02}+0000");
                ebcdic::encode(&text)
            }
            Func::Max | Func::Min => {
                let mut best: Option<Vec<u8>> = None;
                for v in &vals {
                    let b = if national {
                        self.national_bytes(cur, v)?
                    } else {
                        self.alnum_bytes(cur, v, 0)?
                    };
                    best = Some(match best {
                        None => b,
                        Some(p) => {
                            let coll = self.instances[cur].code.collating.clone();
                            let o = if national {
                                cmp_national(&b, &p)
                            } else {
                                cmp_padded(&b, &p, coll.as_deref())
                            };
                            if (func == Func::Max && o == std::cmp::Ordering::Greater)
                                || (func == Func::Min && o == std::cmp::Ordering::Less)
                            {
                                b
                            } else {
                                p
                            }
                        }
                    });
                }
                best.unwrap_or_default()
            }
            other => {
                let n = self.func_num(cur, other, args)?;
                ebcdic::encode(&n.to_string())
            }
        })
    }
}

/// Compares two alphanumeric values (the shorter padded with spaces) in
/// the program collating sequence.
fn cmp_padded(a: &[u8], b: &[u8], coll: Option<&[u16]>) -> std::cmp::Ordering {
    let w = |c: u8| coll.map_or(c as u16, |t| t[c as usize]);
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(ebcdic::SPACE);
        let y = b.get(i).copied().unwrap_or(ebcdic::SPACE);
        if w(x) != w(y) {
            return w(x).cmp(&w(y));
        }
    }
    std::cmp::Ordering::Equal
}

fn cmp_national(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let units = |bytes: &[u8]| {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect::<Vec<_>>()
    };
    let mut a = units(a);
    let mut b = units(b);
    let length = a.len().max(b.len());
    a.resize(length, 0x20);
    b.resize(length, 0x20);
    a.cmp(&b)
}

/// TEST-NUMVAL / TEST-NUMVAL-C: 0 when `s` is a valid argument of
/// NUMVAL (NUMVAL-C), otherwise the position of the first character in
/// error (the length plus one when the string ends too early).
fn test_numval(s: &str, currency: bool) -> usize {
    let c: Vec<char> = s.chars().collect();
    let n = c.len();
    let mut i = 0;
    let skip = |i: &mut usize| {
        while *i < n && c[*i] == ' ' {
            *i += 1;
        }
    };
    skip(&mut i);
    let mut sign = false;
    if i < n && (c[i] == '+' || c[i] == '-') {
        sign = true;
        i += 1;
        skip(&mut i);
    }
    if currency && i < n && c[i] == '$' {
        i += 1;
        skip(&mut i);
        if !sign && i < n && (c[i] == '+' || c[i] == '-') {
            sign = true;
            i += 1;
            skip(&mut i);
        }
    }
    let mut digits = 0;
    let mut point = false;
    while i < n {
        match c[i] {
            '0'..='9' => digits += 1,
            '.' if !point => point = true,
            ',' if currency && !point => {}
            _ => break,
        }
        i += 1;
    }
    if digits == 0 {
        return if i >= n { n + 1 } else { i + 1 };
    }
    skip(&mut i);
    if !sign && i < n {
        let rest: String = c[i..].iter().collect::<String>().to_ascii_uppercase();
        if c[i] == '+' || c[i] == '-' {
            i += 1;
        } else if rest.starts_with("CR") || rest.starts_with("DB") {
            i += 2;
        }
        skip(&mut i);
    }
    if i < n { i + 1 } else { 0 }
}

fn numval(s: &str, currency: bool) -> Dec {
    let t = s.trim();
    let mut neg = false;
    let mut digits = String::new();
    for c in t.chars() {
        match c {
            '-' => neg = true,
            '0'..='9' | '.' => digits.push(c),
            'C' | 'D' | 'R' | 'B' => {
                if t.ends_with("CR") || t.ends_with("DB") {
                    neg = true;
                }
            }
            ',' if currency => {}
            '$' if currency => {}
            _ => {}
        }
    }
    let v = Dec::parse(&digits).unwrap_or(Dec::ZERO);
    if neg { -v } else { v }
}

fn numeric_function(func: Func, v: &[Dec]) -> RResult<Dec> {
    let a = |i: usize| -> RResult<Dec> {
        v.get(i)
            .copied()
            .ok_or_else(|| super::RunError(format!("function {func:?}: missing argument")))
    };
    let int = |d: Dec| {
        d.rescale(0, Rounding::Truncate)
            .map(|x| x.coef as i64)
            .unwrap_or(0)
    };
    Ok(match func {
        Func::Abs => a(0)?.abs(),
        Func::SecondsPastMidnight => {
            // the clock CURRENT-DATE uses (UTC, offset +0000)
            let now = crate::clock::now();
            Dec::new(
                i128::from(now.as_secs() % 86400) * 100 + i128::from(now.subsec_millis() / 10),
                2,
            )
        }
        Func::E => super::func6::constant(false),
        Func::Pi => super::func6::constant(true),
        Func::Exp => f(a(0)?.to_f64().exp())?,
        Func::Exp10 => f(10f64.powf(a(0)?.to_f64()))?,
        Func::Sign => Dec::from_i64(match a(0)? {
            x if x.is_zero() => 0,
            x if x.coef < 0 => -1,
            _ => 1,
        }),
        Func::TestDateYyyymmdd => Dec::from_i64(super::func6::test_date(int(a(0)?))),
        Func::TestDayYyyyddd => Dec::from_i64(super::func6::test_day(int(a(0)?))),
        Func::CombinedDatetime => super::func6::combined(a(0)?, a(1)?)?,
        Func::Sqrt => f(a(0)?.to_f64().sqrt())?,
        Func::Sin => f(a(0)?.to_f64().sin())?,
        Func::Cos => f(a(0)?.to_f64().cos())?,
        Func::Tan => f(a(0)?.to_f64().tan())?,
        Func::Asin => f(a(0)?.to_f64().asin())?,
        Func::Acos => f(a(0)?.to_f64().acos())?,
        Func::Atan => f(a(0)?.to_f64().atan())?,
        Func::Log => f(a(0)?.to_f64().ln())?,
        Func::Log10 => f(a(0)?.to_f64().log10())?,
        Func::Factorial => {
            let n = int(a(0)?);
            let mut r = Dec::new(1, 0);
            for i in 2..=n {
                r = r
                    .checked_mul(Dec::from_i64(i))
                    .ok_or_else(|| super::RunError("FACTORIAL overflow".into()))?;
            }
            r
        }
        Func::Integer => {
            let x = a(0)?;
            let t = x.rescale(0, Rounding::Truncate).unwrap_or(x);
            if x < t {
                t.checked_sub(Dec::new(1, 0)).unwrap()
            } else {
                t
            }
        }
        Func::IntegerPart => a(0)?.rescale(0, Rounding::Truncate).unwrap_or(Dec::ZERO),
        Func::Mod => {
            let (x, y) = (a(0)?, a(1)?);
            if y.is_zero() {
                return err("MOD by zero");
            }
            let q = numeric_function(
                Func::Integer,
                &[x.checked_div(y, 20, Rounding::Truncate).unwrap()],
            )?;
            x.checked_sub(y.checked_mul(q).unwrap()).unwrap()
        }
        Func::Rem => {
            let (x, y) = (a(0)?, a(1)?);
            if y.is_zero() {
                return err("REM by zero");
            }
            let q = x.checked_div(y, 0, Rounding::Truncate).unwrap();
            x.checked_sub(y.checked_mul(q).unwrap()).unwrap()
        }
        Func::Sum => v
            .iter()
            .try_fold(Dec::ZERO, |acc, x| acc.checked_add(*x))
            .unwrap_or(Dec::ZERO),
        Func::Mean => {
            let s = numeric_function(Func::Sum, v)?;
            s.checked_div(Dec::from_i64(v.len().max(1) as i64), 20, Rounding::Truncate)
                .unwrap()
                .normalize()
        }
        Func::Midrange => {
            let mx = *v.iter().max().unwrap_or(&Dec::ZERO);
            let mn = *v.iter().min().unwrap_or(&Dec::ZERO);
            mx.checked_add(mn)
                .unwrap()
                .checked_div(Dec::from_i64(2), 20, Rounding::Truncate)
                .unwrap()
                .normalize()
        }
        Func::Range => {
            let mx = *v.iter().max().unwrap_or(&Dec::ZERO);
            let mn = *v.iter().min().unwrap_or(&Dec::ZERO);
            mx.checked_sub(mn).unwrap()
        }
        Func::Median => {
            let mut s = v.to_vec();
            s.sort();
            let n = s.len();
            if n == 0 {
                Dec::ZERO
            } else if n % 2 == 1 {
                s[n / 2]
            } else {
                s[n / 2 - 1]
                    .checked_add(s[n / 2])
                    .unwrap()
                    .checked_div(Dec::from_i64(2), 20, Rounding::Truncate)
                    .unwrap()
                    .normalize()
            }
        }
        Func::Variance | Func::StandardDeviation => {
            let n = v.len().max(1) as f64;
            let mean = v.iter().map(|x| x.to_f64()).sum::<f64>() / n;
            let var = v.iter().map(|x| (x.to_f64() - mean).powi(2)).sum::<f64>() / n;
            if func == Func::Variance {
                f(var)?
            } else {
                f(var.sqrt())?
            }
        }
        Func::Annuity => {
            let (r, n) = (a(0)?.to_f64(), a(1)?.to_f64());
            if r == 0.0 {
                f(1.0 / n)?
            } else {
                f(r / (1.0 - (1.0 + r).powf(-n)))?
            }
        }
        Func::PresentValue => {
            let r = a(0)?.to_f64();
            let mut pv = 0.0;
            for (i, x) in v[1..].iter().enumerate() {
                pv += x.to_f64() / (1.0 + r).powi(i as i32 + 1);
            }
            f(pv)?
        }
        Func::Random => {
            // deterministic linear congruential generator
            let seed = v.first().map(|x| int(*x)).unwrap_or(0) as u64;
            let x = (seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407)
                >> 11) as f64
                / (1u64 << 53) as f64;
            f(x)?
        }
        Func::IntegerOfDate => {
            let n = int(a(0)?);
            let (y, m, d) = (n / 10000, n / 100 % 100, n % 100);
            Dec::from_i64(unix_days_to_int(days_from_civil(y, m, d)))
        }
        Func::IntegerOfDay => {
            let n = int(a(0)?);
            let (y, doy) = (n / 1000, n % 1000);
            Dec::from_i64(unix_days_to_int(days_from_civil(y, 1, 1)) + doy - 1)
        }
        Func::DateOfInteger => {
            let (y, m, d) = civil_from_days(int_to_unix_days(int(a(0)?)));
            Dec::from_i64(y * 10000 + m * 100 + d)
        }
        Func::DayOfInteger => {
            let days = int_to_unix_days(int(a(0)?));
            let (y, _, _) = civil_from_days(days);
            Dec::from_i64(y * 1000 + days - days_from_civil(y, 1, 1) + 1)
        }
        Func::DateToYyyymmdd | Func::DayToYyyyddd | Func::YearToYyyy => {
            let x = int(a(0)?);
            let window = v.get(1).map(|w| int(*w)).unwrap_or(50);
            let now = crate::clock::now();
            let cur_year = civil_from_days((now.as_secs() / 86400) as i64).0;
            let (yy, rest, mult) = match func {
                Func::DateToYyyymmdd => (x / 10000, x % 10000, 10000),
                Func::DayToYyyyddd => (x / 1000, x % 1000, 1000),
                _ => (x, 0, 1),
            };
            let y = expand_year(yy, window, cur_year)?;
            Dec::from_i64(y * mult + rest)
        }
        _ => return err(format!("function {func:?} is not supported yet")),
    })
}

/// The characters of UTF-8 (Language Reference, table 75) or UTF-16 (table
/// 76) data as (byte offset, width in bytes); Err(byte offset) at the first
/// invalid element.
fn unicode_chars(b: &[u8], national: bool) -> Result<Vec<(usize, usize)>, usize> {
    let mut out = Vec::new();
    let mut i = 0;
    if national {
        while i + 1 < b.len() {
            let u = u16::from_be_bytes([b[i], b[i + 1]]);
            match u {
                0xD800..=0xDBFF => {
                    let next = b
                        .get(i + 2..i + 4)
                        .map(|p| u16::from_be_bytes([p[0], p[1]]));
                    if !next.is_some_and(|n| (0xDC00..=0xDFFF).contains(&n)) {
                        return Err(i);
                    }
                    out.push((i, 4));
                    i += 4;
                }
                0xDC00..=0xDFFF => return Err(i),
                _ => {
                    out.push((i, 2));
                    i += 2;
                }
            }
        }
        if i < b.len() {
            return Err(i);
        }
        return Ok(out);
    }
    let cont = |k: usize, lo: u8, hi: u8| b.get(k).is_some_and(|c| (lo..=hi).contains(c));
    while i < b.len() {
        let c = b[i];
        let w = match c {
            0x00..=0x7F => 1,
            0xC2..=0xDF if cont(i + 1, 0x80, 0xBF) => 2,
            0xE0 if cont(i + 1, 0xA0, 0xBF) && cont(i + 2, 0x80, 0xBF) => 3,
            0xE1..=0xEC | 0xEE..=0xEF if cont(i + 1, 0x80, 0xBF) && cont(i + 2, 0x80, 0xBF) => 3,
            0xED if cont(i + 1, 0x80, 0x9F) && cont(i + 2, 0x80, 0xBF) => 3,
            0xF0 if cont(i + 1, 0x90, 0xBF)
                && cont(i + 2, 0x80, 0xBF)
                && cont(i + 3, 0x80, 0xBF) =>
            {
                4
            }
            0xF1..=0xF3
                if cont(i + 1, 0x80, 0xBF)
                    && cont(i + 2, 0x80, 0xBF)
                    && cont(i + 3, 0x80, 0xBF) =>
            {
                4
            }
            0xF4 if cont(i + 1, 0x80, 0x8F)
                && cont(i + 2, 0x80, 0xBF)
                && cont(i + 3, 0x80, 0xBF) =>
            {
                4
            }
            _ => return Err(i),
        };
        out.push((i, w));
        i += w;
    }
    Ok(out)
}

/// A version 4 UUID: 122 random bits, version 4, variant 10. The generator
/// is seeded from the clock, so runs differ (shared with PL/I UUID4).
pub fn uuid4() -> String {
    use std::cell::Cell;
    thread_local! {
        static STATE: Cell<u64> = const { Cell::new(0) };
    }
    let next = || {
        STATE.with(|s| {
            let mut x = s.get();
            if x == 0 {
                let t = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                x = ((t.as_nanos() as u64) ^ (u64::from(std::process::id()) << 32)) | 1;
            }
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.set(x);
            x
        })
    };
    let mut r = [0u8; 16];
    r[..8].copy_from_slice(&next().to_be_bytes());
    r[8..].copy_from_slice(&next().to_be_bytes());
    r[6] = (r[6] & 0x0f) | 0x40;
    r[8] = (r[8] & 0x3f) | 0x80;
    let h: String = r.iter().map(|c| format!("{c:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ibm_year_to_yyyy_reference_examples_and_window_boundaries() {
        assert_eq!(expand_year(4, 23, 1995).unwrap(), 2004);
        assert_eq!(expand_year(4, -15, 1995).unwrap(), 1904);
        assert_eq!(expand_year(98, 23, 2008).unwrap(), 1998);
        assert_eq!(expand_year(98, -15, 2008).unwrap(), 1898);
        assert_eq!(expand_year(76, 50, 2026).unwrap(), 2076);
        assert_eq!(expand_year(77, 50, 2026).unwrap(), 1977);
        assert_eq!(expand_year(76, 50, 2027).unwrap(), 2076);
        assert_eq!(expand_year(77, 50, 2027).unwrap(), 2077);
        assert!(expand_year(0, -301, 2000).is_err());
        assert_eq!(expand_year(0, -300, 2000).unwrap(), 1700);
        assert_eq!(expand_year(99, 7999, 2000).unwrap(), 9999);
        assert!(expand_year(0, 8000, 2000).is_err());
        assert!(expand_year(-1, 50, 2000).is_err());
        assert!(expand_year(100, 50, 2000).is_err());
        assert!(expand_year(0, i64::MAX, 2000).is_err());
    }

    #[test]
    fn test_numval_positions() {
        assert_eq!(test_numval(" -12.5 ", false), 0);
        assert_eq!(test_numval("12.5CR", false), 0);
        assert_eq!(test_numval("12A", false), 3);
        assert_eq!(test_numval("   ", false), 4);
        assert_eq!(test_numval("$1,234.50", true), 0);
        assert_eq!(test_numval("$1,234.50", false), 1);
    }
}
