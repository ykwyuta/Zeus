//! Expressions: name resolution, typing and conversions.

use super::*;
use crate::lexer::StrKind;
use crate::types::{
    Ext, Var as Varying, arith_bit_len, arith_char_len, arith_result, bin_to_dec_digits,
    dec_as_bin, dec_to_bin_digits, operand_arith, power_result,
};

pub fn mk(k: Ek, ty: Ty) -> Expr {
    Expr { k: Box::new(k), ty }
}

/// A UCHAR value of any length (comparison and concatenation operands).
pub fn uchar_any() -> Ty {
    Ty::Uchar {
        len: Ext::Star,
        var: Varying::Varying,
    }
}

/// Natural-length character type of an expression result.
pub fn char_any() -> Ty {
    Ty::Char {
        len: Ext::Star,
        var: Varying::Varying,
    }
}

pub fn bit_any() -> Ty {
    Ty::Bit {
        len: Ext::Star,
        var: Varying::Varying,
        aligned: false,
    }
}

fn const_len(t: &Ty) -> Option<u32> {
    match t.str_len() {
        Some(Ext::Const(n)) => Some(n),
        _ => None,
    }
}

/// A call through an ENTRY variable: callee, arguments, RETURNS type.
type EntryCall = (Callee, Vec<Arg>, Option<Ty>);

impl Compiler {
    /// A conversion to `ty` (none when the type is already `ty`).
    pub fn conv(&self, e: Expr, ty: &Ty) -> Expr {
        if e.ty == *ty {
            return e;
        }
        // a GRAPHIC / WIDECHAR value used as such: without the CHARACTER
        // it converts to in expressions
        if let Ty::Wchar { graphic, .. } = ty
            && let Ek::Conv(inner) = &*e.k
            && matches!(&inner.ty, Ty::Wchar { graphic: g, .. } if g == graphic)
        {
            let Ek::Conv(inner) = *e.k else {
                unreachable!()
            };
            return self.conv(inner, ty);
        }
        mk(Ek::Conv(e), ty.clone())
    }

    /// GRAPHIC and WIDECHAR values in expressions: as CHARACTER.
    fn decay(&self, e: Expr) -> Expr {
        match &e.ty {
            Ty::Wchar { len, var, .. } => {
                let ty = match len {
                    Ext::Const(n) => Ty::Char {
                        len: Ext::Const(*n),
                        var: *var,
                    },
                    _ => char_any(),
                };
                mk(Ek::Conv(e), ty)
            }
            _ => e,
        }
    }

    /// Type conversion of an operand of an arithmetic operator.
    pub fn to_arith(&self, e: Expr) -> Expr {
        match &e.ty {
            Ty::Fixed { .. } | Ty::Float { .. } | Ty::Complex(_) => e,
            t => {
                let a = operand_arith(t);
                self.conv(e, &a)
            }
        }
    }

    /// Converts an arithmetic operand to the base and scale of the result
    /// `rt`, keeping its precision.
    fn to_base(&self, e: Expr, rt: &Ty) -> Expr {
        let target = match (&e.ty, rt) {
            (
                Ty::Fixed {
                    dec: true, p, q, ..
                },
                Ty::Fixed { dec: false, .. },
            ) => {
                let (p, q) = dec_as_bin(*p, *q);
                Ty::Fixed {
                    dec: false,
                    p: p.clamp(1, 63) as u8,
                    q: q as i16,
                    unsigned: false,
                }
            }
            (Ty::Fixed { dec, p, .. }, Ty::Float { dec: rd, .. })
            | (Ty::Float { dec, p }, Ty::Float { dec: rd, .. }) => {
                let p = i32::from(*p);
                let p = match (*dec, *rd) {
                    (true, false) => dec_to_bin_digits(p),
                    (false, true) => bin_to_dec_digits(p),
                    _ => p,
                };
                Ty::Float {
                    dec: *rd,
                    p: p.clamp(1, 109) as u8,
                }
            }
            _ => return e,
        };
        self.conv(e, &target)
    }

    pub fn to_bit(&self, e: Expr) -> Expr {
        if e.ty.is_bit() {
            return e;
        }
        let ty = if e.ty.is_char() {
            Ty::Bit {
                len: e.ty.str_len().unwrap_or(Ext::Star),
                var: Varying::Varying,
                aligned: false,
            }
        } else if e.ty.arith().is_some() {
            Ty::bit(arith_bit_len(&operand_arith(&e.ty)))
        } else {
            bit_any()
        };
        self.conv(e, &ty)
    }

    pub fn to_char(&self, e: Expr) -> Expr {
        if matches!(e.ty, Ty::Char { .. }) {
            return e;
        }
        let ty = match &e.ty {
            Ty::Pic(p) => Ty::char(p.len as u32),
            Ty::Bit { len, .. } => Ty::Char {
                len: *len,
                var: Varying::Varying,
            },
            t if t.arith().is_some() => Ty::char(arith_char_len(t)),
            _ => char_any(),
        };
        self.conv(e, &ty)
    }

    /// Converts a condition (IF, WHILE, UNTIL, WHEN) to a bit string.
    pub fn test(&mut self, e: &ast::Expr) -> Result<Expr> {
        let x = self.expr(e)?;
        Ok(self.to_bit(x))
    }

    pub fn arith_op(&self, op: ArOp, a: Expr, b: Expr) -> Expr {
        let a = self.to_arith(a);
        let b = self.to_arith(b);
        // COMPLEX: on the parts' common type
        if matches!(a.ty, Ty::Complex(_)) || matches!(b.ty, Ty::Complex(_)) {
            let rt = Ty::Complex(Box::new(self.complex_common(&a.ty, &b.ty, op)));
            let (a, b) = (self.conv(a, &rt), self.conv(b, &rt));
            return mk(Ek::Arith(op, a, b), rt);
        }
        let rt = if op == ArOp::Pow {
            let n = match (&*b.k, &b.ty) {
                (Ek::Fixed(m, 0), Ty::Fixed { .. }) if *m >= 0 => Some(*m as u32),
                _ => None,
            };
            power_result(&a.ty, &b.ty, n)
        } else {
            let o = match op {
                ArOp::Add => "+",
                ArOp::Sub => "-",
                ArOp::Mul => "*",
                _ => "/",
            };
            arith_result(o, &a.ty, &b.ty)
        };
        let (a, b) = if op == ArOp::Pow {
            let a = if matches!(rt, Ty::Float { .. }) {
                self.to_base(a, &rt)
            } else {
                a
            };
            (a, b)
        } else {
            (self.to_base(a, &rt), self.to_base(b, &rt))
        };
        mk(Ek::Arith(op, a, b), rt)
    }

    /// The part type of a COMPLEX result.
    fn complex_common(&self, a: &Ty, b: &Ty, op: ArOp) -> Ty {
        let part = |t: &Ty| match t {
            Ty::Complex(p) => (**p).clone(),
            t => operand_arith(t),
        };
        let (pa, pb) = (part(a), part(b));
        match op {
            ArOp::Add | ArOp::Sub => arith_result("+", &pa, &pb),
            ArOp::Mul if !pa.is_float() && !pb.is_float() => arith_result("*", &pa, &pb),
            _ => arith_result(
                "*",
                &crate::types::to_float_ty(&pa),
                &crate::types::to_float_ty(&pb),
            ),
        }
    }

    pub fn compare(&self, op: CmpOp, a: Expr, b: Expr) -> Expr {
        if matches!(a.ty, Ty::Complex(_)) || matches!(b.ty, Ty::Complex(_)) {
            let rt = Ty::Complex(Box::new(self.complex_common(&a.ty, &b.ty, ArOp::Add)));
            let (a, b) = (self.conv(a, &rt), self.conv(b, &rt));
            return mk(Ek::Cmp(op, a, b), Ty::bit(1));
        }
        let arith = |t: &Ty| t.arith().is_some();
        let (a, b) = if arith(&a.ty) || arith(&b.ty) {
            let a = self.to_arith(a);
            let b = self.to_arith(b);
            let rt = arith_result("+", &a.ty, &b.ty);
            (self.to_base(a, &rt), self.to_base(b, &rt))
        } else if matches!(a.ty, Ty::Pointer | Ty::Offset(_))
            || matches!(b.ty, Ty::Pointer | Ty::Offset(_))
        {
            (self.conv(a, &Ty::Pointer), self.conv(b, &Ty::Pointer))
        } else if matches!(a.ty, Ty::Uchar { .. }) || matches!(b.ty, Ty::Uchar { .. }) {
            // uchar comparison ranks above widechar, graphic, character
            // and bit (LRM, comparison operations)
            (self.conv(a, &uchar_any()), self.conv(b, &uchar_any()))
        } else if a.ty.is_char() || b.ty.is_char() {
            (self.to_char(a), self.to_char(b))
        } else if a.ty.is_bit() || b.ty.is_bit() {
            (self.to_bit(a), self.to_bit(b))
        } else {
            (a, b)
        };
        mk(Ek::Cmp(op, a, b), Ty::bit(1))
    }

    fn concat(&self, a: Expr, b: Expr) -> Expr {
        // if either operand is uchar, the result is uchar (LRM)
        if matches!(a.ty, Ty::Uchar { .. }) || matches!(b.ty, Ty::Uchar { .. }) {
            let len = match (const_len(&a.ty), const_len(&b.ty)) {
                (Some(x), Some(y))
                    if matches!(a.ty, Ty::Uchar { .. }) && matches!(b.ty, Ty::Uchar { .. }) =>
                {
                    Ext::Const(x + y)
                }
                _ => Ext::Star,
            };
            let (a, b) = (self.conv(a, &uchar_any()), self.conv(b, &uchar_any()));
            return mk(
                Ek::Concat(a, b),
                Ty::Uchar {
                    len,
                    var: Varying::Varying,
                },
            );
        }
        // RULES(IBM): BIT when either operand is a bit string or binary
        // arithmetic, otherwise CHARACTER
        let bitish = |t: &Ty| t.is_bit() || (matches!(t, Ty::Fixed { dec: false, .. }));
        let bit = bitish(&a.ty) || bitish(&b.ty);
        let (a, b) = if bit && !a.ty.is_char() && !b.ty.is_char() {
            (self.to_bit(a), self.to_bit(b))
        } else {
            (self.to_char(a), self.to_char(b))
        };
        let len = match (const_len(&a.ty), const_len(&b.ty)) {
            (Some(x), Some(y)) => Ext::Const(x + y),
            _ => Ext::Star,
        };
        let ty = if a.ty.is_bit() {
            Ty::Bit {
                len,
                var: Varying::Varying,
                aligned: false,
            }
        } else {
            Ty::Char {
                len,
                var: Varying::Varying,
            }
        };
        mk(Ek::Concat(a, b), ty)
    }

    fn bits(&self, op: BitOp, a: Expr, b: Expr) -> Expr {
        let a = self.to_bit(a);
        let b = self.to_bit(b);
        let len = match (const_len(&a.ty), const_len(&b.ty)) {
            (Some(x), Some(y)) => Ext::Const(x.max(y)),
            _ => Ext::Star,
        };
        mk(
            Ek::Bits(op, a, b),
            Ty::Bit {
                len,
                var: Varying::Varying,
                aligned: false,
            },
        )
    }

    /// A numeric constant.
    pub fn number(&self, text: &str, binary: bool, pos: Pos) -> Result<Expr> {
        // an imaginary constant: COMPLEX(0, n)
        if let Some(t) = text.strip_suffix('I') {
            let x = self.number(t, binary, pos)?;
            let ty = x.ty.clone();
            let zero = self.conv(mk(Ek::Fixed(0, 0), Ty::fixed_dec(1, 0)), &ty);
            return Ok(mk(
                Ek::Builtin(crate::builtin::Bif::Complex, vec![zero, x]),
                Ty::Complex(Box::new(ty)),
            ));
        }
        let bad = || self.err(pos, format!("invalid number {text}"));
        // FLOAT(DFP): a decimal floating-point constant keeps its decimal
        // value (it is converted to DFP exactly)
        if self.m.dfp
            && !binary
            && let Some(e) = text.find('E')
        {
            let mant = &text[..e];
            let exp: i32 = text[e + 1..].parse().map_err(|_| bad())?;
            let (i, f) = mant.split_once('.').unwrap_or((mant, ""));
            let digits = format!("{i}{f}");
            let m: i128 = digits.parse().map_err(|_| bad())?;
            let q = i16::try_from(f.len() as i32 - exp).map_err(|_| bad())?;
            let p = digits
                .trim_start_matches('0')
                .len()
                .max(digits.len().min(1));
            return Ok(mk(
                Ek::Fixed(m, q),
                Ty::Float {
                    dec: true,
                    p: p.clamp(1, 34) as u8,
                },
            ));
        }
        if let Some(e) = text.find('E') {
            let mant = &text[..e];
            let digits = mant.chars().filter(|c| c.is_ascii_digit()).count();
            let v: f64 = if binary {
                let (i, f) = mant.split_once('.').unwrap_or((mant, ""));
                let iv = i128::from_str_radix(if i.is_empty() { "0" } else { i }, 2)
                    .map_err(|_| bad())?;
                let fv = if f.is_empty() {
                    0
                } else {
                    i128::from_str_radix(f, 2).map_err(|_| bad())?
                };
                let exp: i32 = text[e + 1..].parse().map_err(|_| bad())?;
                (iv as f64 + fv as f64 / 2f64.powi(f.len() as i32)) * 2f64.powi(exp)
            } else {
                text.parse().map_err(|_| bad())?
            };
            return Ok(mk(
                Ek::Float(v),
                Ty::Float {
                    dec: !binary,
                    p: digits.clamp(1, 109) as u8,
                },
            ));
        }
        let (i, f) = text.split_once('.').unwrap_or((text, ""));
        let digits = format!("{i}{f}");
        let p = digits.len().max(1);
        let q = f.len() as i16;
        let m = if binary {
            i128::from_str_radix(if digits.is_empty() { "0" } else { &digits }, 2)
                .map_err(|_| bad())?
        } else {
            if p > 31 {
                return Err(self.err(pos, format!("constant {text} has too many digits")));
            }
            digits.parse::<i128>().map_err(|_| bad())?
        };
        let max = if binary { 63 } else { 31 };
        Ok(mk(
            Ek::Fixed(m, q),
            Ty::Fixed {
                dec: !binary,
                p: p.min(max) as u8,
                q,
                unsigned: false,
            },
        ))
    }

    /// The program-information built-ins, as constants.
    fn program_info(&self, b: crate::builtin::Bif, pos: Pos) -> Result<Expr> {
        use crate::builtin::Bif::*;
        let proc_of = |mut blk: BlockId| loop {
            let block = &self.m.blocks[blk as usize];
            if let Some(p) = block.proc {
                break Some(p);
            }
            match block.parent {
                Some(p) => blk = p,
                None => break None,
            }
        };
        let text = |t: &str| {
            let b = zeus_cobol::ebcdic::encode(t);
            let n = b.len() as u32;
            mk(Ek::Char(b), Ty::char(n))
        };
        Ok(match b {
            ProcedureName => {
                let p = proc_of(self.cur)
                    .ok_or_else(|| self.err(pos, "PROCEDURENAME outside a procedure"))?;
                text(&self.m.procs[p as usize].name)
            }
            // the label of the PACKAGE statement; with none, the outermost
            // procedure (LRM, PACKAGENAME)
            PackageName if self.package_name.is_some() => {
                text(self.package_name.as_deref().unwrap_or_default())
            }
            PackageName => {
                let p = proc_of(self.outer)
                    .ok_or_else(|| self.err(pos, "PACKAGENAME outside a procedure"))?;
                text(&self.m.procs[p as usize].name)
            }
            SourceFile => text(
                self.m
                    .sources
                    .get(pos.file as usize)
                    .map_or("", |s| s.as_str()),
            ),
            SourceLine => mk(Ek::Fixed(i128::from(pos.line), 0), Ty::fixed_bin(31, 0)),
            IsMain => {
                let main = proc_of(self.cur).is_some_and(|p| self.m.procs[p as usize].main);
                mk(Ek::Bit(vec![main]), Ty::bit(1))
            }
            _ => {
                let p = self.m.main.ok_or_else(|| {
                    self.err(pos, "MAINNAME outside the compilation unit of the MAIN procedure is not supported")
                })?;
                text(&self.m.procs[p as usize].name)
            }
        })
    }

    fn string(&self, text: &str, kind: StrKind, pos: Pos) -> Result<Expr> {
        let bad = || self.err(pos, format!("invalid string constant '{text}'"));
        Ok(match kind {
            StrKind::Char => {
                let b = zeus_cobol::ebcdic::encode(text);
                let n = b.len() as u32;
                mk(Ek::Char(b), Ty::char(n))
            }
            // UX: hexadecimal UTF-8 bytes, which must be valid UTF-8; U:
            // the characters of the constant (LRM, UX (hex) UCHAR constant)
            StrKind::Uchar => {
                let b = text.as_bytes().to_vec();
                let n = crate::vm::conv::uchar_count(&b) as u32;
                mk(
                    Ek::Char(b),
                    Ty::Uchar {
                        len: Ext::Const(n),
                        var: Varying::Fixed,
                    },
                )
            }
            StrKind::UcharHex => {
                let t: String = text
                    .chars()
                    .filter(|c| !c.is_whitespace() && *c != '_')
                    .collect();
                let b: Vec<u8> = (0..t.len() / 2 * 2)
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&t[i..i + 2], 16))
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|_| bad())?;
                if !t.len().is_multiple_of(2) || std::str::from_utf8(&b).is_err() {
                    return Err(bad());
                }
                let n = crate::vm::conv::uchar_count(&b) as u32;
                mk(
                    Ek::Char(b),
                    Ty::Uchar {
                        len: Ext::Const(n),
                        var: Varying::Fixed,
                    },
                )
            }
            StrKind::Hex | StrKind::WideHex => {
                // the break character _ may separate the digits (LRM)
                let t: String = text
                    .chars()
                    .filter(|c| !c.is_whitespace() && *c != '_')
                    .collect();
                let unit = if kind == StrKind::WideHex { 4 } else { 2 };
                if !t.len().is_multiple_of(unit) {
                    return Err(bad());
                }
                let b: Vec<u8> = (0..t.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&t[i..i + 2], 16))
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|_| bad())?;
                let n = b.len() as u32;
                if kind == StrKind::WideHex {
                    mk(
                        Ek::Char(b),
                        Ty::Wchar {
                            len: crate::types::Ext::Const(n / 2),
                            var: crate::types::Var::Fixed,
                            graphic: false,
                        },
                    )
                } else {
                    mk(Ek::Char(b), Ty::char(n))
                }
            }
            StrKind::Bit(r) => {
                let mut bits = Vec::new();
                for c in text.chars() {
                    let v = c.to_digit(1 << r).ok_or_else(bad)?;
                    for k in (0..r).rev() {
                        bits.push(v >> k & 1 == 1);
                    }
                }
                let n = bits.len() as u32;
                mk(Ek::Bit(bits), Ty::bit(n))
            }
            StrKind::HexBin | StrKind::HexUnsigned => {
                let v = u64::from_str_radix(text, 16).map_err(|_| bad())?;
                let wide = text.len() > 8;
                let unsigned = kind == StrKind::HexUnsigned;
                let m = if unsigned {
                    i128::from(v)
                } else if wide {
                    i128::from(v as i64)
                } else {
                    i128::from(v as u32 as i32)
                };
                mk(
                    Ek::Fixed(m, 0),
                    Ty::Fixed {
                        dec: false,
                        p: match (wide, unsigned) {
                            (false, false) => 31,
                            (false, true) => 32,
                            (true, false) => 63,
                            (true, true) => 64,
                        },
                        q: 0,
                        unsigned,
                    },
                )
            }
        })
    }

    pub fn expr(&mut self, e: &ast::Expr) -> Result<Expr> {
        let x = self.expr_wide(e)?;
        Ok(self.decay(x))
    }

    fn expr_wide(&mut self, e: &ast::Expr) -> Result<Expr> {
        Ok(match e {
            ast::Expr::Num { text, binary, pos } => self.number(text, *binary, *pos)?,
            ast::Expr::Str { text, kind, pos } => self.string(text, *kind, *pos)?,
            ast::Expr::Ref(r) => self.ref_expr(r)?,
            ast::Expr::Star(p) => return Err(self.err(*p, "'*' is not valid here")),
            ast::Expr::ISub(i, _) => mk(Ek::ISub(*i), Ty::fixed_bin(31, 0)),
            ast::Expr::Unary(op, x, _) => {
                let x = self.expr(x)?;
                match *op {
                    "-" => {
                        let x = self.to_arith(x);
                        let ty = x.ty.clone();
                        mk(Ek::Neg(x), ty)
                    }
                    "+" => self.to_arith(x),
                    _ => {
                        let x = self.to_bit(x);
                        let ty = x.ty.clone();
                        mk(Ek::Not(x), ty)
                    }
                }
            }
            ast::Expr::Binary(op, a, b, _) => {
                // an entry value compared with a procedure name
                let (ca, cb) = if matches!(*op, "=" | "¬=" | "^=" | "<>") {
                    (self.entry_constant(a), self.entry_constant(b))
                } else {
                    (None, None)
                };
                let (a, b) = match (ca, cb) {
                    (Some(x), None) => {
                        let y = self.expr(b)?;
                        if matches!(y.ty, Ty::Entry) {
                            (x, y)
                        } else {
                            (self.expr(a)?, y)
                        }
                    }
                    (None, Some(y)) => {
                        let x = self.expr(a)?;
                        if matches!(x.ty, Ty::Entry) {
                            (x, y)
                        } else {
                            (x, self.expr(b)?)
                        }
                    }
                    _ => (self.expr(a)?, self.expr(b)?),
                };
                match *op {
                    "+" => self.arith_op(ArOp::Add, a, b),
                    "-" => self.arith_op(ArOp::Sub, a, b),
                    "*" => self.arith_op(ArOp::Mul, a, b),
                    "/" => self.arith_op(ArOp::Div, a, b),
                    "**" => self.arith_op(ArOp::Pow, a, b),
                    "||" => self.concat(a, b),
                    "&" => self.bits(BitOp::And, a, b),
                    "|" => self.bits(BitOp::Or, a, b),
                    "¬" => self.bits(BitOp::Xor, a, b),
                    o => {
                        let c = match o {
                            "=" => CmpOp::Eq,
                            "¬=" => CmpOp::Ne,
                            "<" => CmpOp::Lt,
                            ">" => CmpOp::Gt,
                            "<=" | "¬>" => CmpOp::Le,
                            _ => CmpOp::Ge,
                        };
                        self.compare(c, a, b)
                    }
                }
            }
        })
    }

    /// Candidate variables for a (possibly qualified) name, innermost
    /// block first.
    pub fn resolve_var(&self, names: &[String]) -> Option<VarId> {
        let last = names.last()?;
        let mut b = Some(self.cur);
        while let Some(id) = b {
            if let Some(syms) = self.scopes[id as usize].names.get(last) {
                let vars: Vec<VarId> = syms
                    .iter()
                    .filter_map(|s| match s {
                        Sym::Var(v) => Some(*v),
                        _ => None,
                    })
                    .collect();
                // qualification: the containing names in order
                let matching: Vec<VarId> = vars
                    .iter()
                    .copied()
                    .filter(|&v| {
                        let mut chain = Vec::new();
                        let mut p = self.m.vars[v as usize].parent;
                        while let Some(x) = p {
                            chain.push(self.m.vars[x as usize].name.clone());
                            p = self.m.vars[x as usize].parent;
                        }
                        chain.reverse();
                        let mut it = chain.iter();
                        names[..names.len() - 1].iter().all(|q| it.any(|c| c == q))
                    })
                    .collect();
                if matching.len() == 1 {
                    return Some(matching[0]);
                }
                if matching.len() > 1 {
                    // fully qualified or level-1 preferred
                    if let Some(v) = matching.iter().find(|&&v| {
                        let mut depth = 0;
                        let mut p = self.m.vars[v as usize].parent;
                        while let Some(x) = p {
                            depth += 1;
                            p = self.m.vars[x as usize].parent;
                        }
                        depth == names.len() - 1
                    }) {
                        return Some(*v);
                    }
                    return Some(matching[0]);
                }
            }
            b = self.m.blocks[id as usize].parent;
        }
        None
    }

    /// The symbol of a simple (unqualified) name, innermost first.
    pub fn sym(&self, name: &str) -> Option<Sym> {
        self.lookup(name).into_iter().map(|(_, s)| s).next()
    }

    /// The structure type of a HANDLE variable.
    pub fn handle_type(&self, v: VarId) -> Option<String> {
        if let Some(n) = self.handles.get(&v) {
            return Some(n.clone());
        }
        let var = &self.m.vars[v as usize];
        self.decl_ast
            .get(&var.root)?
            .iter()
            .find(|d| d.name == var.name && d.level == var.level)?
            .attrs
            .iter()
            .find_map(|a| match a {
                ast::Attr::Handle(Some(n)) => Some(n.clone()),
                _ => None,
            })
    }

    /// TYPE(h) (LRM, TYPE built-in function and pseudovariable): the typed
    /// structure located by the handle, as the BASED structure of its type
    /// with the handle as its locator (h => the whole structure).
    pub fn type_deref(&self, e: &ast::Expr) -> Option<ast::Expr> {
        let ast::Expr::Ref(r) = e else { return None };
        let [(name, lists)] = &r.parts[..] else {
            return None;
        };
        if name != "TYPE"
            || r.locator.is_some()
            || self.resolve_var(std::slice::from_ref(name)).is_some()
        {
            return None;
        }
        let [l] = &lists[..] else { return None };
        let [ast::Expr::Ref(h)] = &l[..] else {
            return None;
        };
        let v = self.resolve_var(&self.ref_names(h))?;
        let t = self.handle_type(v)?;
        Some(ast::Expr::Ref(ast::Ref {
            locator: Some(Box::new(h.clone())),
            parts: vec![(format!("%{t}"), Vec::new())],
            pos: r.pos,
        }))
    }

    /// The qualified names of a reference; after a handle (h => x) they
    /// are in the BASED structure of its type.
    pub fn ref_names(&self, r: &ast::Ref) -> Vec<String> {
        let mut names: Vec<String> = r.parts.iter().map(|p| p.0.clone()).collect();
        if !names[0].starts_with('%')
            && let Some(l) = &r.locator
            && let Some(v) = self.resolve_var(&self.ref_names(l))
            && let Some(t) = self.handle_type(v)
        {
            names.insert(0, format!("%{t}"));
        }
        names
    }

    /// A variable reference with its subscripts.
    pub fn reference(&mut self, r: &ast::Ref, allow_aggregate: bool) -> Result<Ref> {
        let names = self.ref_names(r);
        let v = match self.resolve_var(&names) {
            Some(v) => v,
            None if names.len() == 1 && r.parts[0].1.is_empty() => {
                self.implicit_var(&names[0], r.pos)?
            }
            None => return Err(self.err(r.pos, format!("{} is not declared", names.join(".")))),
        };
        let mut subs = Vec::new();
        for (_, lists) in &r.parts {
            for l in lists {
                for a in l {
                    if let ast::Expr::Star(_) = a {
                        subs.push(None);
                    } else {
                        let x = self.expr(a)?;
                        let x = self.to_arith(x);
                        subs.push(Some(self.conv(x, &Ty::fixed_bin(31, 0))));
                    }
                }
            }
        }
        let ndims = self.m.vars[v as usize].dims.len();
        if !subs.is_empty() && subs.len() != ndims {
            return Err(self.err(
                r.pos,
                format!(
                    "{} needs {ndims} subscripts, {} given",
                    names.join("."),
                    subs.len()
                ),
            ));
        }
        let aggregate = (subs.is_empty() && ndims > 0)
            || subs.iter().any(|s| s.is_none())
            || self.m.vars[v as usize].ty.is_none();
        if aggregate && !allow_aggregate {
            return Err(self.err(r.pos, format!("{} is an aggregate", names.join("."))));
        }
        if subs.is_empty() {
            subs = vec![None; ndims];
        }
        let locator = match &r.locator {
            Some(l) => {
                let x = self.ref_expr(l)?;
                Some(Box::new(self.conv(x, &Ty::Pointer)))
            }
            None => None,
        };
        Ok(Ref {
            var: v,
            subs,
            locator,
        })
    }

    /// Whether a reference has free (`*` or omitted) dimensions or is a
    /// structure.
    pub fn is_aggregate(&self, r: &Ref) -> bool {
        r.subs.iter().any(|s| s.is_none()) || self.m.vars[r.var as usize].ty.is_none()
    }

    /// Loads a scalar reference; aggregates are replaced by their element
    /// at the current aggregate index when inside an aggregate assignment.
    pub fn load(&self, r: Ref, pos: Pos) -> Result<Expr> {
        let v = &self.m.vars[r.var as usize];
        if self.is_aggregate(&r) {
            if self.index_rank > 0 && v.ty.is_some() {
                let r = self.fill_index(r);
                let ty = v.ty.clone().unwrap();
                return Ok(mk(Ek::Load(r), ty));
            }
            let ty = char_any();
            return Ok(mk(Ek::Aggregate(r), ty));
        }
        let ty =
            v.ty.clone()
                .ok_or_else(|| self.err(pos, "structure used as a scalar"))?;
        Ok(mk(Ek::Load(r), ty))
    }

    /// Replaces the free subscripts of a reference by aggregate indexes.
    pub fn fill_index(&self, mut r: Ref) -> Ref {
        let mut k = 0u8;
        for s in r.subs.iter_mut() {
            if s.is_none() {
                *s = Some(mk(Ek::Index(k), Ty::fixed_bin(31, 0)));
                k += 1;
            }
        }
        r
    }

    /// A reference in an expression: a variable, named constant, label,
    /// file, function invocation or built-in.
    pub fn ref_expr(&mut self, r: &ast::Ref) -> Result<Expr> {
        let names: Vec<String> = r.parts.iter().map(|p| p.0.clone()).collect();
        // q.name: a named constant of a qualify block
        if names.len() > 1
            && r.locator.is_none()
            && r.parts.iter().all(|p| p.1.is_empty())
            && let Some(Sym::Const(x)) = self.sym(&names.join("."))
        {
            return Ok(x);
        }
        if names.len() == 1 && r.locator.is_none() {
            let name = &names[0];
            let args: &Vec<Vec<ast::Expr>> = &r.parts[0].1;
            let sym = self.lookup(name).into_iter().next().map(|(_, s)| s);
            match sym {
                Some(Sym::Var(v)) => {
                    if let Some((callee, a, returns)) = self.entry_var_call(v, r)? {
                        let returns = returns.ok_or_else(|| {
                            self.err(r.pos, format!("{name} has no RETURNS attribute"))
                        })?;
                        return Ok(mk(Ek::Call(callee, a), returns));
                    }
                }
                None => {}
                Some(Sym::Const(x)) => return Ok(x),
                Some(Sym::Label(l)) => return Ok(mk(Ek::Label(l), Ty::Label)),
                Some(Sym::Format(_)) => {
                    return Err(self.err(r.pos, "format label used in an expression"));
                }
                Some(Sym::File(f)) => return Ok(mk(Ek::FileConst(f), Ty::File)),
                Some(Sym::Proc(p)) => {
                    if args.is_empty() && self.m.procs[p as usize].returns.is_none() {
                        return Ok(mk(Ek::EntryConst(p), Ty::Entry));
                    }
                    return self.call_expr(
                        Callee::Proc(p),
                        args.first().map(|v| v.as_slice()).unwrap_or(&[]),
                        r.pos,
                    );
                }
                Some(Sym::Entry(p, k)) => {
                    return self.call_expr(
                        Callee::Entry(p, k),
                        args.first().map(|v| v.as_slice()).unwrap_or(&[]),
                        r.pos,
                    );
                }
                Some(Sym::EntryDecl(d)) => {
                    let callee = self.external_callee(&d.name);
                    return self.call_entry_decl(
                        callee,
                        &d,
                        args.first().map(|v| v.as_slice()).unwrap_or(&[]),
                        r.pos,
                    );
                }
                Some(Sym::Builtin(b)) => {
                    return self.builtin(b, args.first().map(|v| v.as_slice()), r.pos);
                }
                Some(Sym::Cond(_)) => {
                    return Err(self.err(r.pos, format!("condition {name} used in an expression")));
                }
                Some(Sym::Generic(alts)) => {
                    let args = args.first().map(|v| v.as_slice()).unwrap_or(&[]);
                    let entry = self.generic_choice(&alts, args, r.pos)?;
                    let mut chosen = r.clone();
                    chosen.parts[0].0 = entry;
                    return self.ref_expr(&chosen);
                }
            }
            if self.resolve_var(&names).is_none() {
                // the CICS translator's constants
                if matches!(name.as_str(), "DFHRESP" | "DFHVALUE")
                    && let [arg] = args.first().map(Vec::as_slice).unwrap_or(&[])
                    && let ast::Expr::Ref(c) = arg
                {
                    let cond = c.parts[0].0.as_str();
                    let v = if name == "DFHRESP" {
                        zeus_cobol::front::cics::resp_value(cond)
                    } else {
                        zeus_cobol::front::cics::cvda_value(cond)
                    };
                    let v =
                        v.ok_or_else(|| self.err(r.pos, format!("{name}({cond}) is not known")))?;
                    return Ok(mk(Ek::Fixed(i128::from(v), 0), Ty::fixed_bin(31, 0)));
                }
                if let Some(b) = crate::builtin::lookup(name) {
                    return self.builtin(b, args.first().map(|v| v.as_slice()), r.pos);
                }
                if !args.is_empty() {
                    // an undeclared function: external entry
                    let callee = self.external_callee(name);
                    let c = name.chars().next().unwrap_or('A');
                    let returns = if ('I'..='N').contains(&c) {
                        Ty::fixed_bin(15, 0)
                    } else {
                        Ty::Float { dec: true, p: 6 }
                    };
                    let d = EntryDecl {
                        name: name.clone(),
                        params: None,
                        returns: Some(returns),
                    };
                    return self.call_entry_decl(callee, &d, &args[0], r.pos);
                }
            }
        }
        let rr = self.reference(r, true)?;
        // an ENTRY variable invoked with arguments is not supported
        self.load(rr, r.pos)
    }

    /// The entry of a GENERIC reference its arguments select.
    fn generic_choice(
        &mut self,
        alts: &[ast::GenericAlt],
        args: &[ast::Expr],
        pos: Pos,
    ) -> Result<String> {
        let mut tys = Vec::new();
        for a in args {
            tys.push(self.expr(a)?.ty);
        }
        let mut otherwise = None;
        for alt in alts {
            match &alt.when {
                None => otherwise = Some(alt.entry.clone()),
                Some(descs) => {
                    if descs.len() == tys.len()
                        && descs.iter().zip(&tys).all(|(d, t)| generic_matches(d, t))
                    {
                        return Ok(alt.entry.clone());
                    }
                }
            }
        }
        otherwise.ok_or_else(|| self.err(pos, "no GENERIC alternative matches the arguments"))
    }

    /// The ORDINAL type of an expression: a variable or member of one, or
    /// ORDINALSUCC / ORDINALPRED of one.
    pub fn ordinal_of(&self, e: &ast::Expr) -> Option<usize> {
        let ast::Expr::Ref(r) = e else { return None };
        if r.parts.len() != 1 {
            return None;
        }
        let (name, lists) = &r.parts[0];
        if let Some(&o) = self.ordinal_members.get(name) {
            return Some(o);
        }
        match self.sym(name) {
            Some(Sym::Var(v)) => self.ordinal_vars.get(&v).copied(),
            None | Some(Sym::Builtin(_))
                if matches!(name.as_str(), "ORDINALSUCC" | "ORDINALPRED") =>
            {
                self.ordinal_of(lists.first()?.first()?)
            }
            None | Some(Sym::Builtin(_)) if matches!(name.as_str(), "FIRST" | "LAST") => {
                let ast::Expr::Ref(ty) = lists.first()?.first()? else {
                    return None;
                };
                self.ordinals.iter().position(|(name, _)| name == ty.name())
            }
            _ => None,
        }
    }

    /// The members of ORDINAL type `o` as data for the VM: each value (8
    /// bytes) and name (length byte, ASCII).
    fn ordinal_table(&self, o: usize) -> Expr {
        let mut t = Vec::new();
        for (n, v) in &self.ordinals[o].1 {
            t.extend(v.to_be_bytes());
            t.push(n.len() as u8);
            t.extend(n.as_bytes());
        }
        mk(Ek::Char(t), Ty::char(0))
    }

    /// A procedure name used as an entry value (assigned to an ENTRY
    /// variable, passed for an ENTRY parameter, compared with one).
    pub fn entry_constant(&self, a: &ast::Expr) -> Option<Expr> {
        let ast::Expr::Ref(r) = a else { return None };
        if r.parts.len() != 1 || !r.parts[0].1.is_empty() || r.locator.is_some() {
            return None;
        }
        match self.sym(&r.parts[0].0) {
            Some(Sym::Proc(p)) => Some(mk(Ek::EntryConst(p), Ty::Entry)),
            _ => None,
        }
    }

    /// Whether `r` invokes an ENTRY variable (has an argument list after
    /// its subscripts).
    pub fn entry_invocation(&self, r: &ast::Ref) -> bool {
        if r.parts.len() != 1 {
            return false;
        }
        match self.sym(&r.parts[0].0) {
            Some(Sym::Var(v)) => {
                let var = &self.m.vars[v as usize];
                matches!(var.ty, Some(Ty::Entry))
                    && r.parts[0].1.len() > usize::from(!var.dims.is_empty())
            }
            _ => false,
        }
    }

    /// An expression where an entry value is expected.
    pub fn entry_expr(&mut self, a: &ast::Expr) -> Result<Expr> {
        match self.entry_constant(a) {
            Some(x) => Ok(x),
            None => self.expr(a),
        }
    }

    /// A call through ENTRY variable `v` as `r` references it (an element
    /// of an array of them takes its subscripts first): the callee, the
    /// arguments and the RETURNS type; None without an argument list.
    fn entry_var_call(&mut self, v: VarId, r: &ast::Ref) -> Result<Option<EntryCall>> {
        if !matches!(self.m.vars[v as usize].ty, Some(Ty::Entry)) || r.parts.len() != 1 {
            return Ok(None);
        }
        let sub = usize::from(!self.m.vars[v as usize].dims.is_empty());
        let lists = &r.parts[0].1;
        if lists.len() <= sub {
            return Ok(None);
        }
        let mut target = r.clone();
        target.parts[0].1.truncate(sub);
        let rr = self.reference(&target, true)?;
        let e = self.load(rr, r.pos)?;
        let sig = self.entry_sigs.get(&v).cloned();
        let params = sig.as_ref().and_then(|d| d.params.clone());
        let a = self.args(params.as_deref(), &lists[sub])?;
        Ok(Some((Callee::Var(e), a, sig.and_then(|d| d.returns))))
    }

    /// The callee for an external name: a procedure of this compilation
    /// or one resolved at run time.
    pub fn external_callee(&self, name: &str) -> Callee {
        for (i, p) in self.m.procs.iter().enumerate() {
            if p.external && p.name == name {
                return Callee::Proc(i as ProcId);
            }
        }
        Callee::External(name.to_string())
    }

    fn param_types(&self, callee: &Callee) -> Option<Vec<Option<Ty>>> {
        let vars = match callee {
            Callee::Proc(p) => self.m.procs[*p as usize].params.clone(),
            Callee::Entry(p, k) => self.m.procs[*p as usize]
                .entries
                .get(*k)
                .map(|e| e.1.clone())?,
            _ => return None,
        };
        Some(
            vars.iter()
                .map(|v| {
                    let var = &self.m.vars[*v as usize];
                    if var.dims.is_empty() {
                        var.ty.clone()
                    } else {
                        None
                    }
                })
                .collect(),
        )
    }

    /// Arguments of a call: by reference when the argument is a variable
    /// matching the parameter, otherwise a dummy.
    pub fn args(&mut self, params: Option<&[Option<Ty>]>, args: &[ast::Expr]) -> Result<Vec<Arg>> {
        let mut out = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let pty = params.and_then(|p| p.get(i).cloned()).flatten();
            if matches!(pty, Some(Ty::Entry))
                && let Some(x) = self.entry_constant(a)
            {
                out.push(Arg::Dummy(x));
                continue;
            }
            if let ast::Expr::Star(_) = a {
                out.push(Arg::Omitted);
                continue;
            }
            // a variable reference (not parenthesised)
            if let ast::Expr::Ref(r) = a {
                let names: Vec<String> = r.parts.iter().map(|p| p.0.clone()).collect();
                let is_var = matches!(self.sym(&names[0]), Some(Sym::Var(_)) | None)
                    && self.resolve_var(&names).is_some()
                    && !self.entry_invocation(r);
                if is_var {
                    let rr = self.reference(r, true)?;
                    let vty = self.m.vars[rr.var as usize].ty.clone();
                    let matches = match (&pty, &vty) {
                        (None, _) => true,
                        (Some(p), Some(v)) => types_match(p, v),
                        _ => false,
                    };
                    if self.is_aggregate(&rr) || matches {
                        out.push(Arg::Ref(rr));
                        continue;
                    }
                    let x = self.load(rr, r.pos)?;
                    let target = resolve_star(pty.as_ref().unwrap(), &x.ty);
                    out.push(Arg::Dummy(self.conv(x, &target)));
                    continue;
                }
            }
            let x = self.expr(a)?;
            let x = match &pty {
                Some(p) => {
                    let target = resolve_star(p, &x.ty);
                    self.conv(x, &target)
                }
                None => x,
            };
            out.push(Arg::Dummy(x));
        }
        Ok(out)
    }

    fn call_expr(&mut self, callee: Callee, args: &[ast::Expr], pos: Pos) -> Result<Expr> {
        let params = self.param_types(&callee);
        let returns = match &callee {
            Callee::Proc(p) | Callee::Entry(p, _) => self.m.procs[*p as usize].returns.clone(),
            _ => None,
        };
        let returns =
            returns.ok_or_else(|| self.err(pos, "procedure without RETURNS used as a function"))?;
        let a = self.args(params.as_deref(), args)?;
        Ok(mk(Ek::Call(callee, a), returns))
    }

    fn call_entry_decl(
        &mut self,
        callee: Callee,
        d: &EntryDecl,
        args: &[ast::Expr],
        pos: Pos,
    ) -> Result<Expr> {
        let params = match &callee {
            Callee::Proc(_) => self.param_types(&callee),
            _ => d.params.clone(),
        };
        let returns = d
            .returns
            .clone()
            .or_else(|| match &callee {
                Callee::Proc(p) => self.m.procs[*p as usize].returns.clone(),
                _ => None,
            })
            .ok_or_else(|| self.err(pos, format!("{} has no RETURNS attribute", d.name)))?;
        let a = self.args(params.as_deref(), args)?;
        Ok(mk(Ek::Call(callee, a), returns))
    }

    /// A CALL statement's callee and arguments.
    pub fn call_stmt(&mut self, r: &ast::Ref) -> Result<Stmt> {
        let name = r.parts[0].0.clone();
        let args: &[ast::Expr] = r.parts[0].1.first().map(|v| v.as_slice()).unwrap_or(&[]);
        match self.sym(&name) {
            Some(Sym::Proc(p)) => {
                let params = self.param_types(&Callee::Proc(p));
                let a = self.args(params.as_deref(), args)?;
                Ok(Stmt::Call(Callee::Proc(p), a))
            }
            Some(Sym::Entry(p, k)) => {
                let params = self.param_types(&Callee::Entry(p, k));
                let a = self.args(params.as_deref(), args)?;
                Ok(Stmt::Call(Callee::Entry(p, k), a))
            }
            Some(Sym::EntryDecl(d)) => {
                let callee = self.external_callee(&d.name);
                let params = match &callee {
                    Callee::Proc(_) => self.param_types(&callee),
                    _ => d.params.clone(),
                };
                let a = self.args(params.as_deref(), args)?;
                Ok(Stmt::Call(callee, a))
            }
            Some(Sym::Builtin(b)) => self.call_builtin(b, args, r.pos),
            Some(Sym::Generic(alts)) => {
                let entry = self.generic_choice(&alts, args, r.pos)?;
                let mut chosen = r.clone();
                chosen.parts[0].0 = entry;
                self.call_stmt(&chosen)
            }
            Some(Sym::Var(v)) if matches!(self.m.vars[v as usize].ty, Some(Ty::Entry)) => {
                let mut with_args = r.clone();
                // CALL E; without arguments
                let sub = usize::from(!self.m.vars[v as usize].dims.is_empty());
                if with_args.parts[0].1.len() <= sub {
                    with_args.parts[0].1.push(Vec::new());
                }
                let (callee, a, _) = self
                    .entry_var_call(v, &with_args)?
                    .ok_or_else(|| self.err(r.pos, "CALL of an ENTRY variable"))?;
                Ok(Stmt::Call(callee, a))
            }
            Some(_) => Err(self.err(r.pos, format!("{name} cannot be called"))),
            None => {
                if let Some(b) = crate::builtin::lookup(&name) {
                    return self.call_builtin(b, args, r.pos);
                }
                let callee = self.external_callee(&name);
                let params = self.param_types(&callee);
                let a = self.args(params.as_deref(), args)?;
                Ok(Stmt::Call(callee, a))
            }
        }
    }

    fn call_builtin(&mut self, b: Bif, args: &[ast::Expr], pos: Pos) -> Result<Stmt> {
        use crate::builtin::Bif::*;
        match b {
            PliRetC => {
                let x = self.expr(
                    args.first()
                        .ok_or_else(|| self.err(pos, "PLIRETC needs an argument"))?,
                )?;
                let x = self.to_arith(x);
                Ok(Stmt::CallBuiltin(
                    b,
                    vec![self.conv(x, &Ty::fixed_bin(31, 0))],
                ))
            }
            // PLIDUMP(options, title): the options are kept for S (stop)
            PliDump => {
                let mut v = Vec::new();
                for a in args {
                    let x = self.expr(a)?;
                    v.push(self.to_char(x));
                }
                Ok(Stmt::CallBuiltin(b, v))
            }
            // storage of NEW is not reused
            PliFree => {
                for a in args {
                    self.expr(a)?;
                }
                Ok(Stmt::CallBuiltin(PliDump, Vec::new()))
            }
            // CALL QUICKSORT(x [,n [,m]]): sorts x in place
            QuickSort | QuickSortX => {
                let e = self.array_search(b, args, pos)?;
                Ok(Stmt::CallBuiltin(b, vec![e]))
            }
            PliFill | PliMove | PliTran11 | PliTran12 | PliTran21 | PliTran22 => {
                let mut v = Vec::new();
                for a in args {
                    v.push(self.expr(a)?);
                }
                Ok(Stmt::CallBuiltin(b, v))
            }
            // PLIASCII(x, y, z), PLIEBCDIC(x, y, z): z bytes at y converted
            // to x (LRM); x and y are pointers or OFFSETs with an area
            PliAscii | PliEbcdic => {
                let [x, y, z] = args else {
                    return Err(self.err(pos, format!("{b:?} needs three arguments")));
                };
                let mut v = Vec::new();
                for a in [x, y] {
                    let e = self.expr(a)?;
                    if !matches!(e.ty, Ty::Pointer | Ty::Offset(Some(_))) {
                        return Err(self.err(
                            pos,
                            format!("{b:?}: x and y must be POINTER or OFFSET with an AREA"),
                        ));
                    }
                    v.push(self.conv(e, &Ty::Pointer));
                }
                let z = self.expr(z)?;
                let z = self.to_arith(z);
                v.push(self.conv(z, &Ty::fixed_bin(31, 0)));
                Ok(Stmt::CallBuiltin(b, v))
            }
            // CALL PLISRTx(sort, record, storage, retcode [,input]
            // [,output] [,prefix, message level, technique])
            PliSrtA | PliSrtB | PliSrtC | PliSrtD => {
                let exits = match b {
                    PliSrtA => 0,
                    PliSrtD => 2,
                    _ => 1,
                };
                if args.len() < 4 + exits || args.len() > 7 + exits {
                    return Err(self.err(pos, format!("{b:?}: wrong number of arguments")));
                }
                let sort = self.expr(&args[0])?;
                let sort = self.to_char(sort);
                let record = self.expr(&args[1])?;
                let record = self.to_char(record);
                self.expr(&args[2])?;
                let (rc, _) = self.target(&args[3])?;
                let routine = |c: &mut Compiler, k: usize| c.entry_expr(&args[4 + k]);
                let (input, output) = match b {
                    PliSrtA => (None, None),
                    PliSrtB => (Some(routine(self, 0)?), None),
                    PliSrtC => (None, Some(routine(self, 0)?)),
                    _ => (Some(routine(self, 0)?), Some(routine(self, 1)?)),
                };
                // data set prefix, message level and technique: no effect
                for a in &args[4 + exits..] {
                    self.expr(a)?;
                }
                Ok(Stmt::Sort {
                    sort,
                    record,
                    rc,
                    input,
                    output,
                })
            }
            // CALL PLICKPT [(ddname [,check-id [,org [,code]]])] (PG)
            PliCkpt => {
                if args.len() > 4 {
                    return Err(self.err(pos, "PLICKPT takes at most four arguments"));
                }
                let mut v = Vec::new();
                for a in args.iter().take(3) {
                    let x = self.expr(a)?;
                    v.push(self.to_char(x));
                }
                let code = match args.get(3) {
                    Some(a) => Some(self.target(a)?.0),
                    None => None,
                };
                Ok(Stmt::Checkpoint { args: v, code })
            }
            // PLIPARSE(input, x1, s1, ... [,xn+1]) (LRM): 3 to 64 arguments;
            // the targets are CHARACTER references or *
            PliParse => {
                if args.len() < 3 || args.len() > 64 {
                    return Err(self.err(pos, "PLIPARSE needs 3 to 64 arguments"));
                }
                let input = self.expr(&args[0])?;
                let input = self.to_char(input);
                let target = |c: &mut Compiler, a: &ast::Expr| -> Result<Option<Target>> {
                    if matches!(a, ast::Expr::Star(_)) {
                        return Ok(None);
                    }
                    let (t, ty) = c.target(a)?;
                    if !ty.as_ref().is_some_and(Ty::is_char) {
                        return Err(c.err(pos, "PLIPARSE: a target must be CHARACTER"));
                    }
                    Ok(Some(t))
                };
                let rest = &args[1..];
                let mut pairs = Vec::new();
                for p in rest.chunks(2) {
                    if let [t, s] = p {
                        let t = target(self, t)?;
                        let s = self.expr(s)?;
                        if !s.ty.is_char() {
                            return Err(self.err(pos, "PLIPARSE: a separator must be CHARACTER"));
                        }
                        pairs.push((t, s));
                    }
                }
                let last = if rest.len() % 2 == 1 {
                    Some(target(self, &rest[rest.len() - 1])?)
                } else {
                    None
                };
                Ok(Stmt::Parse { input, pairs, last })
            }
            // PLIATTN raises ATTENTION (LRM)
            PliAttn => Ok(Stmt::CallBuiltin(b, Vec::new())),
            // PLICANC cancels the automatic restart facility, which Zeus
            // does not have: nothing to do
            PliCanc => Ok(Stmt::CallBuiltin(PliDump, Vec::new())),
            // PLIDELETE(x) is PLIFREE(PTRVALUE(x)) (LRM); storage of NEW is
            // not reused, as for PLIFREE
            PliDelete => {
                let [x] = args else {
                    return Err(self.err(pos, "PLIDELETE needs a handle"));
                };
                self.expr(x)?;
                Ok(Stmt::CallBuiltin(PliDump, Vec::new()))
            }
            // LOCNEWSPACE(x [,a]), LOCNEWVALUE(v, x [,a]) (LRM)
            LocNewSpace | LocNewValue => {
                let (v, rest) = if b == LocNewValue {
                    let (v, rest) = args
                        .split_first()
                        .ok_or_else(|| self.err(pos, "LOCNEWVALUE needs a value"))?;
                    (Some(v), rest)
                } else {
                    (None, args)
                };
                let (Some(ast::Expr::Ref(x)), 1..=2) = (rest.first(), rest.len()) else {
                    return Err(self.err(pos, format!("{b:?} needs an OFFSET with LOCATES")));
                };
                let xr = self.reference(x, true)?;
                let (area, ty) = self.locates_area(&xr, rest.get(1), pos)?;
                let value = match v {
                    Some(v) => {
                        let x = self.expr(v)?;
                        Some(self.conv(x, &ty))
                    }
                    None => None,
                };
                Ok(Stmt::LocNew {
                    target: Target::Ref(xr),
                    area,
                    ty,
                    value,
                })
            }
            _ => Err(self.err(pos, format!("built-in subroutine {b:?} is not supported"))),
        }
    }

    /// The area and the located type of an OFFSET with LOCATES: the area
    /// given, else the one in its OFFSET attribute.
    pub fn locates_area(&mut self, xr: &Ref, a: Option<&ast::Expr>, pos: Pos) -> Result<(Ref, Ty)> {
        let Some(&h) = self.locates.get(&xr.var) else {
            return Err(self.err(pos, "an OFFSET with the LOCATES attribute is needed"));
        };
        let ty = self.m.vars[h as usize].ty.clone().unwrap();
        let area = match a {
            Some(ast::Expr::Ref(a)) => {
                let ar = self.reference(a, true)?;
                if !matches!(self.m.vars[ar.var as usize].ty, Some(Ty::Area(_))) {
                    return Err(self.err(pos, "not an AREA reference"));
                }
                ar
            }
            Some(_) => return Err(self.err(pos, "not an AREA reference")),
            None => match self.m.vars[xr.var as usize].ty {
                Some(Ty::Offset(Some(a))) => Ref {
                    var: a,
                    subs: Vec::new(),
                    locator: None,
                },
                _ => return Err(self.err(pos, "the OFFSET has no AREA; give the area")),
            },
        };
        Ok((area, ty))
    }

    /// LOCVAL(x [,a]): the based variable of the located type at the
    /// offset x in the area.
    fn locval_ref(&mut self, args: &[ast::Expr], pos: Pos) -> Result<(Ref, Ty)> {
        let (Some(ast::Expr::Ref(x)), 1..=2) = (args.first(), args.len()) else {
            return Err(self.err(pos, "LOCVAL needs an OFFSET with LOCATES"));
        };
        let xr = self.reference(x, true)?;
        let (area, ty) = self.locates_area(&xr, args.get(1), pos)?;
        let h = self.locates[&xr.var];
        let off = self.load(xr, pos)?;
        let ptr = mk(Ek::RefBuiltin(Bif::PointerOf, area, vec![off]), Ty::Pointer);
        Ok((
            Ref {
                var: h,
                subs: Vec::new(),
                locator: Some(Box::new(ptr)),
            },
            ty,
        ))
    }

    /// LOCSTG: the sizes of the located types of the OFFSETs with LOCATES
    /// in v, times their elements (the dimensions not given a subscript
    /// in the reference). Zeus needs constant bounds here.
    fn locstg(&mut self, v: VarId, fixed: &[bool], pos: Pos) -> Result<u32> {
        let var = &self.m.vars[v as usize];
        if let Some(&h) = self.locates.get(&v) {
            let mut n = self.m.vars[h as usize].size;
            for (k, d) in var.dims.iter().enumerate() {
                if fixed.get(k).copied().unwrap_or(false) {
                    continue;
                }
                let (crate::ir::Bound::Const(l), crate::ir::Bound::Const(u)) = (d.lb, d.ub) else {
                    return Err(
                        self.err(pos, "LOCSTG with non-constant bounds is not supported yet")
                    );
                };
                n *= (u - l + 1).max(0) as u32;
            }
            return Ok(n);
        }
        let mut n = 0;
        for m in var.members.clone() {
            n += self.locstg(m, fixed, pos)?;
        }
        Ok(n)
    }

    /// QUICKSORT(x [,n [,m]]) and BINSEARCH(x, y [,n [,m]]) on a
    /// one-dimensional array x: the key y keeps its type, n and m are
    /// FIXED BIN(31).
    fn array_search(&mut self, b: Bif, args: &[ast::Expr], pos: Pos) -> Result<Expr> {
        let Some(ast::Expr::Ref(arr)) = args.first() else {
            return Err(self.err(pos, format!("{b:?} needs an array")));
        };
        let ar = self.reference(arr, true)?;
        let v = &self.m.vars[ar.var as usize];
        let free = ar.subs.iter().filter(|s| s.is_none()).count();
        let rank = if ar.subs.is_empty() {
            v.dims.len()
        } else {
            free
        };
        if rank != 1 || v.ty.is_none() {
            return Err(self.err(
                pos,
                format!("{b:?} needs a one-dimensional array of scalars"),
            ));
        }
        let mut rest = Vec::new();
        let mut it = args[1..].iter();
        // the key (BINSEARCH), the key's address (BINSEARCHX) and the
        // compare function (the X forms) keep their types
        let fixed = match b {
            Bif::BinSearch | Bif::QuickSortX => 1,
            Bif::BinSearchX => 2,
            _ => 0,
        };
        for k in 0..fixed {
            let y = it
                .next()
                .ok_or_else(|| self.err(pos, format!("{b:?} needs more arguments")))?;
            // the compare function is an entry value, not invoked here
            let last = k + 1 == fixed && matches!(b, Bif::QuickSortX | Bif::BinSearchX);
            match self.entry_constant(y).filter(|_| last) {
                Some(e) => rest.push(e),
                None => rest.push(self.expr(y)?),
            }
        }
        for a in it {
            let x = self.expr(a)?;
            let x = self.to_arith(x);
            rest.push(self.conv(x, &Ty::fixed_bin(31, 0)));
        }
        Ok(mk(Ek::RefBuiltin(b, ar, rest), Ty::fixed_bin(31, 0)))
    }

    /// A built-in function reference.
    pub fn builtin(&mut self, b: Bif, args: Option<&[ast::Expr]>, pos: Pos) -> Result<Expr> {
        use crate::builtin::Bif::*;
        let args = match args {
            Some(a) => a,
            None if b.no_args() => &[],
            None => return Err(self.err(pos, format!("built-in {b:?} needs arguments"))),
        };
        match b {
            Null => return Ok(mk(Ek::Null, Ty::Pointer)),
            OrdinalName | OrdinalSucc | OrdinalPred => {
                let [x] = args else {
                    return Err(self.err(pos, format!("{b:?} needs one argument")));
                };
                let o = self.ordinal_of(x).ok_or_else(|| {
                    self.err(pos, format!("{b:?}: the argument is not an ORDINAL"))
                })?;
                let v = self.expr(x)?;
                let v = self.conv(v, &Ty::fixed_bin(31, 0));
                let table = self.ordinal_table(o);
                let ty = if b == OrdinalName {
                    Ty::char_var(31)
                } else {
                    Ty::fixed_bin(31, 0)
                };
                return Ok(mk(Ek::Builtin(b, vec![v, table]), ty));
            }
            First | Last => {
                let o = match args {
                    [ast::Expr::Ref(r)] if r.parts.len() == 1 => {
                        self.ordinals.iter().position(|(n, _)| *n == r.parts[0].0)
                    }
                    _ => None,
                }
                .ok_or_else(|| self.err(pos, format!("{b:?} needs an ORDINAL type")))?;
                let members = &self.ordinals[o].1;
                let v = if b == First {
                    members.first()
                } else {
                    members.last()
                }
                .map_or(0, |m| m.1);
                return Ok(mk(Ek::Fixed(i128::from(v), 0), Ty::fixed_bin(31, 0)));
            }
            // POINTER(offset, area), OFFSET(pointer, area): the area is a
            // reference
            PointerOf | OffsetOf => {
                let [x, ast::Expr::Ref(area)] = args else {
                    return Err(self.err(pos, format!("{b:?} needs a locator and an area")));
                };
                let ar = self.reference(area, true)?;
                if !matches!(self.m.vars[ar.var as usize].ty, Some(Ty::Area(_))) {
                    return Err(self.err(pos, format!("{b:?}: the second argument is not an AREA")));
                }
                let x = self.expr(x)?;
                let rt = if b == PointerOf {
                    Ty::Pointer
                } else {
                    Ty::Offset(Some(ar.var))
                };
                return Ok(mk(Ek::RefBuiltin(b, ar, vec![x]), rt));
            }
            SysNull => return Ok(mk(Ek::SysNull, Ty::Pointer)),
            Real | Imag | Conjg => {
                let [x] = args else {
                    return Err(self.err(pos, format!("{b:?} needs one argument")));
                };
                let x = self.expr(x)?;
                let x = self.to_arith(x);
                let ct = match &x.ty {
                    Ty::Complex(p) => (**p).clone(),
                    t => t.clone(),
                };
                let ty = if b == Conjg {
                    Ty::Complex(Box::new(ct.clone()))
                } else {
                    ct
                };
                let x = self.conv(
                    x,
                    &Ty::Complex(Box::new(ty.complex_part().unwrap_or(&ty).clone())),
                );
                return Ok(mk(Ek::Builtin(b, vec![x]), ty));
            }
            Complex => {
                let [x, y] = args else {
                    return Err(self.err(pos, "COMPLEX needs two arguments"));
                };
                let x = self.expr(x)?;
                let x = self.to_arith(x);
                let y = self.expr(y)?;
                let y = self.to_arith(y);
                let ct = arith_result("+", &x.ty, &y.ty);
                let (x, y) = (self.conv(x, &ct), self.conv(y, &ct));
                return Ok(mk(Ek::Builtin(b, vec![x, y]), Ty::Complex(Box::new(ct))));
            }
            Abs if args.len() == 1 => {
                let x = self.expr(&args[0])?;
                if let Ty::Complex(p) = &x.ty {
                    let ty = crate::types::to_float_ty(p);
                    return Ok(mk(Ek::Builtin(b, vec![x]), ty));
                }
            }
            // GRAPHIC(x [,n]), WIDECHAR(x [,n])
            Graphic | Widechar => {
                let x = args
                    .first()
                    .ok_or_else(|| self.err(pos, format!("{b:?} needs an argument")))?;
                let x = self.expr(x)?;
                let len = match args.get(1) {
                    Some(n) => Ext::Const(
                        self.const_int(n)
                            .filter(|n| *n >= 0)
                            .ok_or_else(|| self.err(pos, format!("{b:?}: a constant length")))?
                            as u32,
                    ),
                    None => match &x.ty {
                        Ty::Char {
                            len: Ext::Const(n),
                            var: Varying::Fixed,
                        } => Ext::Const(*n),
                        _ => Ext::Star,
                    },
                };
                let var = if matches!(len, Ext::Const(_)) {
                    Varying::Fixed
                } else {
                    Varying::Varying
                };
                let ty = Ty::Wchar {
                    len,
                    var,
                    graphic: b == Graphic,
                };
                return Ok(self.conv(x, &ty));
            }
            New => {
                let t = match args {
                    [ast::Expr::Ref(r)] if r.parts.len() == 1 => r.parts[0]
                        .0
                        .strip_prefix(':')
                        .and_then(|t| t.strip_suffix(':'))
                        .map(str::to_string),
                    _ => None,
                }
                .filter(|t| self.structs.contains_key(t))
                .ok_or_else(|| self.err(pos, "NEW needs a structure type :t:"))?;
                let rr = self.reference(&ast::Ref::simple(&format!("%{t}"), pos), true)?;
                return Ok(mk(Ek::RefBuiltin(b, rr, Vec::new()), Ty::Pointer));
            }
            // program information known at compile time (Language Reference:
            // PROCEDURENAME, PACKAGENAME, SOURCEFILE, SOURCELINE, ISMAIN,
            // MAINNAME)
            ProcedureName | PackageName | SourceFile | SourceLine | IsMain | MainName => {
                return self.program_info(b, pos);
            }
            // ALLCOMPARE(x, y [,z]): every leaf element of x compared with the
            // corresponding one of y by z (EQ, LE, LT, GT, GE, NE; EQ when
            // omitted), x and y similar structures (LRM)
            AllCompare => {
                let structure = |c: &mut Self, e: Option<&ast::Expr>| -> Result<Ref> {
                    match e {
                        Some(ast::Expr::Ref(r)) => c.reference(r, true),
                        _ => Err(c.err(pos, "ALLCOMPARE requires structure references")),
                    }
                };
                let x = structure(self, args.first())?;
                let y = structure(self, args.get(1))?;
                let op = match args.get(2) {
                    None => CmpOp::Eq,
                    Some(ast::Expr::Str { text, .. }) => {
                        match text.to_ascii_uppercase().as_str() {
                            "EQ" => CmpOp::Eq,
                            "NE" => CmpOp::Ne,
                            "LT" => CmpOp::Lt,
                            "LE" => CmpOp::Le,
                            "GT" => CmpOp::Gt,
                            "GE" => CmpOp::Ge,
                            _ => return Err(self.err(
                                pos,
                                "ALLCOMPARE: the third argument must be EQ, LE, LT, GT, GE or NE",
                            )),
                        }
                    }
                    Some(_) => {
                        return Err(self.err(
                            pos,
                            "ALLCOMPARE: the third argument must be a CHAR(2) constant",
                        ));
                    }
                };
                fn leaves(m: &crate::ir::Module, v: VarId, out: &mut Vec<VarId>) {
                    let members = &m.vars[v as usize].members;
                    if members.is_empty() {
                        out.push(v);
                    }
                    for &k in members {
                        leaves(m, k, out);
                    }
                }
                let (mut lx, mut ly) = (Vec::new(), Vec::new());
                leaves(&self.m, x.var, &mut lx);
                leaves(&self.m, y.var, &mut ly);
                // arrays among the elements or of the structures are not
                // expanded here
                let flat = |c: &Self, r: &Ref, l: &[VarId]| {
                    r.subs.is_empty() && l.iter().all(|&v| c.m.vars[v as usize].dims.is_empty())
                };
                if lx.len() != ly.len()
                    || lx.len() < 2
                    || !flat(self, &x, &lx)
                    || !flat(self, &y, &ly)
                {
                    return Err(self.err(pos, "ALLCOMPARE of these structures is not supported yet (similar structures of scalars only)"));
                }
                let mut acc: Option<Expr> = None;
                for (a, b) in lx.iter().zip(&ly) {
                    let ea = self.load(
                        Ref {
                            var: *a,
                            subs: Vec::new(),
                            locator: x.locator.clone(),
                        },
                        pos,
                    )?;
                    let eb = self.load(
                        Ref {
                            var: *b,
                            subs: Vec::new(),
                            locator: y.locator.clone(),
                        },
                        pos,
                    )?;
                    let c = self.compare(op, ea, eb);
                    acc = Some(match acc {
                        None => c,
                        Some(p) => self.bits(BitOp::And, p, c),
                    });
                }
                return Ok(acc.unwrap());
            }
            // INDICATORS(x): the elements at the next logical level of the
            // structure x, a restricted expression (LRM)
            Indicators => {
                let structure = match args.first() {
                    Some(ast::Expr::Ref(r)) => match self.lookup(r.name()).into_iter().next() {
                        Some((_, Sym::Var(v))) => Some(v),
                        _ => None,
                    },
                    _ => None,
                };
                let n = structure
                    .map(|v| self.m.vars[v as usize].members.len())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| self.err(pos, "INDICATORS requires a structure"))?;
                return Ok(mk(Ek::Fixed(n as i128, 0), Ty::fixed_bin(31, 0)));
            }
            // CODEPAGE: the CODEPAGE compiler option (Programming Guide: the
            // default CCSID is 1140)
            CodePage => {
                return Ok(mk(
                    Ek::Fixed(i128::from(self.m.ccsid), 0),
                    Ty::fixed_bin(31, 0),
                ));
            }
            // BINSEARCH(x, y [,n [,m]]): the relative index of y in x, or 0
            BinSearch | BinSearchX => return self.array_search(b, args, pos),
            QuickSort | QuickSortX => {
                return Err(self.err(pos, format!("{b:?} is invoked with the CALL statement")));
            }
            // ALLOCATE(n [,x]), ALLOCNEXT(n, x), AVAILABLEAREA(x): x is an
            // AREA reference
            Allocate | AllocNext | AvailableArea => {
                let (n, area) = match (b, args) {
                    (Allocate, [n]) => (Some(n), None),
                    (Allocate | AllocNext, [n, ast::Expr::Ref(x)]) => (Some(n), Some(x)),
                    (AvailableArea, [ast::Expr::Ref(x)]) => (None, Some(x)),
                    _ => return Err(self.err(pos, format!("{b:?}: wrong arguments"))),
                };
                let mut rest = Vec::new();
                if let Some(n) = n {
                    let n = self.expr(n)?;
                    let n = self.to_arith(n);
                    rest.push(self.conv(n, &Ty::fixed_bin(31, 0)));
                }
                let rt = crate::builtin::result_type(b, &[], &[]).map_err(|e| self.err(pos, e))?;
                let Some(x) = area else {
                    return Ok(mk(Ek::Builtin(b, rest), rt));
                };
                let ar = self.reference(x, true)?;
                if !matches!(self.m.vars[ar.var as usize].ty, Some(Ty::Area(_))) {
                    return Err(self.err(pos, format!("{b:?}: the area argument is not an AREA")));
                }
                return Ok(mk(Ek::RefBuiltin(b, ar, rest), rt));
            }
            // XMLCHAR(x, p, n): x is a structure reference
            XmlChar => {
                let [ast::Expr::Ref(x), p, n] = args else {
                    return Err(self.err(pos, "XMLCHAR needs a structure, an address and a length"));
                };
                let xr = self.reference(x, true)?;
                if self.m.vars[xr.var as usize].ty.is_some() {
                    return Err(self.err(pos, "XMLCHAR: the first argument is not a structure"));
                }
                let p = self.expr(p)?;
                let p = self.conv(p, &Ty::Pointer);
                let n = self.expr(n)?;
                let n = self.to_arith(n);
                let n = self.conv(n, &Ty::fixed_bin(31, 0));
                return Ok(mk(Ek::RefBuiltin(b, xr, vec![p, n]), Ty::fixed_bin(31, 0)));
            }
            // INARRAY(x, y): x compared with each element of the array y
            InArray => {
                let [x, ast::Expr::Ref(arr)] = args else {
                    return Err(self.err(pos, "INARRAY needs a scalar and an array"));
                };
                let ar = self.reference(arr, true)?;
                if !self.is_aggregate(&ar) {
                    return Err(self.err(pos, "INARRAY: the second argument is not an array"));
                }
                let x = self.expr(x)?;
                return Ok(mk(Ek::RefBuiltin(b, ar, vec![x]), Ty::bit(1)));
            }
            // PICSPEC(x, 'pic'): only the type of x changes; nothing is
            // converted or checked (Language Reference, PICSPEC)
            PicSpec => {
                let [x, ast::Expr::Str { text: spec, .. }] = args else {
                    return Err(self.err(pos, "PICSPEC needs an expression and a picture literal"));
                };
                let x = self.expr(x)?;
                let p = crate::picture::Picture::parse(spec).map_err(|e| self.err(pos, e))?;
                let ok = matches!(&x.ty, Ty::Char { len: Ext::Const(n), var: crate::types::Var::Fixed } if *n as usize == p.len);
                if !ok {
                    return Err(self.err(
                        pos,
                        format!("PICSPEC needs a CHARACTER({}) NONVARYING argument", p.len),
                    ));
                }
                return Ok(Expr {
                    k: x.k,
                    ty: Ty::Pic(Box::new(p)),
                });
            }
            // ISFINITE, ISINF, ISNAN, ISNORMAL, ISZERO(x): x a REAL FLOAT
            // DECIMAL expression, under FLOAT(DFP) (LRM)
            IsFinite | IsInf | IsNan | IsNormal | IsZero => {
                if !self.m.dfp {
                    return Err(self.err(pos, format!("{b:?} needs the FLOAT(DFP) option")));
                }
                let [x] = args else {
                    return Err(self.err(pos, format!("{b:?} needs one argument")));
                };
                let x = self.expr(x)?;
                let x = self.to_arith(x);
                if !matches!(x.ty, Ty::Float { dec: true, .. }) {
                    return Err(self.err(pos, format!("{b:?} needs a REAL FLOAT DECIMAL argument")));
                }
                return Ok(mk(Ek::Builtin(b, vec![x]), Ty::bit(1)));
            }
            // VARGSIZE(x): the bytes x takes when passed BYVALUE, SIZE(x)
            // rounded up to a multiple of 4 (LRM)
            VargSize => {
                let [x] = args else {
                    return Err(self.err(pos, "VARGSIZE needs one argument"));
                };
                let size = match x {
                    ast::Expr::Ref(r) if self.resolve_var(&self.ref_names(r)).is_some() => {
                        let rr = self.reference(r, true)?;
                        match &self.m.vars[rr.var as usize].ty {
                            Some(t) => t.storage(true).0,
                            None => self.m.vars[rr.var as usize].size,
                        }
                    }
                    _ => self.expr(x)?.ty.storage(true).0,
                };
                return Ok(mk(
                    Ek::Fixed(i128::from(size.div_ceil(4) * 4), 0),
                    Ty::fixed_bin(31, 0),
                ));
            }
            // REGEX(i, j, p, x [,n [,c]]): i and j are set through their
            // addresses (scalars, or one-dimensional arrays for the
            // subexpressions)
            Regex => {
                if !(4..=6).contains(&args.len()) {
                    return Err(self.err(pos, "REGEX: wrong number of arguments"));
                }
                let mut v = Vec::new();
                for a in &args[2..4] {
                    let x = self.expr(a)?;
                    v.push(self.to_char(x));
                }
                let int = |c: &mut Compiler, a: Option<&ast::Expr>, d: i128| -> Result<Expr> {
                    Ok(match a {
                        Some(a) => {
                            let x = c.expr(a)?;
                            let x = c.to_arith(x);
                            c.conv(x, &Ty::fixed_bin(31, 0))
                        }
                        None => mk(Ek::Fixed(d, 0), Ty::fixed_bin(31, 0)),
                    })
                };
                v.push(int(self, args.get(4), 1)?);
                v.push(int(self, args.get(5), 0)?);
                let mut shape = Vec::new();
                for a in &args[..2] {
                    let ast::Expr::Ref(r) = a else {
                        return Err(self.err(pos, "REGEX: i and j must be references"));
                    };
                    let mut rr = self.reference(r, true)?;
                    let var = &self.m.vars[rr.var as usize];
                    let size = match &var.ty {
                        Some(
                            t @ Ty::Fixed {
                                dec: false, q: 0, ..
                            },
                        ) => t.storage(true).0,
                        _ => {
                            return Err(self.err(pos, "REGEX: i and j must be REAL FIXED BIN(p,0)"));
                        }
                    };
                    let (count, stride) = match (&var.dims[..], &rr.subs[..]) {
                        ([], _) => (1, size),
                        ([d], [None]) => match (d.lb, d.ub) {
                            (crate::ir::Bound::Const(l), crate::ir::Bound::Const(u)) => {
                                rr.subs = vec![Some(mk(
                                    Ek::Fixed(i128::from(l), 0),
                                    Ty::fixed_bin(31, 0),
                                ))];
                                // the stride is in bits
                                ((u - l + 1).max(0) as u32, d.stride / 8)
                            }
                            _ => {
                                return Err(
                                    self.err(pos, "REGEX: arrays need constant bounds here")
                                );
                            }
                        },
                        _ => return Err(self.err(pos, "REGEX: i and j must be scalars or vectors")),
                    };
                    shape.push((count, size, stride));
                    v.push(mk(Ek::RefBuiltin(Addr, rr, Vec::new()), Ty::Pointer));
                }
                if shape[0].0 != shape[1].0 {
                    return Err(self.err(pos, "REGEX: i and j must have matching bounds"));
                }
                for (count, size, stride) in [shape[0], shape[1]] {
                    for n in [count, size, stride] {
                        v.push(mk(Ek::Fixed(i128::from(n), 0), Ty::fixed_bin(31, 0)));
                    }
                }
                return Ok(mk(Ek::Builtin(b, v), Ty::fixed_bin(31, 0)));
            }
            // CHARGRAPHIC(x [,y]): GRAPHIC to a mixed string; MPSTR(x, r
            // [,y]): a mixed string cut at a DBCS boundary (LRM). Without y,
            // the length of the conversion (SO, the DBCS bytes, SI) or of x.
            CharGraphic | Mpstr => {
                let (lo, hi) = if b == CharGraphic { (1, 2) } else { (2, 3) };
                if args.len() < lo || args.len() > hi {
                    return Err(self.err(pos, format!("{b:?}: wrong number of arguments")));
                }
                let x = if b == CharGraphic {
                    let x = self.expr_wide(&args[0])?;
                    if !matches!(x.ty, Ty::Wchar { graphic: true, .. }) {
                        return Err(self.err(pos, "CHARGRAPHIC needs a GRAPHIC string"));
                    }
                    x
                } else {
                    let x = self.expr(&args[0])?;
                    self.to_char(x)
                };
                let mut v = vec![x.clone()];
                if b == Mpstr {
                    let r = self.expr(&args[1])?;
                    v.push(self.to_char(r));
                }
                let y = match args.get(lo) {
                    Some(y) => {
                        let e = self.expr(y)?;
                        let e = self.to_arith(e);
                        v.push(self.conv(e, &Ty::fixed_bin(31, 0)));
                        Some(self.const_int(y))
                    }
                    None => None,
                };
                let len = match &x.ty {
                    Ty::Wchar {
                        len: Ext::Const(n),
                        var: Varying::Fixed,
                        ..
                    } => Some(if *n == 0 { 0 } else { 2 * n + 2 }),
                    Ty::Char {
                        len: Ext::Const(n),
                        var: Varying::Fixed,
                    } => Some(*n),
                    _ => None,
                };
                let ty = match (y, len) {
                    (Some(Some(n)), _) => Ty::char(n.max(0) as u32),
                    (None, Some(n)) => Ty::char(n),
                    _ => Ty::char_var(32767),
                };
                return Ok(mk(Ek::Builtin(b, v), ty));
            }
            LocVal => {
                let (r, _) = self.locval_ref(args, pos)?;
                return self.load(r, pos);
            }
            // LOCSTG(x): the bytes for every located value of x at the size
            // of its LOCATES type (LRM, LOCSTG)
            LocStg => {
                let [ast::Expr::Ref(x)] = args else {
                    return Err(self.err(pos, "LOCSTG needs a reference"));
                };
                let xr = self.reference(x, true)?;
                let fixed: Vec<bool> = xr.subs.iter().map(Option::is_some).collect();
                let n = self.locstg(xr.var, &fixed, pos)?;
                return Ok(mk(Ek::Fixed(i128::from(n), 0), Ty::fixed_bin(31, 0)));
            }
            // VALIDVALUE(x, y): y, converted to the type of x, against the
            // value set of x (LRM): INLIST for VALUELIST, BETWEEN for
            // VALUERANGE
            ValidValue => {
                let (Some(ast::Expr::Ref(r)), 1..=2) = (args.first(), args.len()) else {
                    return Err(self.err(pos, "VALIDVALUE needs a reference and an expression"));
                };
                let rr = self.reference(r, true)?;
                let Some((range, set)) = self.valuesets.get(&rr.var).cloned() else {
                    return Err(self.err(
                        pos,
                        "VALIDVALUE needs a reference with VALUELIST or VALUERANGE",
                    ));
                };
                let Some(xty) = self.m.vars[rr.var as usize].ty.clone() else {
                    return Err(self.err(pos, "VALIDVALUE needs a scalar reference"));
                };
                let y = match args.get(1) {
                    Some(y) => self.expr(y)?,
                    None => self.load(rr, pos)?,
                };
                let mut v = vec![self.conv(y, &xty)];
                for e in &set {
                    let x = self.expr(e)?;
                    v.push(self.conv(x, &xty));
                }
                let bb = if range { Between } else { InList };
                return Ok(mk(Ek::Builtin(bb, v), Ty::bit(1)));
            }
            // the bounds of the dimension a DIMACROSS structure gave its
            // members: LBOUND / HBOUND of the first member in that dimension
            HboundAcross | LboundAcross => {
                let [ast::Expr::Ref(r)] = args else {
                    return Err(self.err(pos, format!("{b:?} needs a DIMACROSS reference")));
                };
                let rr = self.reference(r, true)?;
                let v = &self.m.vars[rr.var as usize];
                if !self.dimacross.contains(&rr.var) || v.members.is_empty() {
                    return Err(self.err(pos, format!("{b:?} needs a DIMACROSS reference")));
                }
                let k = rr.subs.len() as i128 + 1;
                let first = v.members[0];
                let n = self.m.vars[first as usize].dims.len();
                let mut subs = rr.subs.clone();
                subs.resize(n, None);
                let mr = Ref {
                    var: first,
                    subs,
                    locator: rr.locator.clone(),
                };
                let dim = mk(Ek::Fixed(k, 0), Ty::fixed_bin(31, 0));
                let ty = crate::builtin::result_type(b, &[], &[]).map_err(|e| self.err(pos, e))?;
                let bb = if b == HboundAcross { Hbound } else { Lbound };
                return Ok(mk(Ek::RefBuiltin(bb, mr, vec![dim]), ty));
            }
            OnCode | OnChar | OnSource | OnKey | OnFile | OnLoc | OnCount | DataField | OnText
            | OnActual | OnExpected | OnOperator | OnPackage | OnSubscript | OnLbound
            | OnHbound | OnLine | OnArea | OnCondCond | OnCondId | OnUchar | OnUsource
            | OnWchar | OnWsource | OnSubCode | OnSubCode2 | OnGSource | OnOffset => {
                let ty = crate::builtin::result_type(b, &[], &[]).map_err(|e| self.err(pos, e))?;
                return Ok(mk(Ek::OnValue(b), ty));
            }
            _ => {}
        }
        if b.takes_ref() {
            let first = args
                .first()
                .ok_or_else(|| self.err(pos, format!("{b:?} needs an argument")))?;
            if let ast::Expr::Ref(r) = first {
                let names: Vec<std::string::String> = r.parts.iter().map(|p| p.0.clone()).collect();
                if self.resolve_var(&names).is_some()
                    || matches!(b, Addr | Size | CurrentSize) && self.resolve_var(&names).is_some()
                {
                    let rr = self.reference(r, true)?;
                    let mut rest = Vec::new();
                    for a in &args[1..] {
                        let x = self.expr(a)?;
                        let x = self.to_arith(x);
                        rest.push(self.conv(x, &Ty::fixed_bin(31, 0)));
                    }
                    let vty = self.m.vars[rr.var as usize]
                        .ty
                        .clone()
                        .unwrap_or(char_any());
                    let ty = match b {
                        String => {
                            if vty.is_bit() {
                                bit_any()
                            } else {
                                char_any()
                            }
                        }
                        Unspec => bit_any(),
                        Sum | Prod | All | Any => crate::builtin::result_type(b, &[vty], &[])
                            .map_err(|e| self.err(pos, e))?,
                        MaxLength => Ty::fixed_bin(31, 0),
                        _ => crate::builtin::result_type(b, &[vty], &[])
                            .map_err(|e| self.err(pos, e))?,
                    };
                    let aggregate = self.is_aggregate(&rr);
                    if matches!(
                        b,
                        Sum | Prod
                            | All
                            | Any
                            | Dim
                            | Lbound
                            | Hbound
                            | Addr
                            | AddrData
                            | BitLocation
                            | Location
                            | Size
                            | CurrentSize
                            | String
                            | Allocation
                            | Present
                            | Omitted
                            | Unspec
                            | Poly
                            | Valid
                            | PliStck
                            | PliStckE
                            | PliStckF
                            | PliStckLocal
                            | PliStckUtc
                            | PliStckELocal
                            | PliStckEUtc
                            | PliStckP
                            | PliStckPLocal
                            | PliStckPUtc
                    ) || aggregate
                    {
                        return Ok(mk(Ek::RefBuiltin(b, rr, rest), ty));
                    }
                    // MAXLENGTH, LENGTH of a scalar: on its value
                    let x = self.load(rr, pos)?;
                    let mut v = vec![x];
                    v.extend(rest);
                    return Ok(mk(Ek::Builtin(b, v), ty));
                }
            }
        }
        // value arguments (HEX: the bytes of GRAPHIC and WIDECHAR)
        let mut xs = Vec::new();
        for a in args {
            xs.push(
                if matches!(
                    b,
                    Hex | Unspec
                        | Rank
                        | Ulength
                        | Ulength8
                        | Ulength16
                        | Upos
                        | Usubstr
                        | Usupplementary
                        | Uvalid
                        | Uwidth
                        | Utf8
                ) {
                    self.expr_wide(a)?
                } else {
                    self.expr(a)?
                },
            );
        }
        let consts: Vec<Option<i64>> = args.iter().map(|a| self.const_int(a)).collect();
        let tys: Vec<Ty> = xs.iter().map(|x| x.ty.clone()).collect();
        let rt = crate::builtin::result_type(b, &tys, &consts).map_err(|e| self.err(pos, e))?;
        let int = |c: &Compiler, x: Expr| {
            let x = c.to_arith(x);
            c.conv(x, &Ty::fixed_bin(31, 0))
        };
        // UCHAR arguments: only to the built-ins that take them; others
        // are refused rather than run on the UTF-8 bytes as characters
        let uchar = |t: &Ty| matches!(t, Ty::Uchar { .. });
        if xs.iter().any(|x| uchar(&x.ty)) {
            match b {
                Length | ByteLength | LowerAscii | UpperAscii | LowerLatin1 | UpperLatin1
                | FoldedFullMatch | FoldedSimpleMatch => {}
                _ => {
                    return Err(self.err(
                        pos,
                        format!("a UCHAR argument to {b:?} is not supported yet"),
                    ));
                }
            }
        }
        match b {
            Length if xs.first().is_some_and(|x| uchar(&x.ty)) => {
                return Ok(mk(Ek::Builtin(b, xs), rt));
            }
            ByteLength | LowerAscii | UpperAscii | LowerLatin1 | UpperLatin1 => {
                let x = xs
                    .into_iter()
                    .next()
                    .ok_or_else(|| self.err(pos, format!("{b:?} needs an argument")))?;
                if !uchar(&x.ty) {
                    return Err(self.err(pos, format!("{b:?} requires a UCHAR argument")));
                }
                return Ok(mk(Ek::Builtin(b, vec![x]), rt));
            }
            // the arguments are converted to UCHAR if necessary (LRM)
            FoldedFullMatch | FoldedSimpleMatch => {
                let v = xs.into_iter().map(|x| self.conv(x, &uchar_any())).collect();
                return Ok(mk(Ek::Builtin(b, v), rt));
            }
            _ => {}
        }
        let xs: Vec<Expr> = match b {
            // conversion built-ins
            Binary | Decimal | Fixed | Float | FixedBin | FixedDec | FloatBin | FloatDec
            | Precision | Signed | Unsigned => {
                let x = self.to_arith(xs.into_iter().next().unwrap());
                return Ok(self.conv(x, &rt));
            }
            Char => {
                let x = xs.into_iter().next().unwrap();
                return Ok(match consts.get(1).copied().flatten() {
                    Some(_) => self.conv(x, &rt),
                    None => self.to_char(x),
                });
            }
            Bit => {
                let x = xs.into_iter().next().unwrap();
                return Ok(match consts.get(1).copied().flatten() {
                    Some(_) => self.conv(x, &rt),
                    None => self.to_bit(x),
                });
            }
            Add | Subtract | Multiply | Divide => {
                let mut it = xs.into_iter();
                let (a, c) = (it.next().unwrap(), it.next().unwrap());
                let op = match b {
                    Add => ArOp::Add,
                    Subtract => ArOp::Sub,
                    Multiply => ArOp::Mul,
                    _ => ArOp::Div,
                };
                let a = self.to_arith(a);
                let c = self.to_arith(c);
                let a = self.to_base(a, &rt);
                let c = self.to_base(c, &rt);
                return Ok(mk(Ek::Arith(op, a, c), rt));
            }
            Max | Min | Mod | Rem => {
                let common = crate::builtin::common(&tys);
                xs.into_iter()
                    .map(|x| {
                        let x = self.to_arith(x);
                        self.to_base(x, &common)
                    })
                    .collect()
            }
            Abs | Sign | Round | Trunc | Ceil | Floor => {
                let mut it = xs.into_iter();
                let mut v = vec![self.to_arith(it.next().unwrap())];
                v.extend(it.map(|x| int(self, x)));
                v
            }
            WHigh | WLow | WcharVal | Alloc31 => xs.into_iter().map(|x| int(self, x)).collect(),
            // UTF8(x [,c]), UTF8TOCHAR(x [,c]): the code page c defaults
            // to the CODEPAGE option; x of another type than CHAR or
            // WIDECHAR is converted to CHAR first
            Utf8 | Utf8ToChar => {
                let mut it = xs.into_iter();
                let x = it.next().unwrap();
                let x = if matches!(x.ty, Ty::Char { .. } | Ty::Wchar { .. }) {
                    x
                } else {
                    self.conv(x, &Ty::char_var(32767))
                };
                let c = match it.next() {
                    Some(c) => int(self, c),
                    None => mk(Ek::Fixed(i128::from(self.m.ccsid), 0), Ty::fixed_bin(31, 0)),
                };
                vec![x, c]
            }
            Utf8ToWchar | MemUvalid8 | MemUvalid16 | MemCu12 | MemCu14 | MemCu21 | MemCu24
            | MemCu41 | MemCu42 | MemConvert | NullEntry | EntryAddr | Checksum | FileOpen
            | FileRead | FileWrite | FileSeek | FileTell | FileId | FileNew | FileDdTest
            | FileDdInt | FileDdWord | Repattern | Utf8Stg | ThreadId => xs,
            SubTo | Upos | Usubstr | Uwidth => {
                let mut it = xs.into_iter();
                let mut v = vec![it.next().unwrap()];
                v.extend(it.map(|x| int(self, x)));
                v
            }
            Erf | Erfc | Gamma | LogGamma | Sqrt | SqrtF | Exp | Log | Log2 | Log10 | Sin | Cos
            | Tan | Sinh | Cosh | Tanh | Asin | Acos | Atan | Atanh | Sind | Cosd | Tand
            | Atand => xs
                .into_iter()
                .map(|x| {
                    let x = self.to_arith(x);
                    self.conv(x, &rt)
                })
                .collect(),
            // the floating-point inquiry functions look only at the attributes
            // of their argument; converting it could raise a condition
            Huge
            | Tiny
            | Epsilon
            | MaxExp
            | MinExp
            | Radix
            | Exponent
            | Between
            | BetweenExclusive
            | BetweenLeftExclusive
            | BetweenRightExclusive
            | InList
            | IfThenElse
            | MaxVal
            | MinVal
            | Pred
            | Succ
            | Places
            | PrecVal
            | ScaleVal
            | Iclz
            | Popcnt
            | ISigned
            | IUnsigned
            | ReplaceBy2
            | Y4Date
            | Sha(..)
            | AllocSize
            | CheckStg
            | Unallocated
            | WsCollapse16
            | XmlScrub
            | XmlScrub16
            | WsReplace16
            | Base64Encode16
            | Base64Decode16
            | GetEnv
            | GetJclSymbol
            | GetSysWord
            | GetSysInt
            | IsJclSymbol
            | PutEnv
            | Microsecs
            | Secs
            | MicrosecsToDate
            | DaysToMicrosecs
            | MicrosecsToDays
            | MaxDate
            | MinDate
            | StckToDate
            | StckeToDate
            | JulianToSmf
            | SmfToJulian
            | Y4Julian
            | Y4Year
            | Collapse
            | Squeeze
            | IndexR
            | Replace
            | Scrubout
            | Unhex
            | MemIndex
            | MemSearch
            | MemSearchR
            | MemVerify
            | MemVerifyR
            | MemCollapse
            | MemSqueeze
            | MemReplace
            | WsCollapse
            | WsReplace
            | HexEncode
            | HexDecode
            | HexEncode8
            | HexDecode8
            | Base64Encode
            | Base64Decode
            | Base64Encode8
            | Base64Decode8
            | WhereDiff
            | Hex8
            | HexImage8 => xs,
            Irll | Irrl | Lower2 | RoundAwayFromZero | RoundToEven => {
                let mut it = xs.into_iter();
                let mut v = vec![it.next().unwrap()];
                v.extend(it.map(|x| int(self, x)));
                v
            }
            Scale => {
                let mut it = xs.into_iter();
                let mut v = vec![it.next().unwrap()];
                v.extend(it.map(|x| int(self, x)));
                v
            }
            Substr | Index | Search | Verify | Tally | Copy | Repeat | Left | Right | Center
            | CenterRight | Trim | Translate | Lowercase | Uppercase | Reverse | Length
            | MaxLength | Hex | Bool | High | Low | Unspec => {
                // string arguments stay strings; others to CHAR; counts to
                // FIXED BIN(31)
                let string_args: &[usize] = match b {
                    Substr | Copy | Repeat | Reverse | Lowercase | Uppercase | Length
                    | MaxLength | Hex | Unspec => &[0],
                    Index | Search | Verify | Tally => &[0, 1],
                    Bool => &[0, 1, 2],
                    Left | Right | Center | CenterRight => &[0, 2],
                    Trim | Translate => &[0, 1, 2],
                    _ => &[],
                };
                let bitctx = matches!(b, Bool)
                    || (string_args.first() == Some(&0)
                        && xs.first().is_some_and(|x| x.ty.is_bit())
                        && !matches!(
                            b,
                            Hex | Left
                                | Right
                                | Center
                                | CenterRight
                                | Lowercase
                                | Uppercase
                                | Trim
                                | Translate
                        ));
                xs.into_iter()
                    .enumerate()
                    .map(|(i, x)| {
                        if string_args.contains(&i) {
                            if matches!(b, Hex | Unspec) {
                                x
                            } else if bitctx && (x.ty.is_bit() || matches!(b, Bool)) {
                                self.to_bit(x)
                            } else if x.ty.is_bit() && bitctx {
                                x
                            } else {
                                self.to_char(x)
                            }
                        } else {
                            int(self, x)
                        }
                    })
                    .collect()
            }
            _ => xs
                .into_iter()
                .map(|x| {
                    if x.ty.arith().is_some() && !x.ty.is_string() {
                        int(self, x)
                    } else {
                        x
                    }
                })
                .collect(),
        };
        // string results take the kind of their first argument
        let rt = match b {
            Substr | Copy | Repeat | Reverse => {
                if xs[0].ty.is_bit() {
                    bit_any()
                } else {
                    char_any()
                }
            }
            Trim | Translate | Lowercase | Uppercase => char_any(),
            _ => rt,
        };
        Ok(mk(Ek::Builtin(b, xs), rt))
    }

    /// An assignment target: a scalar or aggregate reference or a
    /// pseudovariable.
    pub fn target(&mut self, e: &ast::Expr) -> Result<(Target, Option<Ty>)> {
        let ast::Expr::Ref(r) = e else {
            return Err(self.err(e.pos(), "invalid assignment target"));
        };
        if r.parts.len() == 1 && r.locator.is_none() && !r.parts[0].1.is_empty() {
            let name = &r.parts[0].0;
            let pseudo = match self.sym(name) {
                Some(Sym::Builtin(b)) => Some(b),
                None if self.resolve_var(std::slice::from_ref(name)).is_none() => {
                    crate::builtin::lookup(name)
                }
                _ => None,
            };
            if let Some(b) = pseudo {
                let args = &r.parts[0].1[0];
                if b == Bif::LocVal {
                    let (r, ty) = self.locval_ref(args_of(r), r.pos)?;
                    return Ok((Target::Ref(r), Some(ty)));
                }
                if matches!(b, Bif::OnChar | Bif::OnSource) {
                    if !args.is_empty() {
                        return Err(self.err(r.pos, "condition pseudovariable takes no arguments"));
                    }
                    return Ok((
                        Target::Condition(b),
                        Some(if b == Bif::OnChar {
                            Ty::char(1)
                        } else {
                            char_any()
                        }),
                    ));
                }
                let ast::Expr::Ref(inner) = args
                    .first()
                    .ok_or_else(|| self.err(r.pos, "pseudovariable needs an argument"))?
                else {
                    return Err(self.err(r.pos, "pseudovariable needs a variable"));
                };
                let rr = self.reference(inner, true)?;
                return match b {
                    Bif::Substr => {
                        let mut it = args[1..].iter();
                        let s = it
                            .next()
                            .ok_or_else(|| self.err(r.pos, "SUBSTR needs a start"))?;
                        let s = self.expr(s)?;
                        let s = self.to_arith(s);
                        let s = self.conv(s, &Ty::fixed_bin(31, 0));
                        let n = match it.next() {
                            Some(n) => {
                                let n = self.expr(n)?;
                                let n = self.to_arith(n);
                                Some(self.conv(n, &Ty::fixed_bin(31, 0)))
                            }
                            None => None,
                        };
                        let ty = if self.m.vars[rr.var as usize]
                            .ty
                            .as_ref()
                            .is_some_and(|t| t.is_bit())
                        {
                            bit_any()
                        } else {
                            char_any()
                        };
                        Ok((Target::Substr(rr, s, n), Some(ty)))
                    }
                    Bif::Unspec => Ok((Target::Unspec(rr), Some(bit_any()))),
                    Bif::String => Ok((Target::String(rr), Some(char_any()))),
                    _ => Err(self.err(r.pos, format!("{b:?} is not a pseudovariable"))),
                };
            }
        }
        let rr = self.reference(r, true)?;
        let ty = self.m.vars[rr.var as usize].ty.clone();
        Ok((Target::Ref(rr), ty))
    }
}

/// Whether an argument's attributes match a parameter (no dummy needed).
fn types_match(p: &Ty, v: &Ty) -> bool {
    match (p, v) {
        (Ty::Char { len: pl, var: pv }, Ty::Char { len: vl, var: vv }) => {
            pv == vv && (*pl == Ext::Star || pl == vl)
        }
        (
            Ty::Bit {
                len: pl, var: pv, ..
            },
            Ty::Bit {
                len: vl, var: vv, ..
            },
        ) => pv == vv && (*pl == Ext::Star || pl == vl),
        _ => p == v,
    }
}

/// The type of a dummy argument: `*` extents from the argument.
fn resolve_star(p: &Ty, a: &Ty) -> Ty {
    match p {
        Ty::Char {
            len: Ext::Star,
            var,
        } => Ty::Char {
            len: a.str_len().unwrap_or(Ext::Star),
            var: *var,
        },
        Ty::Bit {
            len: Ext::Star,
            var,
            aligned,
        } => Ty::Bit {
            len: a.str_len().unwrap_or(Ext::Star),
            var: *var,
            aligned: *aligned,
        },
        t => t.clone(),
    }
}

/// Whether a type has the attributes of a GENERIC descriptor.
fn generic_matches(words: &[String], ty: &Ty) -> bool {
    words.iter().all(|w| match w.as_str() {
        "*" | "REAL" | "ALIGNED" | "UNALIGNED" | "SIGNED" | "NONVARYING" => true,
        "FIXED" => matches!(ty, Ty::Fixed { .. }),
        "FLOAT" => matches!(ty, Ty::Float { .. }),
        "BINARY" | "BIN" => {
            matches!(
                ty,
                Ty::Fixed { dec: false, .. } | Ty::Float { dec: false, .. }
            )
        }
        "DECIMAL" | "DEC" => matches!(
            ty,
            Ty::Fixed { dec: true, .. } | Ty::Float { dec: true, .. }
        ),
        "UNSIGNED" => matches!(ty, Ty::Fixed { unsigned: true, .. }),
        "CHARACTER" | "CHAR" => matches!(ty, Ty::Char { .. }),
        "BIT" => matches!(ty, Ty::Bit { .. }),
        "VARYING" | "VAR" => ty.varying() != crate::types::Var::Fixed,
        "PICTURE" | "PIC" => matches!(ty, Ty::Pic(_)),
        "POINTER" | "PTR" | "HANDLE" => matches!(ty, Ty::Pointer),
        "OFFSET" => matches!(ty, Ty::Offset(_)),
        "ENTRY" => matches!(ty, Ty::Entry),
        "FILE" => matches!(ty, Ty::File),
        "LABEL" => matches!(ty, Ty::Label),
        "AREA" => matches!(ty, Ty::Area(_)),
        _ => false,
    })
}

/// The first argument list of a one-part reference.
fn args_of(r: &ast::Ref) -> &[ast::Expr] {
    &r.parts[0].1[0]
}
