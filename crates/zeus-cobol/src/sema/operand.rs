//! Lowering of data references, operands, expressions and conditions.

use zeus_decimal::Dec;

use super::codegen::Gen;
use super::lit;
use crate::diag::{Diag, Result};
use crate::front::ast::{
    self, BinOp, ClassTest, Cond, DataRef, Expr, Figurative, Literal, Operand, RelOp, SignTest,
    Subscript,
};
use crate::zir::{
    Arg, ClassKind, CmpMode, Cx, DataType, Ex, Fig, Func, Loc, Op, Rel, SignKind, Src,
};

pub fn rel(op: RelOp) -> Rel {
    match op {
        RelOp::Eq => Rel::Eq,
        RelOp::Ne => Rel::Ne,
        RelOp::Lt => Rel::Lt,
        RelOp::Le => Rel::Le,
        RelOp::Gt => Rel::Gt,
        RelOp::Ge => Rel::Ge,
    }
}

fn fig(f: &Figurative) -> Option<Fig> {
    Some(match f {
        Figurative::Zero => Fig::Zero,
        Figurative::Space => Fig::Space,
        Figurative::HighValue => Fig::High,
        Figurative::LowValue => Fig::Low,
        Figurative::Quote => {
            if crate::front::apost() {
                Fig::Apostrophe
            } else {
                Fig::Quote
            }
        }
        Figurative::Symbolic(_) => return None,
    })
}

/// Alphanumeric-valued intrinsic functions.
fn alnum_function(f: Func) -> bool {
    matches!(
        f,
        Func::Char
            | Func::CurrentDate
            | Func::Uuid4
            | Func::Usubstr
            | Func::LowerCase
            | Func::UpperCase
            | Func::Reverse
            | Func::Trim
            | Func::TrimL
            | Func::TrimR
            | Func::HexOf
            | Func::HexToChar
            | Func::BitOf
            | Func::BitToChar
            | Func::FormattedDate
            | Func::FormattedTime
            | Func::FormattedDatetime
            | Func::FormattedCurrentDate
            | Func::WhenCompiled
            | Func::WhenCompiledRegister
            | Func::NationalOf
            | Func::DisplayOf
    )
}

pub fn function(name: &str) -> Option<Func> {
    Some(match name {
        "ABS" => Func::Abs,
        "ACOS" => Func::Acos,
        "ANNUITY" => Func::Annuity,
        "ASIN" => Func::Asin,
        "ATAN" => Func::Atan,
        "CHAR" => Func::Char,
        "COS" => Func::Cos,
        "CURRENT-DATE" => Func::CurrentDate,
        "UUID4" => Func::Uuid4,
        "ULENGTH" => Func::Ulength,
        "UPOS" => Func::Upos,
        "USUBSTR" => Func::Usubstr,
        "USUPPLEMENTARY" => Func::Usupplementary,
        "UVALID" => Func::Uvalid,
        "UWIDTH" => Func::Uwidth,
        "DATE-OF-INTEGER" => Func::DateOfInteger,
        "DAY-OF-INTEGER" => Func::DayOfInteger,
        "FACTORIAL" => Func::Factorial,
        "INTEGER-OF-DATE" => Func::IntegerOfDate,
        "INTEGER-OF-DAY" => Func::IntegerOfDay,
        "INTEGER" => Func::Integer,
        "INTEGER-PART" => Func::IntegerPart,
        "LENGTH" => Func::Length,
        "BYTE-LENGTH" => Func::ByteLength,
        "NATIONAL-OF" => Func::NationalOf,
        "DISPLAY-OF" => Func::DisplayOf,
        "LOG" => Func::Log,
        "LOG10" => Func::Log10,
        "LOWER-CASE" => Func::LowerCase,
        "MAX" => Func::Max,
        // CONTENT-OF(x): the content of x, of the type of x (Language
        // Reference, CONTENT-OF), which is MAX of the single argument x
        "CONTENT-OF" => Func::Max,
        "MEAN" => Func::Mean,
        "MEDIAN" => Func::Median,
        "MIDRANGE" => Func::Midrange,
        "MIN" => Func::Min,
        "MOD" => Func::Mod,
        "NUMVAL" => Func::NumVal,
        "NUMVAL-C" => Func::NumValC,
        "ORD" => Func::Ord,
        "ORD-MAX" => Func::OrdMax,
        "ORD-MIN" => Func::OrdMin,
        "PRESENT-VALUE" => Func::PresentValue,
        "RANDOM" => Func::Random,
        "RANGE" => Func::Range,
        "REM" => Func::Rem,
        "REVERSE" => Func::Reverse,
        "SIN" => Func::Sin,
        "SQRT" => Func::Sqrt,
        "STANDARD-DEVIATION" => Func::StandardDeviation,
        "SUM" => Func::Sum,
        "TAN" => Func::Tan,
        "UPPER-CASE" => Func::UpperCase,
        "VARIANCE" => Func::Variance,
        "WHEN-COMPILED" => Func::WhenCompiled,
        "__WHEN-COMPILED-REGISTER" => Func::WhenCompiledRegister,
        "DATE-TO-YYYYMMDD" => Func::DateToYyyymmdd,
        "DAY-TO-YYYYDDD" => Func::DayToYyyyddd,
        "YEAR-TO-YYYY" => Func::YearToYyyy,
        "TRIM" => Func::Trim,
        "TEST-NUMVAL" => Func::TestNumVal,
        "TEST-NUMVAL-C" => Func::TestNumValC,
        "E" => Func::E,
        "PI" => Func::Pi,
        "EXP" => Func::Exp,
        "EXP10" => Func::Exp10,
        "SIGN" => Func::Sign,
        "HEX-OF" => Func::HexOf,
        "HEX-TO-CHAR" => Func::HexToChar,
        "BIT-OF" => Func::BitOf,
        "BIT-TO-CHAR" => Func::BitToChar,
        // TRIML/TRIMR are not Enterprise COBOL functions (TRIM takes LEADING or
        // TRAILING); they are not recognized, as on z/OS
        "NUMVAL-F" => Func::NumValF,
        "TEST-NUMVAL-F" => Func::TestNumValF,
        "TEST-DATE-YYYYMMDD" => Func::TestDateYyyymmdd,
        "TEST-DAY-YYYYDDD" => Func::TestDayYyyyddd,
        "FORMATTED-DATE" => Func::FormattedDate,
        "FORMATTED-TIME" => Func::FormattedTime,
        "FORMATTED-DATETIME" => Func::FormattedDatetime,
        "INTEGER-OF-FORMATTED-DATE" => Func::IntegerOfFormattedDate,
        "SECONDS-FROM-FORMATTED-TIME" => Func::SecondsFromFormattedTime,
        "COMBINED-DATETIME" => Func::CombinedDatetime,
        "TEST-FORMATTED-DATETIME" => Func::TestFormattedDatetime,
        "SECONDS-PAST-MIDNIGHT" => Func::SecondsPastMidnight,
        "FORMATTED-CURRENT-DATE" => Func::FormattedCurrentDate,
        _ => return None,
    })
}

impl Gen<'_> {
    /// A data reference as a location.
    pub fn loc(&mut self, r: &DataRef) -> Result<Loc> {
        let id = self.dm.resolve(r)?;
        if self.dm.items[id].cond_of.is_some() {
            return Err(Diag::error(
                r.pos,
                format!("{} is a condition-name", r.name),
            ));
        }
        self.loc_of(id, r)
    }

    pub fn loc_of(&mut self, id: usize, r: &DataRef) -> Result<Loc> {
        let mut subs = Vec::new();
        for s in &r.subscripts {
            match s {
                Subscript::Expr(e) => subs.push(self.ex(e)?),
                Subscript::All => {
                    return Err(Diag::error(
                        r.pos,
                        "ALL subscript is only allowed in function arguments",
                    ));
                }
            }
        }
        let refmod = match &r.refmod {
            Some((s, l)) => Some((
                Box::new(self.ex(s)?),
                match l {
                    Some(l) => Some(Box::new(self.ex(l)?)),
                    None => None,
                },
            )),
            None => None,
        };
        let desc = self.dm.items[id].desc;
        // UTF-8 reference modification counts characters of varying width;
        // refused rather than counted in bytes.
        if refmod.is_some() && self.dm.descs[desc as usize].ty.is_utf8() {
            return Err(Diag::error(
                r.pos,
                "reference modification of a UTF-8 item is not supported yet",
            ));
        }
        let dims = self.dm.descs[desc as usize].dims.len();
        if !subs.is_empty() && subs.len() != dims {
            return Err(Diag::error(
                r.pos,
                format!(
                    "{} needs {} subscript(s), {} given",
                    r.name,
                    dims,
                    subs.len()
                ),
            ));
        }
        Ok(Loc { desc, subs, refmod })
    }

    pub fn desc_type(&self, loc: &Loc) -> &DataType {
        &self.dm.descs[loc.desc as usize].ty
    }

    /// Whether an operand has a numeric value (for comparisons).
    pub fn is_numeric_operand(&self, op: &Operand) -> bool {
        match op {
            Operand::Lit(Literal::Num(_)) | Operand::Null => true,
            Operand::Ref(r) => self.dm.resolve(r).ok().is_some_and(|id| {
                let it = &self.dm.items[id];
                it.cond_of.is_none()
                    && r.refmod.is_none()
                    && (self.dm.descs[it.desc as usize].ty.is_numeric()
                        || self.dm.descs[it.desc as usize].ty.is_entry_pointer()
                        || self.dm.descs[it.desc as usize].ty == DataType::Pointer)
            }),
            Operand::Func(f) => {
                function(&f.name).is_some_and(|f| !alnum_function(f))
                    && !matches!(function(&f.name), Some(Func::Max | Func::Min))
                    || matches!(function(&f.name), Some(Func::Max | Func::Min))
                        && f.args.first().is_some_and(|a| self.is_numeric_expr(a))
            }
            Operand::LengthOf(_) => true,
            _ => false,
        }
    }

    pub fn is_numeric_expr(&self, e: &Expr) -> bool {
        match e {
            Expr::Operand(op) => self.is_numeric_operand(op),
            _ => true,
        }
    }

    fn national_expr(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Operand(Operand::Lit(Literal::National(_))) => true,
            Expr::Operand(Operand::Ref(reference)) => {
                self.dm.resolve(reference).ok().is_some_and(|id| {
                    self.dm.descs[self.dm.items[id].desc as usize]
                        .ty
                        .is_national()
                })
            }
            Expr::Operand(Operand::Func(call)) => function(&call.name).is_some_and(|func| {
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
                    ) && call.args.first().is_some_and(|arg| self.national_expr(arg))
            }),
            _ => false,
        }
    }

    fn validate_function(&self, func: Func, call: &ast::FuncCall) -> Result<()> {
        let series = matches!(
            func,
            Func::Max
                | Func::Min
                | Func::OrdMax
                | Func::OrdMin
                | Func::Sum
                | Func::Mean
                | Func::Median
                | Func::Midrange
                | Func::Range
                | Func::Variance
                | Func::StandardDeviation
                | Func::PresentValue
        );
        let (min, max) = match func {
            Func::CurrentDate
            | Func::Uuid4
            | Func::WhenCompiled
            | Func::WhenCompiledRegister
            | Func::E
            | Func::Pi
            | Func::SecondsPastMidnight => (0, 0),
            Func::FormattedDatetime => (3, 4),
            Func::Upos | Func::Uwidth => (2, 2),
            Func::Usubstr => (3, 3),
            Func::FormattedDate | Func::FormattedTime => (2, 3),
            Func::IntegerOfFormattedDate
            | Func::SecondsFromFormattedTime
            | Func::TestFormattedDatetime
            | Func::CombinedDatetime => (2, 2),
            Func::Random => (0, 1),
            Func::Annuity | Func::Mod | Func::Rem => (2, 2),
            Func::PresentValue => (2, usize::MAX),
            Func::Trim
            | Func::NumValC
            | Func::TestNumValC
            | Func::NationalOf
            | Func::DisplayOf
            | Func::DateToYyyymmdd
            | Func::DayToYyyyddd
            | Func::YearToYyyy => (1, 2),
            _ if series => (1, usize::MAX),
            _ => (1, 1),
        };
        if call.name.eq_ignore_ascii_case("CONTENT-OF") && call.args.len() != 1 {
            return Err(Diag::error(
                call.pos,
                "FUNCTION CONTENT-OF takes one argument",
            ));
        }
        if !(min..=max).contains(&call.args.len()) {
            return Err(Diag::error(
                call.pos,
                format!("invalid number of arguments for FUNCTION {}", call.name),
            ));
        }
        let polymorphic = matches!(func, Func::Max | Func::Min | Func::OrdMax | Func::OrdMin);
        let numeric = !matches!(
            func,
            Func::CurrentDate
                | Func::Uuid4
                | Func::Ulength
                | Func::Upos
                | Func::Usubstr
                | Func::Usupplementary
                | Func::Uvalid
                | Func::Uwidth
                | Func::WhenCompiled
                | Func::WhenCompiledRegister
                | Func::Length
                | Func::ByteLength
                | Func::LowerCase
                | Func::UpperCase
                | Func::Reverse
                | Func::Trim
                | Func::NationalOf
                | Func::DisplayOf
                | Func::NumVal
                | Func::NumValC
                | Func::TestNumVal
                | Func::TestNumValC
                | Func::Ord
                | Func::TrimL
                | Func::TrimR
                | Func::HexOf
                | Func::HexToChar
                | Func::BitOf
                | Func::BitToChar
                | Func::NumValF
                | Func::TestNumValF
                // a format literal followed by numeric or text arguments
                | Func::FormattedDate
                | Func::FormattedTime
                | Func::FormattedDatetime
                | Func::FormattedCurrentDate
                | Func::IntegerOfFormattedDate
                | Func::SecondsFromFormattedTime
                | Func::TestFormattedDatetime
        ) && !polymorphic;
        let first_numeric = call.args.first().is_some_and(|a| self.is_numeric_expr(a));
        for arg in &call.args {
            if (numeric && !self.is_numeric_expr(arg))
                || (polymorphic && first_numeric != self.is_numeric_expr(arg))
                || (polymorphic
                    && !first_numeric
                    && self.national_expr(arg) != self.national_expr(&call.args[0]))
            {
                return Err(Diag::error(
                    call.pos,
                    format!("invalid argument category for FUNCTION {}", call.name),
                ));
            }
            if !series
                && matches!(arg, Expr::Operand(Operand::Ref(r)) if r.subscripts.iter().any(|s| matches!(s, Subscript::All)))
            {
                return Err(Diag::error(
                    call.pos,
                    "ALL subscript requires a function with a series of arguments",
                ));
            }
        }
        if call.refmod.is_some()
            && ((!polymorphic && !alnum_function(func)) || (polymorphic && first_numeric))
        {
            return Err(Diag::error(
                call.pos,
                "numeric function cannot have reference modification",
            ));
        }
        Ok(())
    }

    /// Numeric expression.
    pub fn ex(&mut self, e: &Expr) -> Result<Ex> {
        Ok(match e {
            Expr::Operand(op) => self.ex_operand(op)?,
            Expr::Neg(x) => Ex::Neg(Box::new(self.ex(x)?)),
            Expr::Bin(op, a, b) => {
                let op = match op {
                    BinOp::Add => Op::Add,
                    BinOp::Sub => Op::Sub,
                    BinOp::Mul => Op::Mul,
                    BinOp::Div => Op::Div,
                    BinOp::Pow => Op::Pow,
                };
                Ex::Bin(op, Box::new(self.ex(a)?), Box::new(self.ex(b)?))
            }
        })
    }

    pub fn ex_operand(&mut self, op: &Operand) -> Result<Ex> {
        Ok(match op {
            Operand::Lit(Literal::Num(n)) => {
                if n.contains('E') {
                    crate::numeric::floating_literal(n).map_err(|m| Diag::error(self.pos, m))?;
                    return Ok(Ex::Float(n.clone()));
                }
                let (d, _) = lit::numeric(n).map_err(|m| Diag::error(self.pos, m))?;
                Ex::Lit(d)
            }
            Operand::Fig(Figurative::Zero) => Ex::Lit(Dec::ZERO),
            Operand::Ref(r) => Ex::Load(self.loc(r)?),
            Operand::LengthOf(r) => Ex::LengthOf(self.loc(r)?),
            Operand::AddressOf(r) => Ex::AddressOf(self.loc(r)?),
            Operand::Null => Ex::Lit(Dec::ZERO),
            Operand::Func(f) => {
                let func = function(&f.name)
                    .ok_or_else(|| Diag::error(f.pos, format!("unknown function {}", f.name)))?;
                self.validate_function(func, f)?;
                let mut args = self.func_args(&f.args)?;
                self.check_utf8_args(func, &f.name, &args)?;
                if crate::front::lilian() {
                    // INTDATE(LILIAN): day 1 is 15 October 1582, 6653 days
                    // before the ANSI day 1 (1 January 1601)
                    let offset = || Box::new(Ex::Lit(Dec::from_i64(6653)));
                    match func {
                        Func::IntegerOfDate | Func::IntegerOfDay => {
                            return Ok(Ex::Bin(Op::Add, Box::new(Ex::Func(func, args)), offset()));
                        }
                        Func::DateOfInteger | Func::DayOfInteger => {
                            if let Some(Arg::Num(e)) = args.first_mut() {
                                *e = Ex::Bin(Op::Sub, Box::new(e.clone()), offset());
                            }
                        }
                        _ => {}
                    }
                }
                Ex::Func(func, args)
            }
            Operand::Lit(l) => {
                // An alphanumeric literal in an arithmetic context: digits.
                let bytes = lit::literal_bytes(l);
                let v = crate::vm::data::alnum_as_number(&bytes);
                Ex::Lit(v)
            }
            other => {
                return Err(Diag::error(
                    self.pos,
                    format!("operand not allowed in arithmetic: {other:?}"),
                ));
            }
        })
    }

    /// UTF-8 arguments are taken only by the functions that handle them;
    /// others (UPPER-CASE returning UTF-8 data, for one) are refused rather
    /// than run on the UTF-8 bytes as alphanumeric data.
    fn check_utf8_args(&self, func: Func, name: &str, args: &[Arg]) -> Result<()> {
        let utf8 = args.iter().any(|arg| match arg {
            Arg::Src(Src::Utf8(_)) => true,
            Arg::Src(Src::Loc(loc)) | Arg::All(loc) | Arg::Table { loc, .. } => {
                self.dm.descs[loc.desc as usize].ty.is_utf8()
            }
            _ => false,
        });
        if utf8
            && !matches!(
                func,
                Func::Length
                    | Func::ByteLength
                    | Func::NationalOf
                    | Func::DisplayOf
                    | Func::HexOf
                    | Func::BitOf
                    | Func::Ulength
                    | Func::Upos
                    | Func::Uwidth
                    | Func::Usupplementary
                    | Func::Uvalid
            )
        {
            return Err(Diag::error(
                self.pos,
                format!("a UTF-8 argument to FUNCTION {name} is not supported yet"),
            ));
        }
        Ok(())
    }

    fn func_args(&mut self, args: &[Expr]) -> Result<Vec<Arg>> {
        let mut out = Vec::new();
        for a in args {
            // TRIM (x LEADING / TRAILING)
            if let Expr::Operand(Operand::Ref(r)) = a
                && (r.name == "LEADING" || r.name == "TRAILING")
                && r.qualifiers.is_empty()
                && self.dm.resolve(r).is_err()
            {
                let flag = if r.name == "LEADING" { "L" } else { "T" };
                out.push(Arg::Src(Src::Alnum(crate::ebcdic::encode(flag))));
                continue;
            }
            if let Expr::Operand(Operand::Ref(r)) = a
                && r.subscripts.iter().any(|s| matches!(s, Subscript::All))
            {
                let id = self.dm.resolve(r)?;
                let mut rr = r.clone();
                rr.subscripts.clear();
                let loc = self.loc_of(id, &rr)?;
                if r.subscripts.len() != self.dm.descs[loc.desc as usize].dims.len() {
                    return Err(Diag::error(
                        r.pos,
                        "wrong number of function table subscripts",
                    ));
                }
                let subs = r
                    .subscripts
                    .iter()
                    .map(|sub| match sub {
                        Subscript::All => Ok(None),
                        Subscript::Expr(ex) => self.ex(ex).map(Some),
                    })
                    .collect::<Result<Vec<_>>>()?;
                out.push(Arg::Table { loc, subs });
                continue;
            }
            if self.is_numeric_expr(a) {
                out.push(Arg::Num(self.ex(a)?));
            } else {
                out.push(Arg::Src(self.src_expr(a)?));
            }
        }
        Ok(out)
    }

    /// General operand (MOVE source, comparison operand, DISPLAY item).
    pub fn src(&mut self, op: &Operand) -> Result<Src> {
        Ok(match op {
            Operand::Ref(r) => {
                if let Some(sym) = self.symbolic_char(r) {
                    return Ok(Src::Alnum(vec![sym]));
                }
                Src::Loc(self.loc(r)?)
            }
            Operand::Lit(Literal::Num(n)) => {
                if n.contains('E') {
                    crate::numeric::floating_literal(n).map_err(|m| Diag::error(self.pos, m))?;
                    return Ok(Src::Float(n.clone()));
                }
                let (d, digits) = lit::numeric(n).map_err(|m| Diag::error(self.pos, m))?;
                Src::NumLit(d, digits)
            }
            Operand::Lit(Literal::National(b)) => Src::National(b.clone()),
            Operand::Lit(Literal::Utf8(b)) => Src::Utf8(b.clone()),
            Operand::Lit(l) => Src::Alnum(lit::literal_bytes(l)),
            Operand::Fig(Figurative::Symbolic(name)) => {
                let b = self.symbolic_byte(name)?;
                Src::Alnum(vec![b])
            }
            Operand::Fig(f) => Src::Fig(fig(f).unwrap()),
            Operand::All(inner) => match inner.as_ref() {
                Operand::Lit(Literal::Utf8(_)) => {
                    return Err(Diag::error(
                        self.pos,
                        "ALL with a UTF-8 literal is not supported yet",
                    ));
                }
                Operand::Lit(l) => Src::All(lit::literal_bytes(l)),
                Operand::Fig(f) => match fig(f) {
                    Some(f) => Src::Fig(f),
                    None => return Err(Diag::error(self.pos, "invalid ALL operand")),
                },
                Operand::Ref(r) => match self.symbolic_char(r) {
                    Some(b) => Src::All(vec![b]),
                    None => return Err(Diag::error(r.pos, "ALL requires a literal")),
                },
                _ => return Err(Diag::error(self.pos, "invalid ALL operand")),
            },
            Operand::Func(f) => {
                let func = function(&f.name)
                    .ok_or_else(|| Diag::error(f.pos, format!("unknown function {}", f.name)))?;
                self.validate_function(func, f)?;
                let numeric = self.is_numeric_operand(op);
                let args = self.func_args(&f.args)?;
                self.check_utf8_args(func, &f.name, &args)?;
                if numeric {
                    Src::Num(Ex::Func(func, args))
                } else {
                    let refmod = match &f.refmod {
                        Some((s, l)) => Some((
                            Box::new(self.ex(s)?),
                            match l {
                                Some(l) => Some(Box::new(self.ex(l)?)),
                                None => None,
                            },
                        )),
                        None => None,
                    };
                    Src::Func(func, args, refmod)
                }
            }
            Operand::LengthOf(r) => Src::Num(Ex::LengthOf(self.loc(r)?)),
            Operand::AddressOf(r) => Src::Num(Ex::AddressOf(self.loc(r)?)),
            Operand::Null => Src::Num(Ex::Lit(Dec::ZERO)),
        })
    }

    pub fn src_expr(&mut self, e: &Expr) -> Result<Src> {
        match e {
            Expr::Operand(op) => self.src(op),
            other => Ok(Src::Num(self.ex(other)?)),
        }
    }

    fn symbolic_char(&self, r: &DataRef) -> Option<u8> {
        if !r.qualifiers.is_empty() || !r.subscripts.is_empty() {
            return None;
        }
        self.symbolics.get(&r.name).copied()
    }

    fn symbolic_byte(&self, name: &str) -> Result<u8> {
        self.symbolics
            .get(name)
            .copied()
            .ok_or_else(|| Diag::error(self.pos, format!("unknown symbolic character {name}")))
    }

    // ---- conditions ----------------------------------------------------

    pub fn cond(&mut self, c: &Cond) -> Result<Cx> {
        Ok(match c {
            Cond::Not(x) => Cx::Not(Box::new(self.cond(x)?)),
            Cond::And(a, b) => Cx::And(Box::new(self.cond(a)?), Box::new(self.cond(b)?)),
            Cond::Or(a, b) => Cx::Or(Box::new(self.cond(a)?), Box::new(self.cond(b)?)),
            Cond::Rel(a, op, b) => self.relation(a, *op, b)?,
            Cond::Class(e, t) => {
                let src = self.src_expr(e)?;
                let kind = match t {
                    ClassTest::Numeric => ClassKind::Numeric,
                    ClassTest::Alphabetic => ClassKind::Alphabetic,
                    ClassTest::AlphabeticLower => ClassKind::Lower,
                    ClassTest::AlphabeticUpper => ClassKind::Upper,
                    ClassTest::Class(name) => {
                        ClassKind::Set(self.classes.get(name).cloned().ok_or_else(|| {
                            Diag::error(self.pos, format!("unknown class {name}"))
                        })?)
                    }
                };
                Cx::Class(src, kind)
            }
            Cond::Sign(e, s) => Cx::Sign(
                self.ex(e)?,
                match s {
                    SignTest::Positive => SignKind::Positive,
                    SignTest::Negative => SignKind::Negative,
                    SignTest::Zero => SignKind::Zero,
                },
            ),
            Cond::Name(r) => self.condition_name(r)?,
        })
    }

    pub fn condition_name(&mut self, r: &DataRef) -> Result<Cx> {
        if r.qualifiers.is_empty()
            && r.subscripts.is_empty()
            && let Some(&(sw, on)) = self.switch_conds.get(&r.name)
        {
            return Ok(Cx::Switch(sw, on));
        }
        let id = self.dm.resolve(r)?;
        let Some(var) = self.dm.items[id].cond_of else {
            // A data item used as a condition: treat as "not zero/space".
            return Err(Diag::error(
                r.pos,
                format!("{} is not a condition-name", r.name),
            ));
        };
        let mut vr = r.clone();
        vr.name = self.dm.items[var].name.clone().unwrap_or_default();
        vr.qualifiers.clear();
        let loc = self.loc_of(var, &vr)?;
        let numeric = self.desc_type(&loc).is_numeric();
        let mode = if numeric {
            CmpMode::Numeric
        } else {
            CmpMode::Alnum
        };
        let values = match &self.dm.items[id].entry.value {
            Some(ast::ValueClause::Condition(v)) => v.clone(),
            Some(ast::ValueClause::Literal(v)) => vec![(v.clone(), None)],
            None => return Err(Diag::error(r.pos, "condition-name without VALUE")),
        };
        let mut out: Option<Cx> = None;
        for (from, thru) in values {
            let a = self.src(&from)?;
            let c = match thru {
                None => Cx::Cmp(Src::Loc(loc.clone()), Rel::Eq, a, mode),
                Some(t) => {
                    let b = self.src(&t)?;
                    Cx::And(
                        Box::new(Cx::Cmp(Src::Loc(loc.clone()), Rel::Ge, a, mode)),
                        Box::new(Cx::Cmp(Src::Loc(loc.clone()), Rel::Le, b, mode)),
                    )
                }
            };
            out = Some(match out {
                None => c,
                Some(prev) => Cx::Or(Box::new(prev), Box::new(c)),
            });
        }
        Ok(out.unwrap_or(Cx::True))
    }

    /// A bare reference to a condition-name or switch-status condition.
    pub fn condition_ref(&self, e: &Expr) -> Option<DataRef> {
        let Expr::Operand(Operand::Ref(r)) = e else {
            return None;
        };
        if r.qualifiers.is_empty()
            && r.subscripts.is_empty()
            && self.switch_conds.contains_key(&r.name)
        {
            return Some(r.clone());
        }
        let id = self.dm.resolve(r).ok()?;
        self.dm.items[id].cond_of.map(|_| r.clone())
    }

    pub fn relation(&mut self, a: &Expr, op: RelOp, b: &Expr) -> Result<Cx> {
        // An abbreviated relation whose object is a condition-name is the
        // condition itself ("A = 1 AND COND-NAME").
        if let Some(r) = self.condition_ref(b) {
            return self.condition_name(&r);
        }
        let fig_zero = |e: &Expr| matches!(e, Expr::Operand(Operand::Fig(Figurative::Zero)));
        let na = self.is_numeric_expr(a) || (fig_zero(a) && self.is_numeric_expr(b));
        let nb = self.is_numeric_expr(b) || (fig_zero(b) && self.is_numeric_expr(a));
        let mode = if na && nb {
            CmpMode::Numeric
        } else {
            CmpMode::Alnum
        };
        let (sa, sb) = if mode == CmpMode::Numeric {
            (Src::Num(self.ex(a)?), Src::Num(self.ex(b)?))
        } else {
            let (a, b) = (self.zwb_operand(a), self.zwb_operand(b));
            (self.src_expr(&a)?, self.src_expr(&b)?)
        };
        Ok(Cx::Cmp(sa, rel(op), sb, mode))
    }

    /// In an alphanumeric comparison a signed zoned decimal item is compared
    /// as its unsigned value under ZWB (the default). Under NOZWB the sign is
    /// kept: the item compares as its bytes, as a reference modification of
    /// the whole item would (Programming Guide, ZWB compiler option).
    fn zwb_operand(&self, e: &Expr) -> Expr {
        if !crate::front::nozwb() {
            return e.clone();
        }
        if let Expr::Operand(Operand::Ref(r)) = e
            && r.refmod.is_none()
            && let Ok(id) = self.dm.resolve(r)
            && let DataType::Numeric(t) = &self.dm.descs[self.dm.items[id].desc as usize].ty
            && t.usage == crate::zir::NumUsage::Display
            && t.signed
            // an embedded sign (None is the default trailing embedded sign);
            // a separate sign is a character of its own and ZWB does not apply
            && matches!(
                t.sign,
                crate::zir::SignPos::None
                    | crate::zir::SignPos::Trailing
                    | crate::zir::SignPos::Leading
            )
        {
            let mut r = r.clone();
            r.refmod = Some((
                Box::new(Expr::Operand(Operand::Lit(Literal::Num("1".into())))),
                None,
            ));
            return Expr::Operand(Operand::Ref(r));
        }
        e.clone()
    }
}
