//! The interpreter: storage, block activations, statements and
//! conditions.

mod bif;
mod cics;
pub(crate) mod conv;
mod datefmt;
pub(crate) mod dfp;
mod digest;
mod ere;
mod plisrt;
mod record;
mod sql;
mod stream;
pub mod value;

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;

use crate::ir::*;
use crate::types::{AREA_HEADER, Ext, Ty, Var as Varying};
pub use value::Value;
use value::{NULL, SPACE};
use zeus_cobol::interlang::{ABEND, Linker, XEnd, XRef};

/// Addresses below this one are not valid for PL/I pointers (SYSNULL and
/// the PSA).
const NULL_PAGE: u32 = 0x10;
/// Size of a stack segment.
const STACK_SEGMENT: u32 = 256 * 1024;

/// A data set allocated to a DD name.
#[derive(Debug, Clone)]
pub struct DdInfo {
    pub path: PathBuf,
    pub format: Option<zeus_ds::format::RecordFormat>,
    /// KEYS(length offset) of a key-sequenced data set.
    pub keys: Option<(u32, u32)>,
    /// A SYSOUT data set (text).
    pub sysout: bool,
    /// A relative record data set (VSAM RRDS).
    pub relative: bool,
}

/// The environment of a run.
pub struct RunEnv {
    pub dds: HashMap<String, DdInfo>,
    /// PARM of the step.
    pub parm: String,
    /// SYSPRINT when it is not allocated.
    pub stdout: Box<dyn Write>,
    /// Messages (MSGFILE).
    pub msgout: Box<dyn Write>,
    /// SYSIN when it is not allocated (host text lines).
    pub stdin: Option<Vec<String>>,
    /// Read for SYSIN when `stdin` is None and SYSIN is not allocated.
    pub stdin_reader: Option<Box<dyn std::io::Read>>,
    /// Finds external procedures of other modules (PL/I or COBOL).
    pub linker: Option<Rc<dyn Linker>>,
    /// Runs EXEC SQL statements (the Db2 interface).
    pub exec_host: Option<Rc<dyn zeus_cobol::vm::exec::ExecHost>>,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    /// Return code (PLIRETC).
    Rc(i32),
    /// Abnormal termination (ERROR): user abend code.
    Abend(String),
}

/// Non-sequential control transfer.
#[derive(Debug)]
pub enum Intr {
    Goto(LabelId, usize),
    Leave(LoopId),
    Iterate(LoopId),
    Return(Option<Value>),
    Stop,
    /// EXIT in an attached thread: that thread ends.
    ExitThread,
    /// The program ends abnormally after ERROR.
    Terminate,
    Fatal(String),
    /// EXEC CICS RETURN (or XCTL): the program ends.
    CicsReturn,
}

pub type R<T> = std::result::Result<T, Intr>;

/// Dimensions of a reference: lower bound, upper bound, stride (bits).
pub type Dims = Vec<(i64, i64, u64)>;

/// A parameter bound to an argument.
#[derive(Debug, Clone)]
pub struct Binding {
    /// Bit address.
    pub bit: u64,
    pub dims: Vec<(i64, i64, u64)>,
    pub len: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct CondInfo {
    code: i32,
    /// ONCONDID: the condition's number in the Language Reference table
    condid: i32,
    /// ONCONDCOND: the name of a CONDITION condition
    condname: String,
    onchar: u8,
    onsource: Vec<u8>,
    onkey: Vec<u8>,
    onfile: String,
    onloc: String,
    /// ASSERTION: TEXT, COMPARE operands and operator, package
    ontext: Vec<u8>,
    onactual: Vec<u8>,
    onexpected: Vec<u8>,
    onoperator: String,
    onpackage: String,
    /// SUBSCRIPTRANGE: the subscript and the bounds
    onsub: (i64, i64, i64),
    online: u32,
    onarea: String,
    /// ONSUBCODE: the index of the offending character of a CONVERSION.
    subcode: i32,
    /// ONSUBCODE2: register 15 and the reason code of the VSAM request
    /// that failed (xxxxyyyy), 0 for other conditions.
    subcode2: i32,
}

/// Information of the condition being raised that only its raising
/// statement knows (ASSERTION, SUBSCRIPTRANGE, AREA).
#[derive(Default, Clone)]
struct OnExtra {
    text: Vec<u8>,
    actual: Vec<u8>,
    expected: Vec<u8>,
    operator: String,
    sub: (i64, i64, i64),
    area: String,
    /// The data field that raised NAME (DATAFIELD).
    datafield: Vec<u8>,
}

thread_local! {
    static ON_EXTRA: std::cell::RefCell<OnExtra> = std::cell::RefCell::new(OnExtra::default());
    /// ONSUBCODE2 of the condition the next raise reports (set by the
    /// VSAM record I/O that raises it).
    pub(crate) static SUBCODE2: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

struct Act {
    block: BlockId,
    parent: Option<usize>,
    frame: u32,
    params: Vec<Option<Binding>>,
    slots: Vec<i64>,
    on: Vec<(Cond, Option<(BlockId, usize)>)>,
    stack_mark: (usize, u32),
    le_frame: Option<usize>,
    /// VARGLIST: the further arguments of a procedure with LIST.
    varglist: u32,
    /// Indexes of aggregate assignments and repetitive specifications.
    index: Vec<i64>,
    subject: Option<Value>,
    cond: Option<CondInfo>,
    /// The handler being run (for RESIGNAL): condition and the activation
    /// where the search continues.
    handling: Option<(Cond, usize)>,
}

/// Location of a scalar: bit address and resolved type.
#[derive(Debug, Clone)]
pub struct Loc {
    pub bit: u64,
    pub ty: Ty,
    /// The storage representation (REPR_LITTLE, REPR_IEEE).
    pub repr: u8,
}

pub struct Machine {
    /// Coverage counts (ZEUS_COVERAGE), and the statement running.
    cov: Option<PliCov>,
    cov_at: (u16, u32),
    /// Static storage initialised (by `run` or the first `call_entry`).
    started: bool,
    module: Rc<Module>,
    /// The storage of the run unit (its COBOL machine), lent to this
    /// module while it runs.
    sys: Option<zeus_cobol::vm::Machine>,
    /// Address of the static storage in the run unit's storage (0: not
    /// allocated yet).
    static_base: u32,
    /// Stack segments in the run unit's storage (address, length) and the
    /// stack pointer (segment, offset).
    stack: Vec<(u32, u32)>,
    sp: (usize, u32),
    acts: Vec<Act>,
    pub env: RunEnv,
    files: Vec<stream::FileState>,
    rc: i32,
    /// The storage GTCA points to (allocated at the first use).
    caa: Option<u32>,
    /// The first activation of the running thread (0: the main thread):
    /// conditions are not handled across thread boundaries.
    thread_base: usize,
    /// Threads attached so far (THREADID tokens).
    threads: u32,
    /// Heap allocations of ALLOCATE (address, size), each followed by
    /// eight 'FF'X bytes (CHECKSTG, ALLOCSIZE, UNALLOCATED).
    pub(crate) allocs: std::collections::BTreeMap<u32, u32>,
    random: u64,
    depth: usize,
    /// The program's instance for the CICS host (its HANDLE CONDITION
    /// labels), set by the task that runs it.
    pub cics_instance: usize,
    /// The load module of each fetched entry (FETCH TITLE).
    titles: std::collections::HashMap<String, String>,
    /// The subscripts of the references to iSUB-defined arrays being
    /// located (innermost last).
    isubs: Vec<Vec<i64>>,
}

/// Whether an expression uses iSUB.
fn has_isub(e: &Expr) -> bool {
    match &*e.k {
        Ek::ISub(_) => true,
        Ek::Arith(_, a, b) => has_isub(a) || has_isub(b),
        Ek::Neg(a) | Ek::Conv(a) => has_isub(a),
        _ => false,
    }
}

fn err<T>(m: impl Into<String>) -> R<T> {
    Err(Intr::Fatal(m.into()))
}

impl Machine {
    /// A machine for `module` with a run unit of its own (no COBOL
    /// programs).
    pub fn new(module: Module, env: RunEnv) -> Machine {
        let mut m = Machine::module(module, env);
        m.attach(zeus_cobol::vm::Machine::placeholder());
        m
    }

    /// A machine for `module` running in the run unit `sys` (whose COBOL
    /// programs it can call).
    pub fn with_storage(module: Module, env: RunEnv, sys: zeus_cobol::vm::Machine) -> Machine {
        let mut m = Machine::module(module, env);
        m.attach(sys);
        m
    }

    /// A machine for `module` with no storage: it runs when a run unit's
    /// storage is lent to it (see [`Machine::attach`]).
    pub fn module(module: Module, env: RunEnv) -> Machine {
        let files = module.files.iter().map(stream::FileState::new).collect();
        Machine {
            started: false,
            module: Rc::new(module),
            sys: None,
            static_base: 0,
            stack: Vec::new(),
            sp: (0, 0),
            acts: Vec::new(),
            env,
            files,
            rc: 0,
            caa: None,
            thread_base: 0,
            threads: 0,
            allocs: std::collections::BTreeMap::new(),
            random: 0x2545_F491_4F6C_DD1D,
            depth: 0,
            cics_instance: 0,
            titles: std::collections::HashMap::new(),
            isubs: Vec::new(),
            cov: zeus_cobol::coverage::enabled().then(PliCov::default),
            cov_at: (0, 0),
        }
    }

    // ---- memory --------------------------------------------------------

    /// Lends the run unit's storage to this module: its static storage is
    /// allocated there the first time.
    pub fn attach(&mut self, mut sys: zeus_cobol::vm::Machine) {
        if self.static_base == 0 {
            let n = self.module.static_size as usize;
            let a = sys.getmain(n.max(8), 0);
            sys.storage_mut()[a..a + n].copy_from_slice(&self.module.static_init);
            self.static_base = a as u32;
        }
        self.sys = Some(sys);
    }

    /// Gives the run unit's storage back.
    pub fn detach(&mut self) -> zeus_cobol::vm::Machine {
        // the stack segments stay allocated in the run unit for the next
        // call
        self.sys
            .take()
            .unwrap_or_else(zeus_cobol::vm::Machine::placeholder)
    }

    /// The run unit (its COBOL machine).
    pub fn sys(&mut self) -> &mut zeus_cobol::vm::Machine {
        self.sys
            .as_mut()
            .expect("a PL/I module runs with the storage of its run unit")
    }

    fn storage(&self) -> &[u8] {
        self.sys.as_ref().map_or(&[], |s| s.storage())
    }

    fn mem(&self, addr: u32, len: usize) -> R<&[u8]> {
        if !(NULL_PAGE..NULL).contains(&addr) {
            return err(format!("address {addr:08X} is not valid (null pointer?)"));
        }
        let a = addr as usize;
        self.storage()
            .get(a..a + len)
            .ok_or_else(|| Intr::Fatal(format!("address {addr:08X} out of storage")))
    }

    fn mem_mut(&mut self, addr: u32, len: usize) -> R<&mut [u8]> {
        if !(NULL_PAGE..NULL).contains(&addr) {
            return err(format!("address {addr:08X} is not valid (null pointer?)"));
        }
        let a = addr as usize;
        self.sys()
            .storage_mut()
            .get_mut(a..a + len)
            .ok_or_else(|| Intr::Fatal(format!("address {addr:08X} out of storage")))
    }

    fn read(&self, addr: u32, len: usize) -> R<Vec<u8>> {
        Ok(self.mem(addr, len)?.to_vec())
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> R<()> {
        self.mem_mut(addr, data.len())?.copy_from_slice(data);
        Ok(())
    }

    /// Heap storage (ALLOCATE), doubleword aligned and zeroed.
    /// The address of the first allocation of an AREA variable.
    pub(crate) fn area_base(&mut self, a: VarId, act: usize) -> R<u32> {
        let r = Ref {
            var: a,
            subs: Vec::new(),
            locator: None,
        };
        let l = self.locate(&r, act)?;
        Ok((l.bit / 8) as u32 + AREA_HEADER)
    }

    /// Allocates `size` bytes in an area (ALLOCATE IN); None when it is
    /// full (after the AREA condition).
    fn area_alloc(&mut self, area: &Ref, size: u32, act: usize) -> R<Option<u32>> {
        let l = self.locate(area, act)?;
        let Ty::Area(cap) = l.ty else {
            return err("ALLOCATE IN: not an AREA");
        };
        let addr = (l.bit / 8) as u32;
        let h = self.read(addr, 8)?;
        let used = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        // doubleword boundaries within the area
        let at = used.div_ceil(8) * 8;
        if at + size > cap {
            let name = self.module.vars[area.var as usize].name.clone();
            ON_EXTRA.with(|e| e.borrow_mut().area = name);
            self.raise(Cond::Area, 360, act)?;
            return Ok(None);
        }
        self.write(addr, &cap.to_be_bytes())?;
        self.write(addr + 4, &(at + size).to_be_bytes())?;
        let p = addr + AREA_HEADER + at;
        self.write(p, &vec![0u8; size as usize])?;
        Ok(Some(p))
    }

    /// Heap storage of an ALLOCATE statement or built-in: recorded, and
    /// followed by eight 'FF'X bytes that CHECKSTG looks at (Language
    /// Reference, CHECKSTG).
    pub(crate) fn heap_allocate(&mut self, size: u32) -> R<u32> {
        let p = self.heap_alloc(size + 8);
        self.write(p + size, &[0xFF; 8])?;
        self.allocs.insert(p, size);
        Ok(p)
    }

    /// The allocation whose start is p, both rounded down to a doubleword.
    pub(crate) fn allocation_at(&self, p: u32) -> Option<(u32, u32)> {
        self.allocs
            .iter()
            .find(|(a, _)| **a & !7 == p & !7)
            .map(|(a, n)| (*a, *n))
    }

    /// AREA built-ins: allocate n bytes (rounded up to 8) in an area;
    /// `quiet` gives None instead of raising AREA (ALLOCNEXT).
    pub(crate) fn area_allocate(
        &mut self,
        area: &Ref,
        n: u32,
        quiet: bool,
        act: usize,
    ) -> R<Option<u32>> {
        let n = n.div_ceil(8) * 8;
        if quiet && self.area_available(area, act)? < n {
            return Ok(None);
        }
        self.area_alloc(area, n, act)
    }

    /// The largest single allocation the area can still give.
    pub(crate) fn area_available(&mut self, area: &Ref, act: usize) -> R<u32> {
        let l = self.locate(area, act)?;
        let Ty::Area(cap) = l.ty else {
            return err("not an AREA");
        };
        let h = self.read((l.bit / 8) as u32, 8)?;
        let used = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        Ok(cap.saturating_sub(used.div_ceil(8) * 8))
    }

    /// XMLCHAR text of a structure or a member: each name in upper case
    /// between < > and </ >, members in order, leaves converted to
    /// character and trimmed of blanks (Language Reference, XMLCHAR). An
    /// element named * is not written. Zeus escapes & < > " ' in values as
    /// XMLSCRUB does; that has not been compared with z/OS.
    pub(crate) fn xml_of(&mut self, r: &Ref, act: usize, out: &mut Vec<u8>) -> R<()> {
        let m = self.module.clone();
        let var = &m.vars[r.var as usize];
        let name = zeus_cobol::ebcdic::encode(&var.name.to_ascii_uppercase());
        let tag = |out: &mut Vec<u8>, close: bool| {
            out.extend(zeus_cobol::ebcdic::encode(if close { "</" } else { "<" }));
            out.extend(&name);
            out.extend(zeus_cobol::ebcdic::encode(">"));
        };
        if var.ty.is_none() {
            if var.dims.len() > r.subs.len() {
                return err(format!(
                    "XMLCHAR of the structure array {} is not supported",
                    var.name
                ));
            }
            tag(out, false);
            for &mem in &var.members {
                let mut subs = r.subs.clone();
                subs.resize(m.vars[mem as usize].dims.len(), None);
                let mr = Ref {
                    var: mem,
                    subs,
                    locator: r.locator.clone(),
                };
                self.xml_of(&mr, act, out)?;
            }
            tag(out, true);
            return Ok(());
        }
        if var.name.starts_with('*') {
            return Ok(());
        }
        for l in self.elements(r, act)? {
            let v = self.load(&l)?;
            let Value::Char(c) = self.convert(v, &l.ty, &crate::sema::expr::char_any(), act)?
            else {
                return err("XMLCHAR: a value is not computational");
            };
            let a = c.iter().position(|b| *b != 0x40).unwrap_or(c.len());
            let z = c.iter().rposition(|b| *b != 0x40).map_or(a, |k| k + 1);
            tag(out, false);
            for &ch in &c[a..z] {
                match ch {
                    0x7F => out.extend(zeus_cobol::ebcdic::encode("&quot;")),
                    0x7D => out.extend(zeus_cobol::ebcdic::encode("&apos;")),
                    0x50 => out.extend(zeus_cobol::ebcdic::encode("&amp;")),
                    0x4C => out.extend(zeus_cobol::ebcdic::encode("&lt;")),
                    0x6E => out.extend(zeus_cobol::ebcdic::encode("&gt;")),
                    _ => out.push(ch),
                }
            }
            tag(out, true);
        }
        Ok(())
    }

    fn heap_alloc(&mut self, size: u32) -> u32 {
        self.sys().getmain(size.max(1) as usize, 0) as u32
    }

    /// Storage of an activation (zeroed); released by `deactivate`.
    fn stack_alloc(&mut self, size: u32) -> u32 {
        let (seg, off) = self.sp;
        let at = off.div_ceil(8) * 8;
        if let Some(&(base, len)) = self.stack.get(seg)
            && at + size <= len
        {
            self.sp = (seg, at + size);
            let a = base + at;
            self.sys().storage_mut()[a as usize..(a + size) as usize].fill(0);
            return a;
        }
        // the next segment, or a new one
        let next = if self.stack.is_empty() { 0 } else { seg + 1 };
        if self.stack.get(next).is_none_or(|&(_, len)| len < size) {
            let len = size.max(STACK_SEGMENT);
            let base = self.sys().getmain(len as usize, 0) as u32;
            self.stack.truncate(next);
            self.stack.push((base, len));
        }
        let base = self.stack[next].0;
        self.sp = (next, size);
        self.sys().storage_mut()[base as usize..(base + size) as usize].fill(0);
        base
    }

    fn read_bits(&self, bit: u64, n: u64) -> R<Vec<bool>> {
        let first = (bit / 8) as u32;
        let last = (bit + n).div_ceil(8) as u32;
        let bytes = self.read(first, (last - first) as usize)?;
        let off = bit % 8;
        Ok((0..n)
            .map(|i| {
                let k = off + i;
                bytes[(k / 8) as usize] >> (7 - k % 8) & 1 == 1
            })
            .collect())
    }

    fn write_bits(&mut self, bit: u64, bits: &[bool]) -> R<()> {
        let n = bits.len() as u64;
        let first = (bit / 8) as u32;
        let last = (bit + n).div_ceil(8) as u32;
        let mut bytes = self.read(first, (last - first) as usize)?;
        let off = bit % 8;
        for (i, &b) in bits.iter().enumerate() {
            let k = off + i as u64;
            let mask = 1u8 << (7 - k % 8);
            if b {
                bytes[(k / 8) as usize] |= mask;
            } else {
                bytes[(k / 8) as usize] &= !mask;
            }
        }
        self.write(first, &bytes)
    }

    // ---- activations ---------------------------------------------------

    /// The activation of `block` visible from `act` (static chain).
    fn act_of(&self, act: usize, block: BlockId) -> R<usize> {
        let mut a = Some(act);
        while let Some(i) = a {
            if self.acts[i].block == block {
                return Ok(i);
            }
            a = self.acts[i].parent;
        }
        err(format!(
            "block {} is not active",
            self.module.blocks[block as usize].name
        ))
    }

    /// Activates a block: frame, extents, initial values.
    fn activate(
        &mut self,
        block: BlockId,
        parent: Option<usize>,
        params: Vec<Option<Binding>>,
        _returns: Option<Ty>,
    ) -> R<usize> {
        let m = self.module.clone();
        let b = &m.blocks[block as usize];
        let mark = self.sp;
        let frame = self.stack_alloc(b.auto_size.max(8));
        self.acts.push(Act {
            block,
            parent,
            frame,
            params,
            slots: Vec::new(),
            on: Vec::new(),
            stack_mark: mark,
            le_frame: None,
            varglist: 0,
            index: Vec::new(),
            subject: None,
            cond: None,
            handling: None,
        });
        let act = self.acts.len() - 1;
        for e in &b.extents {
            let v = self.eval(e, act)?;
            self.acts[act].slots.push(v.as_i64());
        }
        // storage of adjustable automatic variables
        for (i, v) in m.vars.iter().enumerate() {
            if v.block == block
                && let Storage::AutoDyn(off) = v.storage
            {
                let size = self.var_size(i as VarId, act, None)?;
                let a = self.stack_alloc(size as u32);
                let fa = self.acts[act].frame + off;
                self.write(fa, &a.to_be_bytes())?;
            }
        }
        for init in &b.inits {
            self.initialize(init, act)?;
        }
        self.acts[act].le_frame = Some(self.sys().enter_language_frame());
        Ok(act)
    }

    fn deactivate(&mut self, act: usize) {
        let mark = self.acts[act].stack_mark;
        if let Some(frame) = self.acts[act].le_frame {
            self.sys().leave_language_frame(frame);
        }
        self.acts.truncate(act);
        self.sp = mark;
    }

    /// Size in bytes of all elements of a level-1 variable (`rb`: the bit
    /// address of the generation, for REFER extents).
    fn var_size(&self, v: VarId, act: usize, rb: Option<u64>) -> R<u64> {
        let var = &self.module.vars[v as usize];
        if var.ty.is_none() && self.has_refers(v) {
            // a structure with REFER extents: its mapped size, and what the
            // REFER members take beyond their mapped sizes
            let mut size = i64::from(var.size);
            for k in 0..self.module.vars.len() {
                if self.module.vars[k].root == v && k as VarId != v {
                    size += self.refer_delta(k as VarId, act, rb)?;
                }
            }
            return Ok(size.max(0) as u64);
        }
        let ty = self.resolve_ty(var.ty.as_ref(), v, act, rb)?;
        let elem = match &ty {
            Some(t) => {
                let aligned = !matches!(t, Ty::Char { .. } | Ty::Bit { .. } | Ty::Pic(_));
                u64::from(t.storage(aligned).0)
            }
            None => u64::from(var.size),
        };
        let mut n = 1u64;
        for d in &var.dims {
            let (lb, ub) = (self.bound(d.lb, act, v, rb)?, self.bound(d.ub, act, v, rb)?);
            n *= (ub - lb + 1).max(0) as u64;
        }
        Ok(elem * n)
    }

    /// The bytes a scalar member with REFER extents takes beyond its
    /// mapped size (the mapping counts the extents as 1 element and a
    /// length of 0); 0 for other members.
    fn refer_delta(&self, w: VarId, act: usize, rb: Option<u64>) -> R<i64> {
        let var = &self.module.vars[w as usize];
        let refer = |b: &Bound| matches!(b, Bound::Refer(_));
        // the dimensions it declares (not those of an enclosing array)
        let inherited = var
            .parent
            .map_or(0, |p| self.module.vars[p as usize].dims.len())
            .min(var.dims.len());
        let own = &var.dims[inherited..];
        if own.iter().any(|d| refer(&d.lb) || refer(&d.ub)) {
            // mapped with one element per REFER extent
            let (mut now, mut mapped) = (1i64, 1i64);
            for d in own {
                let a = self.act_of(act, var.block).unwrap_or(act);
                now *= (self.bound(d.ub, a, w, rb)? - self.bound(d.lb, a, w, rb)? + 1).max(0);
                if let (Bound::Const(l), Bound::Const(u)) = (d.lb, d.ub) {
                    mapped *= (u - l + 1).max(0);
                }
            }
            return Ok((now - mapped) * i64::from(var.size));
        }
        let refer_len = matches!(var.ty.as_ref().and_then(Ty::str_len), Some(Ext::Refer(_)));
        if var.ty.is_none() || !refer_len || inherited > 0 {
            return Ok(0);
        }
        let mut mapped = i64::from(var.size);
        for d in &var.dims {
            if let (Bound::Const(l), Bound::Const(u)) = (d.lb, d.ub) {
                mapped *= (u - l + 1).max(0);
            }
        }
        Ok(self.var_size(w, act, rb)? as i64 - mapped)
    }

    /// The bit offset of a member in its level-1 structure: after the
    /// members with REFER extents before it, by their sizes now.
    fn member_bit_offset(&self, v: VarId, act: usize, rb: u64) -> R<u64> {
        let var = &self.module.vars[v as usize];
        let root = var.root;
        if v == root || self.module.refers.is_empty() || !self.has_refers(root) {
            return Ok(var.bit_offset);
        }
        // the variables before it, not those containing it
        let mut ancestors = Vec::new();
        let mut p = var.parent;
        while let Some(x) = p {
            ancestors.push(x);
            p = self.module.vars[x as usize].parent;
        }
        let mut delta = 0i64;
        for w in (root + 1)..v {
            if self.module.vars[w as usize].root == root && !ancestors.contains(&w) {
                delta += self.refer_delta(w, act, Some(rb))?;
            }
        }
        Ok((var.bit_offset as i64 + delta * 8).max(0) as u64)
    }

    /// Whether a level-1 variable has REFER extents.
    fn has_refers(&self, root: VarId) -> bool {
        self.module
            .refers
            .iter()
            .any(|r| self.module.vars[r.object as usize].root == root)
    }

    /// The bit address of the generation of a reference's root when the
    /// variable's own extents need it (REFER).
    fn refer_base(&mut self, r: &Ref, act: usize) -> R<Option<u64>> {
        let root = self.module.vars[r.var as usize].root;
        if self.module.refers.is_empty() || !self.has_refers(root) {
            return Ok(None);
        }
        let rr = Ref {
            var: root,
            subs: Vec::new(),
            locator: r.locator.clone(),
        };
        Ok(Some(self.base_of(&rr, act)?.0))
    }

    /// `refer_base` when the variable's string length is a REFER.
    fn refer_base_for_len(&mut self, r: &Ref, act: usize) -> R<Option<u64>> {
        let var = &self.module.vars[r.var as usize];
        if matches!(var.ty.as_ref().and_then(Ty::str_len), Some(Ext::Refer(_))) {
            self.refer_base(r, act)
        } else {
            Ok(None)
        }
    }

    /// The value of a REFER extent.
    fn refer_value(&self, n: u32, rb: Option<u64>) -> R<i64> {
        if let Some(v) = REFER_OVERRIDE.with(|o| o.borrow().as_ref().map(|v| v[n as usize])) {
            return Ok(v);
        }
        let obj = &self.module.vars[self.module.refers[n as usize].object as usize];
        let rb = rb.ok_or_else(|| Intr::Fatal("REFER extent without its structure".into()))?;
        let loc = Loc {
            bit: rb + obj.bit_offset,
            ty: obj.ty.clone().unwrap_or(Ty::fixed_bin(31, 0)),
            repr: obj.repr,
        };
        Ok(self.load(&loc)?.as_i64())
    }

    /// Pushes a new generation of a CONTROLLED variable: a header (the
    /// previous generation, the data address, the extent slots) and the
    /// data, initialised by its INITIAL.
    fn allocate_controlled(
        &mut self,
        v: VarId,
        slots: &[Option<Expr>],
        given: &[Option<Expr>],
        act: usize,
    ) -> R<()> {
        let m = self.module.clone();
        let var = &m.vars[v as usize];
        let decl_act = self.act_of(act, var.block).unwrap_or(act);
        let mut vals = Vec::new();
        for (k, s) in slots.iter().enumerate() {
            let x = match (given.get(k).and_then(Option::as_ref), s) {
                (Some(g), _) => self.eval(g, act)?.as_i64(),
                (None, Some(e)) => self.eval(e, decl_act)?.as_i64(),
                (None, None) => {
                    return err(format!("ALLOCATE of {} needs its extents", var.name));
                }
            };
            vals.push(x);
        }
        let anchor = self.anchor_addr(self.module.vars[v as usize].root, act)?;
        let prev = self.generation(anchor)?;
        let h = self.heap_alloc(16 + 8 * vals.len() as u32);
        let mut hdr = Vec::new();
        hdr.extend(prev.to_be_bytes());
        hdr.extend(0u32.to_be_bytes());
        hdr.extend((vals.len() as u32).to_be_bytes());
        hdr.extend([0; 4]);
        for x in &vals {
            hdr.extend(x.to_be_bytes());
        }
        self.write(h, &hdr)?;
        self.write(anchor, &h.to_be_bytes())?;
        let size = self.var_size(v, act, None)?;
        let p = self.heap_alloc(size as u32);
        self.write(h + 4, &p.to_be_bytes())?;
        for init in &m.static_inits {
            if m.vars[init.var as usize].root == v {
                self.initialize(init, act)?;
            }
        }
        Ok(())
    }

    /// The number of generations of a CONTROLLED variable.
    pub fn allocation(&self, v: VarId, act: usize) -> R<i64> {
        let root_id = self.module.vars[v as usize].root;
        let root = &self.module.vars[root_id as usize];
        let Storage::Controlled(..) = &root.storage else {
            return Ok(1);
        };
        let mut g = self.generation(self.anchor_addr(root_id, act)?)?;
        let mut n = 0;
        while g != 0 {
            n += 1;
            g = self.word_at(g)?;
        }
        Ok(n)
    }

    /// The address of the anchor of a CONTROLLED variable (`root`): in
    /// static storage, or the caller's for a CONTROLLED parameter.
    fn anchor_addr(&self, root: VarId, act: usize) -> R<u32> {
        let var = &self.module.vars[root as usize];
        let Storage::Controlled(a, _) = &var.storage else {
            return err(format!("{} is not CONTROLLED", var.name));
        };
        if a & crate::ir::CTL_PARAM == 0 {
            return Ok(self.static_base + a);
        }
        let k = (a & !crate::ir::CTL_PARAM) as usize;
        let at = self.act_of(act, var.block)?;
        let b = self.acts[at]
            .params
            .get(k)
            .cloned()
            .flatten()
            .ok_or_else(|| Intr::Fatal(format!("parameter {} has no argument", var.name)))?;
        Ok((b.bit / 8) as u32)
    }

    /// The header of the current generation of a CONTROLLED variable
    /// (from the address of its anchor).
    fn generation(&self, anchor: u32) -> R<u32> {
        let p = self.read(anchor, 4)?;
        Ok(u32::from_be_bytes([p[0], p[1], p[2], p[3]]))
    }

    fn word_at(&self, a: u32) -> R<u32> {
        let p = self.read(a, 4)?;
        Ok(u32::from_be_bytes([p[0], p[1], p[2], p[3]]))
    }

    /// Extent slot `s` of a variable: of its CONTROLLED generation or of
    /// the activation.
    fn slot(&self, v: VarId, s: u32, act: usize) -> R<i64> {
        let root_id = self.module.vars[v as usize].root;
        let root = &self.module.vars[root_id as usize];
        if let Storage::Controlled(..) = &root.storage {
            let g = self.generation(self.anchor_addr(root_id, act)?)?;
            if g == 0 {
                return err(format!("{} is not allocated", root.name));
            }
            let b = self.read(g + 16 + 8 * s, 8)?;
            return Ok(i64::from_be_bytes(b.try_into().unwrap()));
        }
        let a = self.act_of(act, root.block).unwrap_or(act);
        self.acts[a]
            .slots
            .get(s as usize)
            .copied()
            .ok_or_else(|| Intr::Fatal("extent not evaluated".into()))
    }

    fn bound(&self, b: Bound, act: usize, v: VarId, rb: Option<u64>) -> R<i64> {
        Ok(match b {
            Bound::Const(n) => n,
            Bound::Slot(s) => self.slot(v, s, act)?,
            Bound::Refer(n) => self.refer_value(n, rb)?,
            Bound::Star => 1,
        })
    }

    /// The type of a variable with `*` and adjustable lengths resolved.
    fn resolve_ty(&self, ty: Option<&Ty>, v: VarId, act: usize, rb: Option<u64>) -> R<Option<Ty>> {
        let Some(ty) = ty else { return Ok(None) };
        let len = match ty.str_len() {
            Some(Ext::Slot(s)) => Some(self.slot(v, s, act)?.max(0) as u32),
            Some(Ext::Refer(n)) => Some(self.refer_value(n, rb)?.max(0) as u32),
            Some(Ext::Star) => {
                let root = self.module.vars[v as usize].root;
                match &self.module.vars[root as usize].storage {
                    Storage::Param(k) => {
                        let a = self.act_of(act, self.module.vars[root as usize].block)?;
                        self.acts[a]
                            .params
                            .get(*k as usize)
                            .cloned()
                            .flatten()
                            .and_then(|b| b.len)
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        Ok(Some(match (ty, len) {
            (Ty::Char { var, .. }, Some(n)) => Ty::Char {
                len: Ext::Const(n),
                var: *var,
            },
            (t @ Ty::Wchar { .. }, Some(n)) => t.with_len(Ext::Const(n)),
            (Ty::Bit { var, aligned, .. }, Some(n)) => Ty::Bit {
                len: Ext::Const(n),
                var: *var,
                aligned: *aligned,
            },
            (t, _) => t.clone(),
        }))
    }

    /// Base bit address and dimensions of a reference's variable.
    fn base_of(&mut self, r: &Ref, act: usize) -> R<(u64, Dims)> {
        let m = self.module.clone();
        let var = &m.vars[r.var as usize];
        let root = &m.vars[var.root as usize];
        let mut param_dims: Option<Vec<(i64, i64, u64)>> = None;
        let base: u64 = match &root.storage {
            Storage::Static(off) => u64::from(self.static_base + off) * 8,
            Storage::Auto(off) => {
                let a = self.act_of(act, root.block)?;
                u64::from(self.acts[a].frame + off) * 8
            }
            Storage::AutoDyn(off) => {
                let a = self.act_of(act, root.block)?;
                let fa = self.acts[a].frame + off;
                let p = self.read(fa, 4)?;
                u64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]])) * 8
            }
            Storage::Param(k) => {
                let a = self.act_of(act, root.block)?;
                let b = self.acts[a]
                    .params
                    .get(*k as usize)
                    .cloned()
                    .flatten()
                    .ok_or_else(|| {
                        Intr::Fatal(format!("parameter {} has no argument", root.name))
                    })?;
                if !b.dims.is_empty() {
                    param_dims = Some(b.dims.clone());
                }
                b.bit
            }
            Storage::Based(loc) => {
                let p = match (&r.locator, loc) {
                    (Some(l), _) => self.eval(l, act)?,
                    (None, Some(l)) => {
                        let a = self.act_of(act, root.block).unwrap_or(act);
                        self.eval(l, a)?
                    }
                    (None, None) => {
                        return err(format!("{} is BASED without a locator", root.name));
                    }
                };
                // an OFFSET locator: in its area
                let lty = match (&r.locator, loc) {
                    (Some(l), _) | (None, Some(l)) => l.ty.clone(),
                    _ => Ty::Pointer,
                };
                let p = if matches!(lty, Ty::Offset(Some(_))) {
                    self.convert(p, &lty, &Ty::Pointer, act)?
                } else {
                    p
                };
                let Value::Ptr(p) = p else {
                    return err("locator is not a pointer");
                };
                if p == NULL || p == 0 {
                    return err(format!("reference to {} through a null pointer", root.name));
                }
                u64::from(p) * 8
            }
            Storage::Defined(base, pos) => {
                let b = base.clone();
                let (bit, _) = self.element_or_start(&b, act)?;
                let unit = if root.ty.as_ref().is_some_and(|t| t.is_bit()) {
                    1
                } else {
                    8
                };
                let p = match pos {
                    Some(p) => self.eval(p, act)?.as_i64().max(1) as u64,
                    None => 1,
                };
                bit + (p - 1) * unit
            }
            Storage::Controlled(..) => {
                let g = self.generation(self.anchor_addr(var.root, act)?)?;
                if g == 0 {
                    return err(format!("{} is not allocated", root.name));
                }
                u64::from(self.word_at(g + 4)?) * 8
            }
            Storage::Member => return err("invalid member storage"),
        };
        // dimensions
        let mut dims = Vec::new();
        let nroot = root.dims.len();
        let dynamic = var.dims.iter().any(|d| {
            matches!(d.lb, Bound::Slot(_) | Bound::Refer(_))
                || matches!(d.ub, Bound::Slot(_) | Bound::Refer(_))
        });
        let rb = Some(base);
        if dynamic {
            // strides from the extents (level-1 arrays of scalars)
            let ty = self.resolve_ty(var.ty.as_ref(), r.var, act, rb)?;
            let elem = match &ty {
                Some(Ty::Bit {
                    len: Ext::Const(n),
                    var: Varying::Fixed,
                    aligned: false,
                }) => u64::from(*n),
                Some(t) => {
                    let aligned = !matches!(t, Ty::Char { .. } | Ty::Bit { .. } | Ty::Pic(_));
                    u64::from(t.storage(aligned).0) * 8
                }
                None => u64::from(var.size) * 8,
            };
            let a = self.act_of(act, var.block)?;
            let mut bounds = Vec::new();
            for d in &var.dims {
                bounds.push((
                    self.bound(d.lb, a, r.var, rb)?,
                    self.bound(d.ub, a, r.var, rb)?,
                ));
            }
            // a dimension of an array of structures (inherited by a
            // member): its elements are the structure's
            let mut chain = vec![r.var];
            while let Some(p) = self.module.vars[*chain.last().unwrap() as usize].parent {
                chain.push(p);
            }
            let owner = |k: usize| {
                chain
                    .iter()
                    .rev()
                    .copied()
                    .find(|&o| self.module.vars[o as usize].dims.len() > k)
                    .unwrap_or(r.var)
            };
            let n = bounds.len();
            let mut stride = elem;
            let mut strides = vec![0; n];
            for k in (0..n).rev() {
                let o = owner(k);
                if k + 1 == n || owner(k + 1) != o {
                    stride = if o == r.var {
                        elem
                    } else {
                        u64::from(self.module.vars[o as usize].size) * 8
                    };
                }
                strides[k] = stride;
                stride *= (bounds[k].1 - bounds[k].0 + 1).max(0) as u64;
            }
            for (k, (lb, ub)) in bounds.into_iter().enumerate() {
                dims.push((lb, ub, strides[k]));
            }
        } else {
            for (k, d) in var.dims.iter().enumerate() {
                if k < nroot
                    && let Some(pd) = &param_dims
                    && let Some(x) = pd.get(k)
                {
                    dims.push(*x);
                    continue;
                }
                dims.push((
                    self.bound(d.lb, act, r.var, rb)?,
                    self.bound(d.ub, act, r.var, rb)?,
                    u64::from(d.stride),
                ));
            }
        }
        let off = self.member_bit_offset(r.var, act, base)?;
        Ok((base + off, dims))
    }

    /// The base of an array DEFINED with iSUB subscripts.
    fn isub_base(&self, v: VarId) -> Option<Ref> {
        let root = &self.module.vars[self.module.vars[v as usize].root as usize];
        match &root.storage {
            Storage::Defined(base, _) if base.subs.iter().flatten().any(has_isub) => {
                Some((**base).clone())
            }
            _ => None,
        }
    }

    /// The bit address of a reference's element (free subscripts: the
    /// first element).
    fn element_or_start(&mut self, r: &Ref, act: usize) -> R<(u64, Dims)> {
        // iSUB defining: the element of the base its subscripts select
        if let Some(base) = self.isub_base(r.var) {
            let (_, dims) = self.base_of(r, act)?;
            let mut subs = Vec::new();
            for (k, s) in r.subs.iter().enumerate() {
                subs.push(match s {
                    Some(e) => self.eval(e, act)?.as_i64(),
                    None => dims.get(k).map_or(1, |d| d.0),
                });
            }
            self.isubs.push(subs);
            let at = self.element_or_start(&base, act);
            self.isubs.pop();
            return Ok((at?.0, dims));
        }
        let (mut bit, dims) = self.base_of(r, act)?;
        let enabled = true;
        for (k, s) in r.subs.iter().enumerate() {
            let (lb, ub, stride) = dims.get(k).copied().unwrap_or((1, 1, 0));
            let i = match s {
                Some(e) => self.eval(e, act)?.as_i64(),
                None => lb,
            };
            if enabled && (i < lb || i > ub) {
                if self.enabled_now(act, cond::SUBSCRIPTRANGE) {
                    ON_EXTRA.with(|e| e.borrow_mut().sub = (i, lb, ub));
                    self.raise(Cond::SubscriptRange, 520, act)?;
                    self.raise(Cond::Error, 520, act)?;
                }
                if i < lb || i > ub + 1_000_000 {
                    return err(format!("subscript {i} out of range {lb}:{ub}"));
                }
            }
            bit = (bit as i64 + (i - lb) * stride as i64) as u64;
        }
        Ok((bit, dims))
    }

    fn enabled_now(&self, _act: usize, c: u16) -> bool {
        CUR_ENABLED.with(|e| e.get() & c != 0)
    }

    /// Location of a scalar reference.
    pub fn locate(&mut self, r: &Ref, act: usize) -> R<Loc> {
        let (bit, _) = self.element_or_start(r, act)?;
        let rb = self.refer_base_for_len(r, act)?;
        let var = &self.module.vars[r.var as usize];
        let ty = self
            .resolve_ty(var.ty.as_ref(), r.var, act, rb)?
            .ok_or_else(|| Intr::Fatal(format!("{} is a structure", var.name)))?;
        let repr = self.module.vars[r.var as usize].repr;
        Ok(Loc { bit, ty, repr })
    }

    // ---- loading and storing scalars -------------------------------------

    pub fn load(&self, loc: &Loc) -> R<Value> {
        let addr = (loc.bit / 8) as u32;
        Ok(match &loc.ty {
            Ty::Fixed {
                dec: true, p, q, ..
            } => {
                let n = usize::from(*p) / 2 + 1;
                let b = self.read(addr, n)?;
                let (mag, neg) = zeus_decimal::packed::decode_unchecked(&b);
                let m = mag as i128;
                Value::fixed(if neg { -m } else { m }, *q, true)
            }
            Ty::Fixed {
                dec: false,
                q,
                unsigned,
                ..
            } => {
                let (n, _) = loc.ty.storage(true);
                let mut b = self.read(addr, n as usize)?;
                if loc.repr & crate::ir::REPR_LITTLE != 0 {
                    b.reverse();
                }
                let v = zeus_decimal::binary::read(&b, !unsigned);
                Value::fixed(v, *q, false)
            }
            Ty::Float { dec: true, p } if self.module.dfp => {
                let f = dfp::fmt_for(*p);
                Value::Dfp(dfp::decode(&self.read(addr, f.bytes)?, f))
            }
            Ty::Float { .. } => {
                let n = crate::types::float_bytes(&loc.ty);
                let b = self.read(addr, n as usize)?;
                if loc.repr & crate::ir::REPR_IEEE != 0 {
                    Value::Float(match b.len() {
                        4 => f64::from(f32::from_be_bytes([b[0], b[1], b[2], b[3]])),
                        _ => f64::from_be_bytes(b[..8].try_into().unwrap_or([0; 8])),
                    })
                } else {
                    Value::Float(value::hfp_decode(&b))
                }
            }
            Ty::Char { len, var } => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => 0,
                };
                match var {
                    Varying::Fixed => Value::Char(self.read(addr, n)?),
                    Varying::Varying => {
                        let l = self.read(addr, 2)?;
                        let cur = (usize::from(prefix16(&l, loc.repr))).min(n);
                        Value::Char(self.read(addr + 2, cur)?)
                    }
                    Varying::VaryingZ => {
                        let b = self.read(addr, n + 1)?;
                        let end = b.iter().position(|&x| x == 0).unwrap_or(n);
                        Value::Char(b[..end].to_vec())
                    }
                }
            }
            Ty::Bit { len, var, .. } => {
                let n = match len {
                    Ext::Const(n) => u64::from(*n),
                    _ => 0,
                };
                match var {
                    Varying::Fixed => Value::Bit(self.read_bits(loc.bit, n)?),
                    _ => {
                        let l = self.read(addr, 2)?;
                        let cur = u64::from(prefix16(&l, loc.repr)).min(n);
                        Value::Bit(self.read_bits(loc.bit + 16, cur)?)
                    }
                }
            }
            Ty::Pic(p) => Value::Char(self.read(addr, p.len)?),
            Ty::Complex(t) => {
                let (n, _) = t.storage(true);
                let re = self.load(&Loc {
                    bit: loc.bit,
                    ty: (**t).clone(),
                    repr: loc.repr,
                })?;
                let im = self.load(&Loc {
                    bit: loc.bit + u64::from(n) * 8,
                    ty: (**t).clone(),
                    repr: loc.repr,
                })?;
                Value::cplx(re, im)
            }
            // UCHAR: n characters in 4n bytes; VARYING: the 2-byte count of
            // characters first; VARYINGZ: up to a '00'ux
            Ty::Uchar { len, var } => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => 0,
                };
                match var {
                    Varying::Fixed => Value::Char(conv::uchar_take(&self.read(addr, 4 * n)?, n).0),
                    Varying::Varying => {
                        let l = self.read(addr, 2)?;
                        let cur = usize::from(u16::from_be_bytes([l[0], l[1]])).min(n);
                        Value::Char(conv::uchar_take(&self.read(addr + 2, 4 * n)?, cur).0)
                    }
                    Varying::VaryingZ => {
                        let b = self.read(addr, 4 * n + 1)?;
                        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                        Value::Char(conv::uchar_take(&b[..end], n).0)
                    }
                }
            }
            // GRAPHIC, WIDECHAR: the stored bytes
            Ty::Wchar { len, var, .. } => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => 0,
                };
                match var {
                    Varying::Fixed => Value::Char(self.read(addr, 2 * n)?),
                    _ => {
                        let l = self.read(addr, 2)?;
                        let cur = (usize::from(u16::from_be_bytes([l[0], l[1]]))).min(n);
                        Value::Char(self.read(addr + 2, 2 * cur)?)
                    }
                }
            }
            Ty::Pointer | Ty::Offset(_) => {
                let b = self.read(addr, 4)?;
                Value::Ptr(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            }
            // an area: its header and the bytes in use
            Ty::Area(cap) => {
                let h = self.read(addr, AREA_HEADER as usize)?;
                let used = u32::from_be_bytes([h[4], h[5], h[6], h[7]]).min(*cap);
                let mut b = h.clone();
                b.extend(self.read(addr + AREA_HEADER, used as usize)?);
                Value::Char(b)
            }
            Ty::File => {
                let b = self.read(addr, 4)?;
                Value::File(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            }
            Ty::Label | Ty::Format => {
                let b = self.read(addr, 8)?;
                Value::Label(
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                    u32::from_be_bytes([b[4], b[5], b[6], b[7]]) as usize,
                )
            }
            Ty::Entry => {
                let b = self.read(addr, 8)?;
                Value::Entry(
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                    u32::from_be_bytes([b[4], b[5], b[6], b[7]]) as usize,
                )
            }
        })
    }

    /// Stores a value already converted to the location's type.
    pub fn store(&mut self, loc: &Loc, v: &Value) -> R<()> {
        let addr = (loc.bit / 8) as u32;
        match (&loc.ty, v) {
            (Ty::Fixed { dec: true, p, .. }, Value::Fixed { m, .. }) => {
                let n = usize::from(*p) / 2 + 1;
                let mut b = vec![0u8; n];
                let cap = 10u128.pow((2 * n - 1) as u32);
                let mag = m.unsigned_abs() % cap;
                zeus_decimal::packed::encode(&mut b, mag, if *m < 0 { 0x0D } else { 0x0C });
                self.write(addr, &b)?;
            }
            (Ty::Fixed { dec: false, .. }, Value::Fixed { m, .. }) => {
                let (n, _) = loc.ty.storage(true);
                let mut b = vec![0u8; n as usize];
                zeus_decimal::binary::write(&mut b, *m);
                if loc.repr & crate::ir::REPR_LITTLE != 0 {
                    b.reverse();
                }
                self.write(addr, &b)?;
            }
            (
                Ty::Float { dec: true, p },
                v @ (Value::Float(_) | Value::Dfp(_) | Value::Fixed { .. }),
            ) if self.module.dfp => {
                let f = dfp::fmt_for(*p);
                let d = conv::to_dfp(v).unwrap_or(dfp::Dfp::finite(false, 0, 0));
                let (d, _) = d.round(f);
                self.write(addr, &dfp::encode(&d, f))?;
            }
            (Ty::Float { .. }, Value::Float(f)) => {
                let n = crate::types::float_bytes(&loc.ty);
                let mut b = vec![0u8; n as usize];
                if loc.repr & crate::ir::REPR_IEEE != 0 {
                    match n {
                        4 => b.copy_from_slice(&(*f as f32).to_be_bytes()),
                        _ => b[..8].copy_from_slice(&f.to_be_bytes()),
                    }
                } else {
                    value::hfp_encode(*f, &mut b);
                }
                self.write(addr, &b)?;
            }
            (Ty::Char { len, var }, Value::Char(s)) => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => s.len(),
                };
                match var {
                    Varying::Fixed => {
                        let mut b = s.clone();
                        b.resize(n, SPACE);
                        self.write(addr, &b)?;
                    }
                    Varying::Varying => {
                        let cur = s.len().min(n);
                        self.write(addr, &prefix16_bytes(cur as u16, loc.repr))?;
                        self.write(addr + 2, &s[..cur])?;
                    }
                    Varying::VaryingZ => {
                        let cur = s.len().min(n);
                        let mut b = s[..cur].to_vec();
                        b.push(0);
                        self.write(addr, &b)?;
                    }
                }
            }
            (Ty::Bit { len, var, .. }, Value::Bit(bits)) => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => bits.len(),
                };
                match var {
                    Varying::Fixed => {
                        let mut b = bits.clone();
                        b.resize(n, false);
                        self.write_bits(loc.bit, &b)?;
                    }
                    _ => {
                        let cur = bits.len().min(n);
                        self.write(addr, &prefix16_bytes(cur as u16, loc.repr))?;
                        self.write_bits(loc.bit + 16, &bits[..cur])?;
                    }
                }
            }
            (Ty::Pic(p), Value::Char(s)) => {
                let mut b = s.clone();
                b.resize(p.len, SPACE);
                self.write(addr, &b)?;
            }
            (Ty::Complex(t), Value::Cplx(c)) => {
                let (n, _) = t.storage(true);
                self.store(
                    &Loc {
                        bit: loc.bit,
                        ty: (**t).clone(),
                        repr: loc.repr,
                    },
                    &c.0,
                )?;
                self.store(
                    &Loc {
                        bit: loc.bit + u64::from(n) * 8,
                        ty: (**t).clone(),
                        repr: loc.repr,
                    },
                    &c.1,
                )?;
            }
            (Ty::Uchar { len, var }, Value::Char(s)) => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => conv::uchar_count(s),
                };
                match var {
                    Varying::Fixed => {
                        let mut b = conv::uchar_fit(s, n);
                        b.resize(4 * n, 0x20);
                        self.write(addr, &b)?;
                    }
                    Varying::Varying => {
                        let (b, k) = conv::uchar_take(s, n);
                        self.write(addr, &(k as u16).to_be_bytes())?;
                        self.write(addr + 2, &b)?;
                    }
                    Varying::VaryingZ => {
                        let (mut b, _) = conv::uchar_take(s, n);
                        b.push(0);
                        self.write(addr, &b)?;
                    }
                }
            }
            (Ty::Wchar { len, var, graphic }, Value::Char(s)) => {
                let n = match len {
                    Ext::Const(n) => *n as usize,
                    _ => s.len() / 2,
                };
                let cur = (s.len() / 2).min(n);
                match var {
                    Varying::Fixed => {
                        let mut b = s[..2 * cur].to_vec();
                        let pad = conv::wide_space(*graphic);
                        while b.len() < 2 * n {
                            b.extend(pad);
                        }
                        self.write(addr, &b)?;
                    }
                    _ => {
                        self.write(addr, &(cur as u16).to_be_bytes())?;
                        self.write(addr + 2, &s[..2 * cur])?;
                    }
                }
            }
            (Ty::Pointer | Ty::Offset(_), Value::Ptr(p)) => self.write(addr, &p.to_be_bytes())?,
            (Ty::Area(cap), Value::Char(b)) => {
                let used = b
                    .get(4..8)
                    .map_or(0, |h| u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
                if used > *cap {
                    return Err(Intr::Fatal(format!(
                        "AREA: {used} bytes in use do not fit an area of {cap}"
                    )));
                }
                let mut h = vec![0u8; AREA_HEADER as usize];
                h[..4].copy_from_slice(&cap.to_be_bytes());
                h[4..8].copy_from_slice(&used.to_be_bytes());
                self.write(addr, &h)?;
                let data = b.get(AREA_HEADER as usize..).unwrap_or(&[]);
                let n = data.len().min(used as usize);
                self.write(addr + AREA_HEADER, &data[..n])?;
            }
            (Ty::File, Value::File(f)) => self.write(addr, &f.to_be_bytes())?,
            (Ty::Label | Ty::Format, Value::Label(l, a)) => {
                let mut b = l.to_be_bytes().to_vec();
                b.extend((*a as u32).to_be_bytes());
                self.write(addr, &b)?;
            }
            (Ty::Entry, Value::Entry(p, a)) => {
                let mut b = p.to_be_bytes().to_vec();
                b.extend((*a as u32).to_be_bytes());
                self.write(addr, &b)?;
            }
            (t, v) => return err(format!("cannot store {v:?} as {t:?}")),
        }
        Ok(())
    }

    /// Converts and stores a value of type `from` into a location.
    pub fn assign_loc(&mut self, loc: &Loc, v: Value, from: &Ty, act: usize) -> R<()> {
        // STRINGSIZE (disabled by default): a string source longer than a
        // fixed-length or VARYING target is truncated; the condition is raised
        // first and a normal return completes the truncated assignment
        // (Language Reference, "STRINGSIZE condition").
        if let Some(crate::types::Ext::Const(max)) = loc.ty.str_len() {
            let long = match &v {
                Value::Char(s) if loc.ty.is_char() => s.len() > max as usize,
                Value::Bit(b) if loc.ty.is_bit() => b.len() > max as usize,
                _ => false,
            };
            if long && self.enabled_now(act, cond::STRINGSIZE) {
                self.raise(Cond::StringSize, 150, act)?;
            }
        }
        let v = self.convert(v, from, &loc.ty, act)?;
        self.store(loc, &v)
    }

    // ---- aggregates ----------------------------------------------------

    /// The elements (scalar references) of an aggregate reference in
    /// row-major order, structures in member order.
    pub fn elements(&mut self, r: &Ref, act: usize) -> R<Vec<Loc>> {
        let m = self.module.clone();
        let var = &m.vars[r.var as usize];
        if var.ty.is_none() {
            let mut out = Vec::new();
            // a structure: each element of its dimensions, members in
            // order (array of structures: element by element)
            let free: Vec<usize> = r
                .subs
                .iter()
                .enumerate()
                .filter(|(_, s)| s.is_none())
                .map(|(i, _)| i)
                .collect();
            let (_, dims) = self.base_of(r, act)?;
            let combos = index_space(
                &free
                    .iter()
                    .map(|&k| (dims[k].0, dims[k].1))
                    .collect::<Vec<_>>(),
            );
            for combo in combos {
                let mut subs = r.subs.clone();
                for (k, i) in free.iter().zip(&combo) {
                    subs[*k] = Some(crate::sema::expr::mk(
                        Ek::Fixed(i128::from(*i), 0),
                        Ty::fixed_bin(31, 0),
                    ));
                }
                for &mem in &var.members {
                    let n = m.vars[mem as usize].dims.len();
                    let mut ms = subs.clone();
                    ms.resize(n, None);
                    let mr = Ref {
                        var: mem,
                        subs: ms,
                        locator: r.locator.clone(),
                    };
                    out.extend(self.elements(&mr, act)?);
                }
            }
            return Ok(out);
        }
        // iSUB defining: each element located through the base
        if self.isub_base(r.var).is_some() {
            let (_, dims) = self.base_of(r, act)?;
            let free: Vec<usize> = (0..r.subs.len()).filter(|&k| r.subs[k].is_none()).collect();
            let combos = index_space(
                &free
                    .iter()
                    .map(|&k| (dims[k].0, dims[k].1))
                    .collect::<Vec<_>>(),
            );
            let mut out = Vec::new();
            for c in combos {
                let mut subs = r.subs.clone();
                for (k, i) in free.iter().zip(&c) {
                    subs[*k] = Some(crate::sema::expr::mk(
                        Ek::Fixed(i128::from(*i), 0),
                        Ty::fixed_bin(31, 0),
                    ));
                }
                out.push(self.locate(
                    &Ref {
                        var: r.var,
                        subs,
                        locator: r.locator.clone(),
                    },
                    act,
                )?);
            }
            return Ok(out);
        }
        let (base, dims) = self.base_of(r, act)?;
        let rb = self.refer_base_for_len(r, act)?;
        let ty = self.resolve_ty(var.ty.as_ref(), r.var, act, rb)?.unwrap();
        let repr = self.module.vars[r.var as usize].repr;
        let mut fixed_off: i64 = 0;
        let mut free = Vec::new();
        for (k, s) in r.subs.iter().enumerate() {
            let (lb, _, stride) = dims[k];
            match s {
                Some(e) => fixed_off += (self.eval(e, act)?.as_i64() - lb) * stride as i64,
                None => free.push(k),
            }
        }
        let combos = index_space(
            &free
                .iter()
                .map(|&k| (dims[k].0, dims[k].1))
                .collect::<Vec<_>>(),
        );
        Ok(combos
            .into_iter()
            .map(|c| {
                let mut off = fixed_off;
                for (k, i) in free.iter().zip(&c) {
                    off += (i - dims[*k].0) * dims[*k].2 as i64;
                }
                Loc {
                    bit: (base as i64 + off) as u64,
                    ty: ty.clone(),
                    repr: repr,
                }
            })
            .collect())
    }

    /// The bytes of an aggregate (or scalar) reference's storage.
    pub fn aggregate_bytes(&mut self, r: &Ref, act: usize) -> R<Vec<u8>> {
        let var = self.module.vars[r.var as usize].clone();
        let root_dims = self.module.vars[var.root as usize].dims.len();
        if var.ty.is_some() && !r.subs.iter().any(|s| s.is_none()) {
            let loc = self.locate(r, act)?;
            let (n, _) = loc.ty.storage(true);
            return self.read((loc.bit / 8) as u32, n as usize);
        }
        // contiguous: from the start for the size of the whole
        let (bit, _) = self.element_or_start(r, act)?;
        let rb = self.refer_base(r, act)?;
        let size = if var.parent.is_none() {
            self.var_size(r.var, act, rb)? as usize
        } else {
            let mut n = u64::from(var.size);
            for d in &var.dims[root_dims.min(var.dims.len())..] {
                n *= (self.bound(d.ub, act, r.var, rb)? - self.bound(d.lb, act, r.var, rb)? + 1)
                    .max(0) as u64;
            }
            n as usize
        };
        self.read((bit / 8) as u32, size)
    }

    // ---- statements ----------------------------------------------------

    fn run_list(&mut self, list: &List, act: usize) -> R<()> {
        let mut i = 0;
        while i < list.stmts.len() {
            let node = &list.stmts[i];
            CUR_ENABLED.with(|e| e.set(node.enabled));
            CUR_LINE.with(|e| e.set(node.line));
            if let Some(c) = self.cov.as_mut()
                && !matches!(node.stmt, Stmt::Null)
            {
                *c.lines.entry((node.file, node.line)).or_default() += 1;
                self.cov_at = (node.file, node.line);
            }
            match self.exec(&node.stmt, act) {
                Ok(()) => i += 1,
                Err(Intr::Goto(l, a))
                    if a == act && self.module.labels[l as usize].list == list.id =>
                {
                    i = self.module.labels[l as usize].index;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn exec(&mut self, s: &Stmt, act: usize) -> R<()> {
        if let Some(sys) = self.sys.as_mut() {
            sys.count_tick();
        }
        match s {
            Stmt::Null => Ok(()),
            Stmt::Exec(x) => self.exec_stmt(x, act),
            Stmt::Assign(targets, value) => {
                // subscripts of the targets first, then the value
                let mut locs = Vec::new();
                for t in targets {
                    locs.push(self.target_loc(t, act)?);
                }
                let v = self.eval(value, act)?;
                for (t, l) in targets.iter().zip(locs) {
                    self.assign_target(t, l, v.clone(), &value.ty, act)?;
                }
                Ok(())
            }
            Stmt::ArrayAssign {
                targets,
                value,
                shape,
                rank,
            } => {
                let (_, dims) = self.base_of(shape, act)?;
                let free: Vec<(i64, i64)> = shape
                    .subs
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_none())
                    .map(|(k, _)| (dims[k].0, dims[k].1))
                    .collect();
                let _ = rank;
                let save = std::mem::take(&mut self.acts[act].index);
                for combo in index_space(&free) {
                    self.acts[act].index = combo;
                    let v = self.eval(value, act)?;
                    for t in targets {
                        let l = self.target_loc(t, act)?;
                        self.assign_target(t, l, v.clone(), &value.ty, act)?;
                    }
                }
                self.acts[act].index = save;
                Ok(())
            }
            Stmt::If(c, t, e) => {
                let at = self.cov_at;
                let truth = self.eval(c, act)?.truth();
                if let Some(cov) = self.cov.as_mut() {
                    let b = cov.branches.entry(at).or_default();
                    if truth {
                        b.0 += 1;
                    } else {
                        b.1 += 1;
                    }
                }
                if truth {
                    self.run_list(t, act)
                } else {
                    self.run_list(e, act)
                }
            }
            Stmt::Group(l) => self.run_list(l, act),
            Stmt::Do(id, kind, body) => self.do_loop(*id, kind, body, act),
            Stmt::Select(subject, whens, other) => {
                let save = self.acts[act].subject.take();
                if let Some(sx) = subject {
                    let v = self.eval(sx, act)?;
                    self.acts[act].subject = Some(v);
                }
                let mut chosen = None;
                'w: for (conds, unit) in whens {
                    for c in conds {
                        if self.eval(c, act)?.truth() {
                            chosen = Some(unit);
                            break 'w;
                        }
                    }
                }
                self.acts[act].subject = save;
                match chosen {
                    Some(u) => self.run_list(u, act),
                    None if other.id != 0 => self.run_list(other, act),
                    None => {
                        self.raise(Cond::Error, 3, act)?;
                        Ok(())
                    }
                }
            }
            Stmt::Call(callee, args) => {
                self.call(callee, args, act, None)?;
                Ok(())
            }
            Stmt::CallBuiltin(b, args) => self.call_builtin(*b, args, act),
            // PLIPARSE: each target gets the input up to its separator; the
            // target of the first separator not found gets the rest of the
            // input and the later targets the null string; the last target
            // gets what follows the last separator (LRM)
            Stmt::Parse { input, pairs, last } => {
                let Value::Char(mut rest) = self.eval(input, act)? else {
                    return err("PLIPARSE: the input is not a string");
                };
                let mut done = false;
                let assign = |me: &mut Self, t: &Option<Target>, v: Vec<u8>| -> R<()> {
                    if let Some(t) = t {
                        let l = me.target_loc(t, act)?;
                        me.assign_target(
                            t,
                            l,
                            Value::Char(v),
                            &crate::sema::expr::char_any(),
                            act,
                        )?;
                    }
                    Ok(())
                };
                for (t, s) in pairs {
                    if done {
                        assign(self, t, Vec::new())?;
                        continue;
                    }
                    let Value::Char(sep) = self.eval(s, act)? else {
                        return err("PLIPARSE: a separator is not a string");
                    };
                    let at = if sep.is_empty() {
                        None
                    } else {
                        rest.windows(sep.len()).position(|w| w == sep.as_slice())
                    };
                    match at {
                        Some(i) => {
                            let part = rest[..i].to_vec();
                            rest = rest[i + sep.len()..].to_vec();
                            assign(self, t, part)?;
                        }
                        None => {
                            assign(self, t, std::mem::take(&mut rest))?;
                            done = true;
                        }
                    }
                }
                if let Some(t) = last {
                    let v = if done { Vec::new() } else { rest };
                    assign(self, t, v)?;
                }
                Ok(())
            }
            // PLICKPT (Programming Guide, Requesting a checkpoint record):
            // 0 when the checkpoint record is written, 8 for a bad request
            // (an organization other than PS or PO), 12 when the data set
            // is missing. Zeus writes the check-id as the record; it keeps
            // no program state, so there is nothing to restart from.
            Stmt::Checkpoint { args, code } => {
                let mut s = Vec::new();
                for a in args {
                    s.push(match self.eval(a, act)? {
                        Value::Char(b) => {
                            zeus_cobol::ebcdic::decode(&b).trim().to_ascii_uppercase()
                        }
                        _ => std::string::String::new(),
                    });
                }
                let get = |k: usize| s.get(k).cloned().unwrap_or_default();
                let dd = if get(0).is_empty() {
                    "SYSCHK".to_string()
                } else {
                    get(0)
                };
                let org = if get(2).is_empty() {
                    "PS".to_string()
                } else {
                    get(2)
                };
                let rc = if org != "PS" && org != "PO" {
                    8
                } else {
                    match self.sort_dd(&dd) {
                        Some(d)
                            if std::fs::write(&d.path, zeus_cobol::ebcdic::encode(&get(1)))
                                .is_ok() =>
                        {
                            0
                        }
                        _ => 12,
                    }
                };
                if let Some(t) = code {
                    let l = self.target_loc(t, act)?;
                    self.assign_target(t, l, Value::int(rc), &Ty::fixed_bin(31, 0), act)?;
                }
                Ok(())
            }
            Stmt::Sort {
                sort,
                record,
                rc,
                input,
                output,
            } => self.plisrt(sort, record, rc, input.as_ref(), output.as_ref(), act),
            Stmt::LocNew {
                target,
                area,
                ty,
                value,
            } => {
                let v = match value {
                    Some(x) => Some(self.eval(x, act)?),
                    None => None,
                };
                // LOCNEWVALUE allocates what the value needs: a varying
                // string its current length (LRM: 17 bytes for a 15
                // character CHAR VARYING value); LOCNEWSPACE the maximum
                let size = match (&v, ty.varying()) {
                    (Some(Value::Char(b)), crate::types::Var::Varying) => b.len() as u32 + 2,
                    (Some(Value::Bit(b)), crate::types::Var::Varying) => {
                        b.len().div_ceil(8) as u32 + 2
                    }
                    _ => ty.storage(false).0,
                };
                let Some(p) = self.area_allocate(area, size, false, act)? else {
                    return Ok(());
                };
                let off = p.wrapping_sub(self.area_base(area.var, act)?);
                let l = self.target_loc(target, act)?;
                self.assign_target(target, l, Value::Ptr(off), &Ty::Offset(Some(area.var)), act)?;
                if let Some(v) = v {
                    let loc = Loc {
                        bit: u64::from(p) * 8,
                        ty: ty.clone(),
                        repr: 0,
                    };
                    self.assign_loc(&loc, v, ty, act)?;
                }
                Ok(())
            }
            Stmt::Return(v) => {
                let v = match v {
                    Some(e) => Some(self.eval(e, act)?),
                    None => None,
                };
                Err(Intr::Return(v))
            }
            Stmt::GoTo(e) => match self.eval(e, act)? {
                Value::Label(l, a) => {
                    let target = if let Ek::Label(_) = &*e.k {
                        self.act_of(act, self.module.labels[l as usize].block)?
                    } else {
                        a
                    };
                    Err(Intr::Goto(l, target))
                }
                v => err(format!("GO TO a non-label value {v:?}")),
            },
            Stmt::Leave(id) => Err(Intr::Leave(*id)),
            Stmt::Iterate(id) => Err(Intr::Iterate(*id)),
            Stmt::On(conds, unit, _snap) => {
                for c in conds {
                    let entry = unit.map(|b| (b, act));
                    if let Some(x) = self.acts[act].on.iter_mut().find(|x| x.0 == *c) {
                        x.1 = entry;
                    } else {
                        self.acts[act].on.push((c.clone(), entry));
                    }
                }
                Ok(())
            }
            Stmt::Revert(conds) => {
                self.acts[act].on.retain(|x| !conds.contains(&x.0));
                Ok(())
            }
            Stmt::Assert {
                kind,
                test,
                text,
                actual,
                expected,
                op,
                code,
            } => {
                use crate::ast::AssertKind as K;
                let bits = |v: Value| match v {
                    Value::Bit(b) => b,
                    v => vec![v.as_f64() != 0.0],
                };
                let ok = match (kind, test) {
                    (K::False, Some(t)) => !bits(self.eval(t, act)?).iter().any(|x| *x),
                    (_, Some(t)) => bits(self.eval(t, act)?).iter().any(|x| *x),
                    _ => false,
                };
                if ok {
                    return Ok(());
                }
                let chars = |me: &mut Self, e: &Option<Expr>| -> R<Vec<u8>> {
                    Ok(match e {
                        Some(e) => match me.eval(e, act)? {
                            Value::Char(c) => c,
                            _ => Vec::new(),
                        },
                        None => Vec::new(),
                    })
                };
                let extra = OnExtra {
                    text: chars(self, text)?,
                    actual: chars(self, actual)?,
                    expected: chars(self, expected)?,
                    operator: op.clone(),
                    ..Default::default()
                };
                ON_EXTRA.with(|e| *e.borrow_mut() = extra);
                self.signal(Cond::Assertion, *code, act, false)
            }
            Stmt::Signal(c) => {
                let code = signal_code(c);
                let enabled = match c {
                    Cond::Size => self.enabled_now(act, cond::SIZE),
                    Cond::StringRange => self.enabled_now(act, cond::STRINGRANGE),
                    Cond::StringSize => self.enabled_now(act, cond::STRINGSIZE),
                    Cond::SubscriptRange => self.enabled_now(act, cond::SUBSCRIPTRANGE),
                    Cond::Conformance => self.enabled_now(act, cond::CONFORMANCE),
                    _ => true,
                };
                if enabled {
                    self.signal(c.clone(), code, act, true)?;
                }
                Ok(())
            }
            Stmt::Resignal => {
                // continue the search beyond the current handler
                let mut a = Some(act);
                while let Some(i) = a {
                    if let Some((c, from)) = self.acts[i].handling.clone() {
                        let code = self.acts[i].cond.as_ref().map_or(0, |x| x.code);
                        return self
                            .search_from(c, code, from.wrapping_sub(1), act, false)
                            .map(|_| ());
                    }
                    a = self.acts[i].parent;
                }
                Ok(())
            }
            Stmt::Stop => Err(Intr::Stop),
            // EXIT ends the thread; in the main thread, the program
            Stmt::Exit if self.thread_base > 0 => Err(Intr::ExitThread),
            Stmt::Exit => Err(Intr::Stop),
            // ATTACH: Zeus runs the attached thread to its end at once, one
            // valid scheduling of the threads. ON-units are not inherited,
            // and ERROR or EXIT ends only the thread; STOP ends the program
            // (LRM, Multithreading facility).
            Stmt::Attach(call, task) => {
                self.threads += 1;
                let id = 0x7F00_0000u32 + self.threads;
                if let Some(t) = task {
                    let loc = self.locate(t, act)?;
                    self.assign_loc(&loc, Value::Ptr(id), &Ty::Pointer, act)?;
                }
                let save = self.thread_base;
                let base = self.acts.len();
                self.thread_base = base;
                let r = self.exec(call, act);
                self.thread_base = save;
                if self.acts.len() > base {
                    self.deactivate(base);
                }
                match r {
                    Ok(()) | Err(Intr::Terminate | Intr::ExitThread) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            // the attached thread has ended already
            Stmt::Thread(_, task) => {
                self.eval(task, act)?;
                Ok(())
            }
            Stmt::Put(s) => self.put(s, act),
            Stmt::Get(s) => self.get(s, act),
            Stmt::Open(specs) => {
                for s in specs {
                    self.open(s, act)?;
                }
                Ok(())
            }
            Stmt::Close(files) => {
                for f in files {
                    if let Value::File(id) = self.eval(f, act)? {
                        self.close(id)?;
                    }
                }
                Ok(())
            }
            Stmt::Flush(file) => {
                match file {
                    Some(f) => {
                        if let Value::File(id) = self.eval(f, act)? {
                            self.flush_file(id)?;
                        }
                    }
                    None => {
                        for id in 0..self.files.len() {
                            self.flush_file(id as FileId)?;
                        }
                    }
                }
                Ok(())
            }
            Stmt::Read(r) => self.read_stmt(r, act),
            Stmt::Write(r) => self.write_stmt(r, act),
            Stmt::Locate(item, r) => self.locate_stmt(item, r, act),
            Stmt::Rewrite(r) => self.rewrite_stmt(r, act),
            Stmt::Delete(r) => self.delete_stmt(r, act),
            Stmt::Allocate(items) => {
                for (v, set, given, area) in items {
                    if let Storage::Controlled(_, slots) = &self.module.vars[*v as usize].storage {
                        let slots = slots.clone();
                        self.allocate_controlled(*v, &slots, given, act)?;
                        continue;
                    }
                    // REFER extents: their initial values size the generation
                    let m = self.module.clone();
                    let refers: Vec<usize> = (0..m.refers.len())
                        .filter(|&n| m.vars[m.refers[n].object as usize].root == *v)
                        .collect();
                    let mut rv = vec![0i64; m.refers.len()];
                    for &n in &refers {
                        let a = self.act_of(act, m.vars[*v as usize].block).unwrap_or(act);
                        rv[n] = self.eval(&m.refers[n].init, a)?.as_i64();
                    }
                    REFER_OVERRIDE.with(|o| *o.borrow_mut() = Some(rv.clone()));
                    let size = self.var_size(*v, act, None);
                    REFER_OVERRIDE.with(|o| *o.borrow_mut() = None);
                    let size = size?;
                    let p = match area {
                        Some(a) => match self.area_alloc(a, size as u32, act)? {
                            Some(p) => p,
                            None => continue,
                        },
                        None => self.heap_allocate(size as u32)?,
                    };
                    for &n in &refers {
                        let obj = &m.vars[m.refers[n].object as usize];
                        let loc = Loc {
                            bit: u64::from(p) * 8 + obj.bit_offset,
                            ty: obj.ty.clone().unwrap(),
                            repr: obj.repr,
                        };
                        self.store(&loc, &Value::int(rv[n]))?;
                    }
                    let ptr = Value::Ptr(p);
                    match set {
                        Some(t) => {
                            let l = self.target_loc(t, act)?;
                            self.assign_target(t, l, ptr, &Ty::Pointer, act)?;
                        }
                        None => {
                            // the declared locator
                            let Storage::Based(Some(loc)) = &self.module.vars[*v as usize].storage
                            else {
                                return err("ALLOCATE of a BASED variable without a locator");
                            };
                            let loc = loc.clone();
                            let Ek::Load(r) = &*loc.k else {
                                return err("ALLOCATE: the locator is not a variable");
                            };
                            let l = self.locate(r, act)?;
                            self.assign_loc(&l, ptr, &Ty::Pointer, act)?;
                        }
                    }
                    // INITIAL of the based variable and its members
                    let m = self.module.clone();
                    for init in &m.static_inits {
                        if m.vars[init.var as usize].root == *v
                            && matches!(m.vars[*v as usize].storage, Storage::Based(_))
                        {
                            self.initialize_at(init, act, Some(p))?;
                        }
                    }
                }
                Ok(())
            }
            Stmt::Fetch(items) => {
                for (name, title) in items {
                    let module = match title {
                        Some(t) => match self.eval(t, act)? {
                            Value::Char(c) => {
                                zeus_cobol::ebcdic::decode(&c).trim().to_ascii_uppercase()
                            }
                            _ => name.clone(),
                        },
                        None => name.clone(),
                    };
                    let known = self.sys().load_program(&module)
                        || self.env.linker.as_ref().is_some_and(|l| l.load(&module));
                    if !known {
                        // the module cannot be found: ERROR with condition code
                        // 9250 (Messages and Codes, "Procedure to be fetched
                        // cannot be found"; 9251 is a transmission error)
                        self.raise(Cond::Error, 9250, act)?;
                        continue;
                    }
                    if module != *name {
                        self.titles.insert(name.clone(), module);
                    }
                }
                Ok(())
            }
            Stmt::Release(names) => {
                let names: Vec<String> = if names.is_empty() {
                    self.titles.keys().cloned().collect()
                } else {
                    names.clone()
                };
                for n in names {
                    let module = self.titles.remove(&n).unwrap_or(n);
                    if let Some(l) = &self.env.linker {
                        l.release(&module);
                    }
                }
                Ok(())
            }
            Stmt::Free(items) => {
                for (v, loc) in items {
                    let root = self.module.vars[*v as usize].root;
                    // a BASED generation: no longer allocated (UNALLOCATED)
                    if let Storage::Based(..) = self.module.vars[root as usize].storage {
                        let r = Ref {
                            var: *v,
                            subs: Vec::new(),
                            locator: loc.clone().map(Box::new),
                        };
                        if let Ok(l) = self.locate(&r, act) {
                            self.allocs.remove(&((l.bit / 8) as u32));
                        }
                    }
                    if let Storage::Controlled(..) = self.module.vars[root as usize].storage {
                        let anchor = self.anchor_addr(root, act)?;
                        let g = self.generation(anchor)?;
                        if g == 0 {
                            return err(format!(
                                "FREE of {}, which is not allocated",
                                self.module.vars[root as usize].name
                            ));
                        }
                        let prev = self.word_at(g)?;
                        self.write(anchor, &prev.to_be_bytes())?;
                    }
                }
                Ok(())
            }
            Stmt::Display(v, reply) => {
                let s = self.eval(v, act)?;
                let Value::Char(b) = s else {
                    return err("DISPLAY of a non-character value");
                };
                let _ = self.env.msgout.write_all(&zeus_cobol::ebcdic::to_host(&b));
                let _ = self.env.msgout.write_all(b"\n");
                let _ = self.env.msgout.flush();
                if let Some((t, ty)) = reply {
                    let line = self
                        .env
                        .stdin
                        .as_mut()
                        .and_then(|l| {
                            if l.is_empty() {
                                None
                            } else {
                                Some(l.remove(0))
                            }
                        })
                        .unwrap_or_default();
                    let l = self.target_loc(t, act)?;
                    let v = Value::Char(zeus_cobol::ebcdic::encode(&line));
                    self.assign_target(t, l, v, &crate::sema::expr::char_any(), act)?;
                    let _ = ty;
                }
                Ok(())
            }
            Stmt::Delay(e) => {
                let ms = self.eval(e, act)?.as_i64().clamp(0, 86_400_000);
                std::thread::sleep(std::time::Duration::from_millis(ms as u64));
                Ok(())
            }
            Stmt::Begin(b) => {
                let a = self.activate(*b, Some(act), Vec::new(), None)?;
                let body = self.module.blocks[*b as usize].body.clone();
                let r = self.run_list(&body, a);
                self.deactivate(a);
                r
            }
        }
    }

    fn do_loop(&mut self, id: LoopId, kind: &DoKind, body: &List, act: usize) -> R<()> {
        // runs the body once; Ok(false) when LEAVE
        let once = |me: &mut Machine| -> R<bool> {
            match me.run_list(body, act) {
                Ok(()) => Ok(true),
                Err(Intr::Leave(l)) if l == id => Ok(false),
                Err(Intr::Iterate(l)) if l == id => Ok(true),
                Err(e) => Err(e),
            }
        };
        match kind {
            DoKind::Group => {
                once(self)?;
                Ok(())
            }
            DoKind::Loop { while_, until } => loop {
                if let Some(w) = while_
                    && !self.eval(w, act)?.truth()
                {
                    return Ok(());
                }
                if !once(self)? {
                    return Ok(());
                }
                if let Some(u) = until
                    && self.eval(u, act)?.truth()
                {
                    return Ok(());
                }
            },
            DoKind::Iter { var, var_ty, specs } => {
                for s in specs {
                    let loc = self.target_loc(var, act)?;
                    let start = self.eval(&s.start, act)?;
                    let to = match &s.to {
                        Some(e) => Some((self.eval(e, act)?, e.ty.clone())),
                        None => None,
                    };
                    let by = match &s.by {
                        Some(e) => Some((self.eval(e, act)?, e.ty.clone())),
                        None if to.is_some() => {
                            Some((Value::fixed(1, 0, true), Ty::fixed_dec(1, 0)))
                        }
                        None => None,
                    };
                    self.assign_target(var, loc.clone(), start, var_ty, act)?;
                    let single = s.to.is_none() && s.by.is_none() && s.repeat.is_none();
                    loop {
                        let cur = self.target_value(var, &loc, act)?;
                        if let (Some((tv, tt)), Some((bv, _))) = (&to, &by) {
                            let neg = bv.as_f64() < 0.0;
                            let past = if neg {
                                self.cmp_arith(&cur, var_ty, tv, tt)? == std::cmp::Ordering::Less
                            } else {
                                self.cmp_arith(&cur, var_ty, tv, tt)? == std::cmp::Ordering::Greater
                            };
                            if past {
                                break;
                            }
                        }
                        if let Some(w) = &s.while_
                            && !self.eval(w, act)?.truth()
                        {
                            break;
                        }
                        if !once(self)? {
                            return Ok(());
                        }
                        if let Some(u) = &s.until
                            && self.eval(u, act)?.truth()
                        {
                            break;
                        }
                        if single {
                            break;
                        }
                        if let Some(rep) = &s.repeat {
                            let v = self.eval(rep, act)?;
                            self.assign_target(var, loc.clone(), v, &rep.ty, act)?;
                        } else if let Some((bv, bt)) = &by {
                            let cur = self.target_value(var, &loc, act)?;
                            let (v, t) = self.add_values(&cur, var_ty, bv, bt, act)?;
                            self.assign_target(var, loc.clone(), v, &t, act)?;
                        }
                    }
                }
                Ok(())
            }
        }
    }

    // ---- targets ---------------------------------------------------------

    /// Evaluates the location parts of a target (subscripts, SUBSTR
    /// positions).
    fn target_loc(&mut self, t: &Target, act: usize) -> R<TargetLoc> {
        Ok(match t {
            Target::Condition(b) => TargetLoc::Condition(*b),
            Target::Ref(r) => TargetLoc::Loc(self.locate(r, act)?),
            Target::Substr(r, s, n) => {
                let loc = self.locate(r, act)?;
                let s = self.eval(s, act)?.as_i64();
                let n = match n {
                    Some(n) => Some(self.eval(n, act)?.as_i64()),
                    None => None,
                };
                TargetLoc::Substr(loc, s, n)
            }
            Target::Unspec(r) | Target::String(r) => TargetLoc::Bytes(r.clone()),
        })
    }

    fn target_value(&mut self, _t: &Target, l: &TargetLoc, _act: usize) -> R<Value> {
        match l {
            TargetLoc::Loc(loc) => self.load(loc),
            _ => err("pseudovariable as a DO control variable"),
        }
    }

    pub(crate) fn assign_target(
        &mut self,
        t: &Target,
        l: TargetLoc,
        v: Value,
        from: &Ty,
        act: usize,
    ) -> R<()> {
        match l {
            TargetLoc::Condition(b) => {
                let to = if b == crate::builtin::Bif::OnChar {
                    Ty::char(1)
                } else {
                    crate::sema::expr::char_any()
                };
                let Value::Char(text) = self.convert(v, from, &to, act)? else {
                    return err("condition repair requires characters");
                };
                PENDING_CONV.with(|pending| {
                    let mut pending = pending.borrow_mut();
                    let Some((source, bad)) = pending.as_mut() else {
                        return err("condition repair outside CONVERSION");
                    };
                    if b == crate::builtin::Bif::OnChar {
                        let Some(index) = source.iter().position(|c| c == bad) else {
                            return err("ONCHAR has no invalid character");
                        };
                        source[index] = text[0];
                        *bad = text[0];
                    } else {
                        *source = text;
                    }
                    Ok(())
                })
            }
            TargetLoc::Loc(loc) => self.assign_loc(&loc, v, from, act),
            TargetLoc::Substr(loc, s, n) => {
                let cur = self.load(&loc)?;
                let bit = loc.ty.is_bit();
                let len = match &cur {
                    Value::Char(c) => c.len(),
                    Value::Bit(b) => b.len(),
                    _ => 0,
                } as i64;
                let n = n.unwrap_or(len - s + 1);
                if s < 1 || n < 0 || s + n - 1 > len {
                    if self.enabled_now(act, cond::STRINGRANGE) {
                        self.raise(Cond::StringRange, 350, act)?;
                    }
                    if s < 1 || s + n - 1 > len {
                        return Ok(());
                    }
                }
                let (s, n) = ((s - 1) as usize, n.max(0) as usize);
                if bit {
                    let v = self.convert(v, from, &Ty::bit(n as u32), act)?;
                    let (Value::Bit(mut whole), Value::Bit(part)) = (cur, v) else {
                        return err("SUBSTR type");
                    };
                    whole[s..s + n].copy_from_slice(&part[..n]);
                    self.store(&loc, &Value::Bit(whole))
                } else {
                    let v = self.convert(v, from, &Ty::char(n as u32), act)?;
                    let (Value::Char(mut whole), Value::Char(part)) = (cur, v) else {
                        return err("SUBSTR type");
                    };
                    whole[s..s + n].copy_from_slice(&part[..n]);
                    self.store(&loc, &Value::Char(whole))
                }
            }
            TargetLoc::Bytes(r) => {
                let unspec = matches!(t, Target::Unspec(_));
                let start = self.element_or_start(&r, act)?.0;
                let size = self.aggregate_bytes(&r, act)?.len();
                if unspec {
                    let v = self.convert(v, from, &Ty::bit(size as u32 * 8), act)?;
                    let Value::Bit(bits) = v else {
                        return err("UNSPEC");
                    };
                    self.write_bits(start, &bits)
                } else {
                    let v = self.convert(v, from, &Ty::char(size as u32), act)?;
                    let Value::Char(b) = v else {
                        return err("STRING");
                    };
                    self.write((start / 8) as u32, &b)
                }
            }
        }
    }

    // ---- calls -----------------------------------------------------------

    /// Binds arguments and runs a procedure; its value (functions).
    fn call(
        &mut self,
        callee: &Callee,
        args: &[Arg],
        act: usize,
        rt: Option<&Ty>,
    ) -> R<Option<Value>> {
        // the activation the static parent is found from: the caller's,
        // or the one an entry value was taken in
        let (pid, entry, env) = match callee {
            Callee::Proc(p) => (*p, None, act),
            Callee::Entry(p, k) => (*p, Some(*k), act),
            Callee::External(name) => return self.call_external(name, args, act, rt),
            Callee::Var(e) => match self.eval(e, act)? {
                Value::Entry(p, _) if p == bif::NULL_ENTRY => return err("call of NULLENTRY"),
                Value::Entry(p, a) => (p, None, a),
                _ => return err("call of a non-entry value"),
            },
        };
        let m = self.module.clone();
        let proc = &m.procs[pid as usize];
        let (params, start) = match entry {
            Some(k) => (proc.entries[k].1.clone(), proc.entries[k].2),
            None => (proc.params.clone(), 0),
        };
        // bind arguments (evaluated in the caller)
        let block = proc.block;
        let nparams = m
            .vars
            .iter()
            .filter(|v| v.block == block && matches!(v.storage, Storage::Param(_)))
            .count()
            .max(params.len());
        let mut bindings: Vec<Option<Binding>> = vec![None; nparams];
        let mut dummies = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let Some(&pv) = params.get(i) else { break };
            // a CONTROLLED parameter: the anchor of the argument
            if let Storage::Controlled(c, _) = m.vars[pv as usize].storage
                && c & crate::ir::CTL_PARAM != 0
            {
                let k = (c & !crate::ir::CTL_PARAM) as usize;
                let Arg::Ref(r) = a else {
                    return err("the argument of a CONTROLLED parameter is not a variable");
                };
                let root = m.vars[r.var as usize].root;
                let anchor = self.anchor_addr(root, act)?;
                if k < bindings.len() {
                    bindings[k] = Some(Binding {
                        bit: u64::from(anchor) * 8,
                        dims: Vec::new(),
                        len: None,
                    });
                }
                continue;
            }
            let Storage::Param(k) = m.vars[pv as usize].storage else {
                continue;
            };
            let b = self.bind_arg(a, pv, act, &mut dummies)?;
            if (k as usize) < bindings.len() {
                bindings[k as usize] = b;
            }
        }
        // LIST: the arguments after the declared parameters, one after
        // another (LRM, LIST attribute): BYVALUE values, each rounded up to
        // a multiple of 4 bytes (VARGSIZE), or BYADDR 4-byte addresses
        let mut varglist = 0;
        if proc.vararg != 0 {
            let extra = &args[params.len().min(args.len())..];
            let mut area = Vec::new();
            for a in extra {
                let (addr, ty) = match a {
                    Arg::Ref(r) => {
                        let (bit, _) = self.element_or_start(r, act)?;
                        (bit / 8, m.vars[r.var as usize].ty.clone())
                    }
                    Arg::Dummy(e) => {
                        let v = self.eval(e, act)?;
                        let (n, _) = e.ty.storage(true);
                        let at = self.stack_alloc(n.max(1));
                        dummies.push(at);
                        let loc = Loc {
                            bit: u64::from(at) * 8,
                            ty: e.ty.clone(),
                            repr: 0,
                        };
                        self.store(&loc, &v)?;
                        (u64::from(at), Some(e.ty.clone()))
                    }
                    Arg::Omitted => (0, None),
                };
                if proc.vararg == 2 {
                    let n = ty.map_or(0, |t| t.storage(true).0) as usize;
                    let mut b = self.read(addr as u32, n)?;
                    b.resize(n.div_ceil(4) * 4, 0);
                    area.extend(b);
                } else {
                    area.extend((addr as u32).to_be_bytes());
                }
            }
            varglist = self.stack_alloc((area.len() as u32).max(4));
            self.write(varglist, &area)?;
        }
        self.depth += 1;
        if self.depth > 2000 {
            return err("procedure calls nested too deeply");
        }
        // the static parent: the activation of the containing block
        let parent = match m.blocks[block as usize].parent {
            Some(pb) if m.blocks[pb as usize].name != "*PACKAGE" => Some(self.act_of(env, pb)?),
            _ => None,
        };
        let a = self.activate(block, parent, bindings, proc.returns.clone());
        let a = match a {
            Ok(a) => a,
            Err(e) => {
                self.depth -= 1;
                return Err(e);
            }
        };
        self.acts[a].varglist = varglist;
        let body = &m.blocks[block as usize].body;
        let r = if start > 0 {
            let tail = List {
                id: body.id,
                stmts: body.stmts[start..].to_vec(),
            };
            self.run_list(&tail, a)
        } else {
            self.run_list(body, a)
        };
        self.deactivate(a);
        self.depth -= 1;
        match r {
            Ok(()) => Ok(None),
            Err(Intr::Return(v)) => Ok(v),
            Err(e) => Err(e),
        }
    }

    /// The binding of an argument: the variable itself or a dummy.
    fn bind_arg(
        &mut self,
        a: &Arg,
        param: VarId,
        act: usize,
        dummies: &mut Vec<u32>,
    ) -> R<Option<Binding>> {
        let m = self.module.clone();
        let pvar = &m.vars[param as usize];
        // BYVALUE: the procedure works on a copy, so its assignments do not
        // reach the argument (Language Reference, BYVALUE attribute)
        if pvar.byvalue
            && let Arg::Ref(r) = a
            && r.subs.iter().all(Option::is_some)
            && let Some(ty) = m.vars[r.var as usize].ty.clone()
        {
            let copy = Expr {
                k: Box::new(crate::ir::Ek::Load(r.clone())),
                ty,
            };
            return self.bind_arg(&Arg::Dummy(copy), param, act, dummies);
        }
        Ok(match a {
            Arg::Omitted => None,
            Arg::Ref(r) => {
                let (bit, dims) = self.element_or_start(r, act)?;
                let free: Vec<(i64, i64, u64)> = r
                    .subs
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_none())
                    .map(|(k, _)| dims[k])
                    .collect();
                let rb = self.refer_base_for_len(r, act)?;
                let var = &m.vars[r.var as usize];
                let ty = self.resolve_ty(var.ty.as_ref(), r.var, act, rb)?;
                let len = ty.as_ref().and_then(|t| match t.str_len() {
                    Some(Ext::Const(n)) => Some(n),
                    _ => None,
                });
                let _ = pvar;
                Some(Binding {
                    bit,
                    dims: free,
                    len,
                })
            }
            Arg::Dummy(e) => {
                let v = self.eval(e, act)?;
                let ty = match &pvar.ty {
                    Some(t) if !matches!(t.str_len(), Some(Ext::Star)) => t.clone(),
                    _ => match (&e.ty, &v) {
                        (Ty::Char { var, .. }, Value::Char(c)) => Ty::Char {
                            len: Ext::Const(c.len() as u32),
                            var: *var,
                        },
                        (Ty::Bit { var, .. }, Value::Bit(b)) => Ty::Bit {
                            len: Ext::Const(b.len() as u32),
                            var: *var,
                            aligned: false,
                        },
                        (t, _) => t.clone(),
                    },
                };
                let (size, _) = ty.storage(true);
                let addr = self.stack_alloc(size.max(1));
                dummies.push(addr);
                let loc = Loc {
                    bit: u64::from(addr) * 8,
                    ty: ty.clone(),
                    repr: 0,
                };
                let v = self.convert(v, &e.ty, &ty, act)?;
                self.store(&loc, &v)?;
                let len = match ty.str_len() {
                    Some(Ext::Const(n)) => Some(n),
                    _ => None,
                };
                Some(Binding {
                    bit: loc.bit,
                    dims: Vec::new(),
                    len,
                })
            }
        })
    }

    /// CALL of an external entry: a COBOL program of the run unit, or a
    /// procedure of another PL/I module (through the linker, with the run
    /// unit's storage lent to it). Arguments are passed by reference.
    fn call_external(
        &mut self,
        name: &str,
        args: &[Arg],
        act: usize,
        rt: Option<&Ty>,
    ) -> R<Option<Value>> {
        let mut refs = Vec::new();
        for a in args {
            refs.push(match a {
                Arg::Omitted => XRef::default(),
                Arg::Ref(r) => {
                    let (bit, dims) = self.element_or_start(r, act)?;
                    let len = self.aggregate_bytes(r, act)?.len();
                    let rb = self.refer_base_for_len(r, act)?;
                    let var = &self.module.vars[r.var as usize];
                    let ty = self.resolve_ty(var.ty.as_ref(), r.var, act, rb)?;
                    let free = r
                        .subs
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.is_none())
                        .map(|(k, _)| (dims[k].0, dims[k].1))
                        .collect();
                    XRef {
                        addr: Some((bit / 8) as usize),
                        len,
                        dims: free,
                        strlen: match ty.as_ref().and_then(Ty::str_len) {
                            Some(Ext::Const(n)) => Some(n),
                            _ => None,
                        },
                    }
                }
                Arg::Dummy(e) => {
                    let v = self.eval(e, act)?;
                    let ty = match (&e.ty, &v) {
                        (t, Value::Char(c)) if !matches!(t.str_len(), Some(Ext::Const(_))) => {
                            t.with_len(Ext::Const(c.len() as u32))
                        }
                        (t, _) => t.clone(),
                    };
                    let (n, _) = ty.storage(true);
                    let tmp = self.heap_alloc(n);
                    self.store(
                        &Loc {
                            bit: u64::from(tmp) * 8,
                            ty: ty.clone(),
                            repr: 0,
                        },
                        &v,
                    )?;
                    XRef {
                        addr: Some(tmp as usize),
                        len: n as usize,
                        dims: Vec::new(),
                        strlen: match ty.str_len() {
                            Some(Ext::Const(n)) => Some(n),
                            _ => None,
                        },
                    }
                }
            });
        }
        // a fetched entry: its load module
        let titled = self.titles.get(name).cloned();
        let name = titled.as_deref().unwrap_or(name);
        // the callee may be another PL/I machine on this thread
        let (enabled, line) = (CUR_ENABLED.with(|c| c.get()), CUR_LINE.with(|c| c.get()));
        let _ = self.env.stdout.flush();
        // a COBOL program of the run unit, else a PL/I module
        let mut r = match self.sys().call_program(name, &refs) {
            Ok(Some(e)) => Some(Ok(e)),
            Ok(None) => None,
            Err(m) => Some(Err(m)),
        };
        // a program of the host (PLITDLI, ...)
        if r.is_none() {
            r = self.sys().call_native(name, &refs).map(|x| {
                x.map(|rc| XEnd {
                    rc,
                    ret: None,
                    stop: false,
                })
            });
        }
        if r.is_none()
            && let Some(l) = self.env.linker.clone()
        {
            let sys = self.sys.take().expect("storage of the run unit");
            let (back, x) = l.call(name, sys, &refs);
            self.sys = Some(back);
            r = x;
        }
        CUR_ENABLED.with(|c| c.set(enabled));
        CUR_LINE.with(|c| c.set(line));
        let Some(r) = r else {
            return err(format!("external procedure {name} not found"));
        };
        let end = match r {
            Ok(e) => e,
            Err(m) if m.starts_with(ABEND) => return Err(Intr::Terminate),
            Err(m) => return err(m),
        };
        self.rc = end.rc;
        if end.stop {
            return Err(Intr::Stop);
        }
        match (rt, end.ret) {
            (Some(t), Some(bytes)) => {
                let t = match t.str_len() {
                    Some(Ext::Const(_)) | None => t.clone(),
                    _ => {
                        let n = bytes.len() as u32;
                        t.with_len(Ext::Const(if t.varying() == crate::types::Var::Varying {
                            n.saturating_sub(2)
                        } else {
                            n
                        }))
                    }
                };
                let tmp = self.heap_alloc(bytes.len() as u32);
                self.write(tmp, &bytes)?;
                Ok(Some(self.load(&Loc {
                    bit: u64::from(tmp) * 8,
                    ty: t,
                    repr: 0,
                })?))
            }
            (Some(_), None) => err(format!("{name} returned no value")),
            _ => Ok(None),
        }
    }

    /// Whether this module has external procedure (or entry) `name`.
    pub fn has_entry(&self, name: &str) -> bool {
        self.module
            .procs
            .iter()
            .any(|p| p.external && (p.name == name || p.entries.iter().any(|e| e.0 == name)))
    }

    /// Runs external procedure (or entry) `name` of this module for a
    /// caller of another module, with the arguments at their addresses in
    /// the run unit's storage (lent to this module). None: no such entry.
    pub fn call_entry(&mut self, name: &str, args: &[XRef]) -> Result<Option<XEnd>, String> {
        let m = self.module.clone();
        let name = name.to_ascii_uppercase();
        let found = m.procs.iter().enumerate().find_map(|(i, p)| {
            if !p.external {
                return None;
            }
            if p.name == name {
                return Some((i, p.params.clone(), 0));
            }
            p.entries
                .iter()
                .find(|e| e.0 == name)
                .map(|e| (i, e.1.clone(), e.2))
        });
        let Some((pid, params, start)) = found else {
            return Ok(None);
        };
        if !self.started {
            self.started = true;
            if let Err(e) = self.static_init() {
                return Err(self.report(e));
            }
        }
        let proc = &m.procs[pid];
        let nparams = m
            .vars
            .iter()
            .filter(|v| v.block == proc.block && matches!(v.storage, Storage::Param(_)))
            .count()
            .max(params.len());
        let mut bindings: Vec<Option<Binding>> = vec![None; nparams];
        for (i, x) in args.iter().enumerate() {
            let Some(&pv) = params.get(i) else { break };
            let Storage::Param(k) = m.vars[pv as usize].storage else {
                continue;
            };
            let Some(addr) = x.addr else { continue };
            let var = &m.vars[pv as usize];
            let star = var
                .dims
                .iter()
                .any(|d| d.lb == Bound::Star || d.ub == Bound::Star);
            let dims = if star && !x.dims.is_empty() {
                let elem = match &var.ty {
                    Some(t) => {
                        u64::from(
                            t.with_len(Ext::Const(x.strlen.unwrap_or(0)))
                                .storage(true)
                                .0,
                        ) * 8
                    }
                    None => u64::from(var.size) * 8,
                };
                let mut strides = vec![0u64; x.dims.len()];
                let mut s = elem;
                for k in (0..x.dims.len()).rev() {
                    strides[k] = s;
                    s *= (x.dims[k].1 - x.dims[k].0 + 1).max(0) as u64;
                }
                x.dims
                    .iter()
                    .zip(strides)
                    .map(|(&(l, u), s)| (l, u, s))
                    .collect()
            } else {
                Vec::new()
            };
            let len = match var.ty.as_ref().and_then(Ty::str_len) {
                Some(Ext::Star) => {
                    Some(
                        x.strlen
                            .unwrap_or_else(|| match var.ty.as_ref().map(Ty::varying) {
                                Some(crate::types::Var::Varying) => {
                                    (x.len as u32).saturating_sub(2)
                                }
                                _ => x.len as u32,
                            }),
                    )
                }
                Some(Ext::Const(n)) => Some(n),
                _ => None,
            };
            if (k as usize) < bindings.len() {
                bindings[k as usize] = Some(Binding {
                    bit: addr as u64 * 8,
                    dims,
                    len,
                });
            }
        }
        let saved = (CUR_ENABLED.with(|c| c.get()), CUR_LINE.with(|c| c.get()));
        CUR_ENABLED.with(|c| c.set(cond::DEFAULT));
        // each call is a program instance of its own for the CICS host:
        // its HANDLE CONDITION labels are not the caller's
        let saved_instance = self.cics_instance;
        self.cics_instance = CALLED_INSTANCE.with(|c| {
            let n = c.get() + 1;
            c.set(n);
            CALLED_INSTANCE_BASE + n
        });
        let r = (|| -> R<Option<Value>> {
            let a = self.activate(proc.block, None, bindings, proc.returns.clone())?;
            let body = &m.blocks[proc.block as usize].body;
            let r = if start > 0 {
                let tail = List {
                    id: body.id,
                    stmts: body.stmts[start..].to_vec(),
                };
                self.run_list(&tail, a)
            } else {
                self.run_list(body, a)
            };
            self.deactivate(a);
            match r {
                Ok(()) => Ok(None),
                Err(Intr::Return(v)) => Ok(v),
                Err(e) => Err(e),
            }
        })();
        self.cics_instance = saved_instance;
        CUR_ENABLED.with(|c| c.set(saved.0));
        CUR_LINE.with(|c| c.set(saved.1));
        self.complete_lines();
        let _ = self.env.stdout.flush();
        let (v, stop) = match r {
            Ok(v) => (v, false),
            // EXEC CICS RETURN or XCTL in a called procedure ends the
            // program that called it as well (its LINK level)
            Err(Intr::Stop) | Err(Intr::CicsReturn) => (None, true),
            Err(e) => return Err(self.report(e)),
        };
        let ret = match (v, &proc.returns) {
            (Some(v), Some(t)) => {
                let t = match (&v, t.str_len()) {
                    (Value::Char(c), Some(e)) if !matches!(e, Ext::Const(_)) => {
                        t.with_len(Ext::Const(c.len() as u32))
                    }
                    _ => t.clone(),
                };
                let (n, _) = t.storage(true);
                let tmp = self.heap_alloc(n);
                let loc = Loc {
                    bit: u64::from(tmp) * 8,
                    ty: t,
                    repr: 0,
                };
                self.store(&loc, &v).map_err(|e| self.report(e))?;
                Some(self.read(tmp, n as usize).map_err(|e| self.report(e))?)
            }
            _ => None,
        };
        Ok(Some(XEnd {
            rc: self.rc,
            ret,
            stop,
        }))
    }

    pub fn parameter_count(&self, name: &str) -> Option<usize> {
        let name = name.to_ascii_uppercase();
        self.module
            .procs
            .iter()
            .filter(|p| p.external)
            .find_map(|p| {
                if p.name == name {
                    Some(p.params.len())
                } else {
                    p.entries.iter().find(|e| e.0 == name).map(|e| e.1.len())
                }
            })
    }

    /// The error of a call from another module: the message and the
    /// abend.
    fn report(&mut self, e: Intr) -> String {
        if let Intr::Fatal(m) = &e {
            let _ = writeln!(
                self.env.msgout,
                "ZEUS PL/I: {m} (line {})",
                CUR_LINE.with(|l| l.get())
            );
        }
        let _ = self.env.msgout.flush();
        format!("{ABEND}U4038")
    }

    /// The return code (PLIRETC).
    pub fn return_code(&self) -> i32 {
        self.rc
    }

    /// Ends a module used through `call_entry`: closes its files.
    pub fn finish(&mut self) {
        self.flush_coverage();
        self.close_all();
        let _ = self.env.stdout.flush();
        let _ = self.env.msgout.flush();
    }

    fn call_builtin(&mut self, b: crate::builtin::Bif, args: &[Expr], act: usize) -> R<()> {
        use crate::builtin::Bif::*;
        match b {
            PliRetC => {
                self.rc = self.eval(&args[0], act)?.as_i64() as i32;
            }
            // PLIDUMP (Programming Guide, Using PLIDUMP): Zeus writes no
            // dump; with the option S the enclave ends, otherwise (C, the
            // default) the routine continues. Ending like STOP has not been
            // compared with the return code of the LE termination.
            PliDump => {
                if let Some(o) = args.first() {
                    let o = match self.eval(o, act)? {
                        Value::Char(b) => zeus_cobol::ebcdic::decode(&b).to_ascii_uppercase(),
                        _ => std::string::String::new(),
                    };
                    if o.chars().any(|c| c == 'S') {
                        return Err(Intr::Stop);
                    }
                }
            }
            PliAttn => self.raise(Cond::Attention, 400, act)?,
            // the code page of the CODEPAGE option and ISO 8859-1 (a
            // character without a place in the other set becomes SUB); the
            // tables of the IBM library have not been compared
            PliAscii | PliEbcdic => {
                let p = self.eval(&args[0], act)?;
                let q = self.eval(&args[1], act)?;
                let n = self.eval(&args[2], act)?.as_i64().max(0) as usize;
                let (Value::Ptr(p), Value::Ptr(q)) = (p, q) else {
                    return err(format!("{b:?} requires pointers"));
                };
                let src = self.read(q, n)?;
                let page = zeus_cobol::codepage::active();
                let out: Vec<u8> = if b == PliAscii {
                    src.iter()
                        .map(|&c| {
                            let ch = page.decode(&[c]).chars().next().unwrap_or('\u{1a}');
                            u8::try_from(u32::from(ch)).unwrap_or(0x1A)
                        })
                        .collect()
                } else {
                    src.iter()
                        .map(|&c| {
                            let e = page.encode(&char::from(c).to_string());
                            if e.len() == 1 { e[0] } else { 0x3F }
                        })
                        .collect()
                };
                self.write(p, &out)?;
            }
            QuickSort | QuickSortX => {
                self.eval(&args[0], act)?;
            }
            PliFill => {
                let p = self.eval(&args[0], act)?;
                let c = self.eval(&args[1], act)?;
                let n = self.eval(&args[2], act)?.as_i64();
                if let (Value::Ptr(p), Value::Char(c)) = (p, c) {
                    let byte = c.first().copied().unwrap_or(SPACE);
                    self.write(p, &vec![byte; n.max(0) as usize])?;
                }
            }
            // PLITRANxy(p, q, n, t): the n bytes at q, in x-byte units,
            // translated through the table at t into y-byte units at p
            // (LRM; the tables hold 256 or 65536 entries of y bytes)
            PliTran11 | PliTran12 | PliTran21 | PliTran22 => {
                let p = self.eval(&args[0], act)?;
                let q = self.eval(&args[1], act)?;
                let n = self.eval(&args[2], act)?.as_i64().max(0) as usize;
                let t = self.eval(&args[3], act)?;
                let (Value::Ptr(p), Value::Ptr(q), Value::Ptr(t)) = (p, q, t) else {
                    return err(format!("{b:?} requires pointers"));
                };
                let (from, to) = match b {
                    PliTran11 => (1, 1),
                    PliTran12 => (1, 2),
                    PliTran21 => (2, 1),
                    _ => (2, 2),
                };
                let entries = if from == 1 { 256 } else { 65536 };
                let table = self.read(t, entries * to)?;
                let src = self.read(q, n)?;
                let mut out = Vec::with_capacity(n / from * to);
                for unit in src.chunks(from) {
                    let k = if from == 1 {
                        unit[0] as usize
                    } else {
                        u16::from_be_bytes([unit[0], *unit.get(1).unwrap_or(&0)]) as usize
                    };
                    out.extend_from_slice(&table[k * to..k * to + to]);
                }
                self.write(p, &out)?;
            }
            PliMove => {
                let d = self.eval(&args[0], act)?;
                let s = self.eval(&args[1], act)?;
                let n = self.eval(&args[2], act)?.as_i64();
                if let (Value::Ptr(d), Value::Ptr(s)) = (d, s) {
                    let b = self.read(s, n.max(0) as usize)?;
                    self.write(d, &b)?;
                }
            }
            _ => return err(format!("CALL {b:?} is not supported")),
        }
        Ok(())
    }

    // ---- conditions ------------------------------------------------------

    /// Raises a condition (not by SIGNAL).
    pub(crate) fn raise(&mut self, c: Cond, code: i32, act: usize) -> R<()> {
        self.signal(c, code, act, false)
    }

    /// Raises a condition: runs the established ON-unit or the implicit
    /// action. Ok: execution resumes.
    pub(crate) fn signal(&mut self, c: Cond, code: i32, act: usize, signalled: bool) -> R<()> {
        let top = self.acts.len().saturating_sub(1).max(act);
        self.search_from(c, code, top, act, signalled)
    }

    fn search_from(
        &mut self,
        c: Cond,
        code: i32,
        from: usize,
        act: usize,
        signalled: bool,
    ) -> R<()> {
        let mut i = from.min(self.acts.len().saturating_sub(1));
        loop {
            if i >= self.acts.len() {
                break;
            }
            let found = self.acts[i]
                .on
                .iter()
                .find(|x| x.0 == c)
                .or_else(|| {
                    self.acts[i]
                        .on
                        .iter()
                        .find(|x| x.0 == Cond::AnyCondition && !matches!(c, Cond::Finish))
                })
                .cloned();
            if let Some((_, unit)) = found {
                match unit {
                    None => break, // SYSTEM
                    Some((block, def)) => {
                        self.run_on_unit(block, def, &c, code, act, i)?;
                        return self.after_unit(c, code, act, signalled);
                    }
                }
            }
            if i <= self.thread_base {
                break;
            }
            i -= 1;
        }
        self.implicit(c, code, act, signalled)
    }

    fn run_on_unit(
        &mut self,
        block: BlockId,
        def: usize,
        c: &Cond,
        code: i32,
        act: usize,
        found_at: usize,
    ) -> R<()> {
        let info = self.cond_info(c, code, act);
        let a = self.activate(block, Some(def), Vec::new(), None)?;
        self.acts[a].cond = Some(info);
        self.acts[a].handling = Some((c.clone(), found_at));
        let body = self.module.blocks[block as usize].body.clone();
        let save = CUR_ENABLED.with(|e| e.get());
        let r = self.run_list(&body, a);
        CUR_ENABLED.with(|e| e.set(save));
        self.deactivate(a);
        r
    }

    fn cond_info(&self, c: &Cond, code: i32, act: usize) -> CondInfo {
        let mut info = CondInfo {
            code,
            ..Default::default()
        };
        if let Cond::EndFile(f)
        | Cond::Key(f)
        | Cond::Record(f)
        | Cond::UndefinedFile(f)
        | Cond::EndPage(f)
        | Cond::Transmit(f)
        | Cond::Name(f) = c
        {
            info.onfile = self.module.files[*f as usize].name.clone();
            info.onkey = self.files[*f as usize].last_key.clone();
        }
        if let Some(x) = PENDING_CONV.with(|p| p.borrow().clone()) {
            info.subcode =
                x.0.iter()
                    .position(|&c| c == x.1)
                    .map_or(0, |i| i as i32 + 1);
            info.onsource = x.0;
            info.onchar = x.1;
        }
        info.subcode2 = SUBCODE2.with(|s| s.replace(0));
        info.onloc = self.proc_name(act);
        info.online = CUR_LINE.with(|l| l.get());
        let extra = ON_EXTRA.with(|e| e.borrow().clone());
        if matches!(c, Cond::Assertion) {
            info.ontext = extra.text;
            info.onactual = extra.actual;
            info.onexpected = extra.expected;
            info.onoperator = extra.operator;
            // no PACKAGE statement: the outermost procedure
            info.onpackage = self
                .module
                .main
                .or_else(|| self.module.procs.first().map(|_| 0))
                .map(|p| self.module.procs[p as usize].name.clone())
                .unwrap_or_default();
        }
        // DATAFIELD: the field of a data-directed GET that raised NAME
        if matches!(c, Cond::Name(_)) {
            info.onsource = extra.datafield.clone();
        }
        if matches!(c, Cond::SubscriptRange) {
            info.onsub = extra.sub;
        }
        if matches!(c, Cond::Area) {
            info.onarea = extra.area;
        }
        info.condid = match c {
            Cond::Assertion => 24,
            Cond::Area => 1,
            Cond::Attention => 2,
            Cond::Condition(_) => 3,
            Cond::Conversion => 4,
            Cond::EndFile(_) => 5,
            Cond::EndPage(_) => 6,
            Cond::Error => 7,
            Cond::Finish => 8,
            Cond::FixedOverflow => 9,
            Cond::InvalidOp => 10,
            Cond::Key(_) => 11,
            Cond::Name(_) => 12,
            Cond::Overflow => 13,
            Cond::Record(_) => 14,
            Cond::Size => 15,
            Cond::Storage => 16,
            Cond::StringRange => 17,
            Cond::StringSize => 18,
            Cond::SubscriptRange => 19,
            Cond::Transmit(_) => 20,
            Cond::UndefinedFile(_) => 21,
            Cond::Underflow => 22,
            Cond::ZeroDivide => 23,
            // the LRM's list of ONCONDID values has none for CONFORMANCE
            Cond::AnyCondition | Cond::Conformance => 0,
        };
        if let Cond::Condition(n) = c {
            info.condname = self
                .module
                .conditions
                .get(*n as usize)
                .cloned()
                .unwrap_or_default();
        }
        info
    }

    fn proc_name(&self, act: usize) -> String {
        let mut a = Some(act);
        while let Some(i) = a {
            if let Some(p) = self.module.blocks[self.acts[i].block as usize].proc {
                return self.module.procs[p as usize].name.clone();
            }
            a = self.acts[i].parent;
        }
        String::new()
    }

    /// What happens after a normal return from an ON-unit.
    fn after_unit(&mut self, c: Cond, code: i32, act: usize, signalled: bool) -> R<()> {
        match c {
            Cond::Error => self.terminate(act),
            // also after SIGNAL (LRM, CONFORMANCE condition: normal return)
            Cond::Conformance => self.raise(Cond::Error, code, act),
            Cond::ZeroDivide
            | Cond::Overflow
            | Cond::SubscriptRange
            | Cond::Storage
            | Cond::InvalidOp
                if !signalled =>
            {
                self.raise(Cond::Error, code, act)
            }
            // 正常な戻りは次の文から続ける (Language Reference, ASSERTION condition)
            Cond::Conversion if !signalled => {
                let repaired = PENDING_CONV.with(|p| {
                    p.borrow().as_ref().is_some_and(|(source, _)| {
                        value::parse_number(&zeus_cobol::ebcdic::decode(source)).is_some()
                    })
                });
                if repaired {
                    Ok(())
                } else {
                    self.raise(Cond::Error, code, act)
                }
            }
            _ => Ok(()),
        }
    }

    /// The implicit action of a condition with no ON-unit.
    fn implicit(&mut self, c: Cond, code: i32, act: usize, signalled: bool) -> R<()> {
        let line = CUR_LINE.with(|l| l.get());
        let msg = |me: &mut Machine, text: String| {
            let _ = writeln!(
                me.env.msgout,
                "ZEUS PL/I: ONCODE={code} {text} (line {line} in {})",
                me.proc_name(act)
            );
            let _ = me.env.msgout.flush();
        };
        match &c {
            Cond::Finish | Cond::AnyCondition => Ok(()),
            Cond::EndPage(f) => {
                if !signalled {
                    self.new_page(*f)?;
                }
                Ok(())
            }
            Cond::Condition(n) => {
                let name = self
                    .module
                    .conditions
                    .get(*n as usize)
                    .cloned()
                    .unwrap_or_default();
                msg(
                    self,
                    format!("The CONDITION condition ({name}) was raised."),
                );
                Ok(())
            }
            Cond::StringRange | Cond::StringSize => {
                msg(self, format!("The {} condition was raised.", c.name()));
                Ok(())
            }
            Cond::Underflow => Ok(()),
            Cond::Error => {
                if code != 9 && code != 3 {
                    // the message was given for the original condition
                } else {
                    msg(
                        self,
                        format!(
                            "The ERROR condition was raised{}.",
                            if code == 3 {
                                " (no WHEN clause matched in a SELECT group)"
                            } else {
                                ""
                            }
                        ),
                    );
                }
                self.terminate(act)
            }
            other => {
                let name = match other {
                    Cond::EndFile(f)
                    | Cond::Key(f)
                    | Cond::Record(f)
                    | Cond::UndefinedFile(f)
                    | Cond::Transmit(f)
                    | Cond::Name(f) => {
                        format!(
                            "{} condition was raised for file {}",
                            other.name(),
                            self.module.files[*f as usize].name
                        )
                    }
                    o => format!("{} condition was raised", o.name()),
                };
                msg(self, format!("The {name}."));
                if matches!(other, Cond::Name(_)) {
                    return Ok(());
                }
                self.raise(Cond::Error, code, act)
            }
        }
    }

    /// ERROR without recovery: FINISH, then the program ends.
    fn terminate(&mut self, act: usize) -> R<()> {
        // FINISH is raised only in the thread that ends the program
        if self.thread_base == 0 {
            let _ = self.raise(Cond::Finish, 4, act);
        }
        Err(Intr::Terminate)
    }

    // ---- running -----------------------------------------------------------

    /// Runs the main procedure.
    pub fn run(&mut self) -> RunEnd {
        let m = self.module.clone();
        let Some(main) = m.main.or(if m.procs.is_empty() { None } else { Some(0) }) else {
            return RunEnd::Abend("U4038".into());
        };
        // static INITIAL values
        self.started = true;
        if let Err(e) = self.static_init() {
            return self.end(Err(e));
        }
        let proc = &m.procs[main as usize];
        // PARM: the first parameter (CHAR VARYING)
        let mut bindings = Vec::new();
        if let Some(&pv) = proc.params.first() {
            let parm = if proc.main && !proc.noexecops {
                // OPTIONS(MAIN) without NOEXECOPS: run-time options end
                // with '/'
                match self.env.parm.find('/') {
                    Some(i) => self.env.parm[i + 1..].to_string(),
                    None => self.env.parm.clone(),
                }
            } else {
                self.env.parm.clone()
            };
            let text = zeus_cobol::ebcdic::encode(&parm);
            let addr = self.heap_alloc(text.len() as u32 + 2);
            let _ = self.write(addr, &(text.len() as u16).to_be_bytes());
            let _ = self.write(addr + 2, &text);
            let len = match m.vars[pv as usize].ty.as_ref().and_then(|t| t.str_len()) {
                Some(Ext::Const(n)) => n,
                _ => text.len() as u32,
            };
            bindings.push(Some(Binding {
                bit: u64::from(addr) * 8,
                dims: Vec::new(),
                len: Some(len.max(text.len() as u32)),
            }));
        }
        let r = (|| -> R<()> {
            let a = self.activate(proc.block, None, bindings, proc.returns.clone())?;
            let body = m.blocks[proc.block as usize].body.clone();
            let r = self.run_list(&body, a);
            let r = match r {
                Ok(()) | Err(Intr::Return(_)) => {
                    let _ = self.raise(Cond::Finish, 4, a);
                    Ok(())
                }
                Err(Intr::Stop) => {
                    let _ = self.raise(Cond::Finish, 4, a);
                    Ok(())
                }
                Err(e) => Err(e),
            };
            self.deactivate(a);
            r
        })();
        self.end(r)
    }

    fn end(&mut self, r: R<()>) -> RunEnd {
        self.close_all();
        if let Some(sys) = &mut self.sys
            && let Err(error) = sys.finish_assembler_io()
        {
            let _ = writeln!(self.env.msgout, "ZEUS PL/I: assembler I/O cleanup: {error}");
            return RunEnd::Abend("U4038".into());
        }
        let _ = self.env.stdout.flush();
        let _ = self.env.msgout.flush();
        match r {
            Ok(()) => RunEnd::Rc(self.rc),
            Err(Intr::Terminate) => RunEnd::Abend("U4038".into()),
            Err(Intr::Stop) => RunEnd::Rc(self.rc),
            Err(Intr::Fatal(m)) => {
                let _ = writeln!(
                    self.env.msgout,
                    "ZEUS PL/I: {m} (line {})",
                    CUR_LINE.with(|l| l.get())
                );
                let _ = self.env.msgout.flush();
                RunEnd::Abend("U4038".into())
            }
            Err(e) => {
                let _ = writeln!(self.env.msgout, "ZEUS PL/I: unexpected {e:?}");
                RunEnd::Abend("U4038".into())
            }
        }
    }

    fn static_init(&mut self) -> R<()> {
        let m = self.module.clone();
        // static INITIAL is evaluated in an activation of the package
        let mark = self.sp;
        let frame = self.stack_alloc(8);
        self.acts.push(Act {
            block: 0,
            parent: None,
            frame,
            params: Vec::new(),
            slots: Vec::new(),
            on: Vec::new(),
            stack_mark: mark,
            le_frame: None,
            varglist: 0,
            index: Vec::new(),
            subject: None,
            cond: None,
            handling: None,
        });
        for init in &m.static_inits {
            if matches!(
                m.vars[m.vars[init.var as usize].root as usize].storage,
                Storage::Static(_)
            ) {
                self.initialize(init, 0)?;
            }
        }
        self.acts.clear();
        self.sp = mark;
        Ok(())
    }

    fn initialize(&mut self, init: &Init, act: usize) -> R<()> {
        self.initialize_at(init, act, None)
    }

    /// Applies INITIAL values to the elements of a variable (a based
    /// variable at `at`).
    fn initialize_at(&mut self, init: &Init, act: usize, at: Option<u32>) -> R<()> {
        let n = self.module.vars[init.var as usize].dims.len();
        let r = Ref {
            var: init.var,
            subs: vec![None; n],
            locator: at.map(|p| {
                Box::new(crate::sema::expr::mk(
                    Ek::Fixed(i128::from(p), 0),
                    Ty::Pointer,
                ))
            }),
        };
        let locs = if let Some(p) = at {
            // locator as a constant pointer
            let saved = r.locator.clone();
            let _ = saved;
            self.elements_at(&r, act, p)?
        } else {
            self.elements(&r, act)?
        };
        let mut values = init.values.iter();
        let mut last = None;
        for loc in locs {
            let v = match values.next() {
                Some(v) => {
                    last = v.clone();
                    v.clone()
                }
                None if init.fill => last.clone(),
                None => break,
            };
            if let Some(e) = v {
                let x = self.eval(&e, act)?;
                self.assign_loc(&loc, x, &e.ty, act)?;
            }
        }
        Ok(())
    }

    fn elements_at(&mut self, r: &Ref, act: usize, p: u32) -> R<Vec<Loc>> {
        let save = PTR_OVERRIDE.with(|x| x.replace(Some(p)));
        let res = self.elements(r, act);
        PTR_OVERRIDE.with(|x| x.set(save));
        res
    }

    // ---- evaluation ------------------------------------------------------

    pub fn eval(&mut self, e: &Expr, act: usize) -> R<Value> {
        Ok(match &*e.k {
            Ek::Fixed(m, q) => match &e.ty {
                Ty::Pointer => Value::Ptr(PTR_OVERRIDE.with(|x| x.get()).unwrap_or(*m as u32)),
                Ty::Fixed { dec, .. } => Value::fixed(*m, *q, *dec),
                _ => Value::fixed(*m, *q, true),
            },
            Ek::Float(f) => Value::Float(*f),
            Ek::Char(b) => Value::Char(b.clone()),
            Ek::Bit(b) => Value::Bit(b.clone()),
            Ek::Null => Value::Ptr(NULL),
            Ek::SysNull => Value::Ptr(0),
            Ek::Load(r) => {
                let loc = self.locate(r, act)?;
                self.load(&loc)?
            }
            Ek::Conv(x) => {
                let v = self.eval(x, act)?;
                self.convert(v, &x.ty, &e.ty, act)?
            }
            Ek::Neg(x) => match self.eval(x, act)? {
                Value::Fixed { m, q, dec } => Value::fixed(-m, q, dec),
                Value::Float(f) => Value::Float(-f),
                Value::Dfp(d) => Value::Dfp(d.neg()),
                Value::Cplx(c) => {
                    let neg = |v: Value| match v {
                        Value::Fixed { m, q, dec } => Value::fixed(-m, q, dec),
                        Value::Float(f) => Value::Float(-f),
                        v => v,
                    };
                    Value::cplx(neg(c.0), neg(c.1))
                }
                v => return err(format!("negation of {v:?}")),
            },
            Ek::Arith(op, a, b) => {
                let x = self.eval(a, act)?;
                let y = self.eval(b, act)?;
                self.arith(*op, x, &a.ty, y, &b.ty, &e.ty, act)?
            }
            Ek::Cmp(op, a, b) => {
                let x = self.eval(a, act)?;
                let y = self.eval(b, act)?;
                let ord = self.compare(&x, &a.ty, &y, &b.ty)?;
                use std::cmp::Ordering::*;
                Value::bit1(match op {
                    CmpOp::Eq => ord == Equal,
                    CmpOp::Ne => ord != Equal,
                    CmpOp::Lt => ord == Less,
                    CmpOp::Le => ord != Greater,
                    CmpOp::Gt => ord == Greater,
                    CmpOp::Ge => ord != Less,
                })
            }
            Ek::Concat(a, b) => {
                let x = self.eval(a, act)?;
                let y = self.eval(b, act)?;
                match (x, y) {
                    (Value::Char(mut p), Value::Char(q)) => {
                        p.extend(q);
                        Value::Char(p)
                    }
                    (Value::Bit(mut p), Value::Bit(q)) => {
                        p.extend(q);
                        Value::Bit(p)
                    }
                    (x, y) => return err(format!("concatenation of {x:?} and {y:?}")),
                }
            }
            Ek::Bits(op, a, b) => {
                // short-circuit for single bits
                let x = self.eval(a, act)?;
                if let Value::Bit(xb) = &x
                    && xb.len() == 1
                    && matches!(b.ty.str_len(), Some(Ext::Const(1)))
                {
                    match op {
                        BitOp::And if !xb[0] => return Ok(Value::bit1(false)),
                        BitOp::Or if xb[0] => return Ok(Value::bit1(true)),
                        _ => {}
                    }
                }
                let y = self.eval(b, act)?;
                let (Value::Bit(mut p), Value::Bit(mut q)) = (x, y) else {
                    return err("bit operation on non-bit values");
                };
                let n = p.len().max(q.len());
                p.resize(n, false);
                q.resize(n, false);
                Value::Bit(
                    p.iter()
                        .zip(&q)
                        .map(|(a, b)| match op {
                            BitOp::And => *a && *b,
                            BitOp::Or => *a || *b,
                            BitOp::Xor => a != b,
                        })
                        .collect(),
                )
            }
            Ek::Not(x) => match self.eval(x, act)? {
                Value::Bit(b) => Value::Bit(b.iter().map(|x| !x).collect()),
                v => return err(format!("¬ of {v:?}")),
            },
            Ek::Call(callee, args) => self
                .call(callee, args, act, Some(&e.ty))?
                .ok_or_else(|| Intr::Fatal("function returned no value".into()))?,
            Ek::Builtin(b, args) => self.builtin(*b, args, &e.ty, act)?,
            Ek::RefBuiltin(b, r, args) => self.ref_builtin(*b, r, args, &e.ty, act)?,
            Ek::Label(l) => {
                let a = self.act_of(act, self.module.labels[*l as usize].block)?;
                Value::Label(*l, a)
            }
            Ek::EntryConst(p) => Value::Entry(*p, act),
            Ek::FileConst(f) => Value::File(*f),
            Ek::OnValue(b) => self.on_value(*b, act),
            Ek::Aggregate(r) => Value::Char(self.aggregate_bytes(r, act)?),
            Ek::ISub(i) => Value::int(
                self.isubs
                    .last()
                    .and_then(|s| s.get(usize::from(*i).saturating_sub(1)))
                    .copied()
                    .unwrap_or(1),
            ),
            Ek::Index(k) => {
                // the innermost activation with indexes (aggregate
                // assignment or repetitive specification)
                let mut a = Some(act);
                let mut v = None;
                while let Some(i) = a {
                    if let Some(x) = self.acts[i].index.get(*k as usize) {
                        v = Some(*x);
                        break;
                    }
                    a = self.acts[i].parent;
                }
                Value::int(v.unwrap_or(1))
            }
            Ek::Subject => {
                let mut a = Some(act);
                let mut v = None;
                while let Some(i) = a {
                    if let Some(x) = &self.acts[i].subject {
                        v = Some(x.clone());
                        break;
                    }
                    a = self.acts[i].parent;
                }
                v.ok_or_else(|| Intr::Fatal("SELECT subject not set".into()))?
            }
        })
    }

    fn on_value(&self, b: crate::builtin::Bif, act: usize) -> Value {
        use crate::builtin::Bif::*;
        // ONUCHAR, ONUSOURCE, ONWCHAR, ONWSOURCE: Zeus converts a UCHAR or
        // WIDECHAR source to arithmetic through CHARACTER, so these are
        // ONCHAR and ONSOURCE as UTF-8 or UTF-16; out of context, a blank
        // or a null string (LRM)
        // ONGSOURCE: the graphic source of a CONVERSION; Zeus converts
        // GRAPHIC to arithmetic through CHARACTER, so it is ONSOURCE as
        // GRAPHIC (out of context, the null string). ONSUBCODE: the index
        // of the offending character (LRM, CONVERSION condition).
        if b == OnGSource {
            let src = match self.on_value(OnSource, act) {
                Value::Char(c) => c,
                _ => Vec::new(),
            };
            return Value::Char(conv::to_wide(&src, true));
        }
        if b == OnSubCode
            && let Some((source, bad)) = PENDING_CONV.with(|p| p.borrow().clone())
        {
            return Value::int(
                source
                    .iter()
                    .position(|&c| c == bad)
                    .map_or(0, |i| i as i64 + 1),
            );
        }
        if matches!(b, OnUchar | OnUsource | OnWchar | OnWsource) {
            let src = match self.on_value(
                if matches!(b, OnUchar | OnWchar) {
                    OnChar
                } else {
                    OnSource
                },
                act,
            ) {
                Value::Char(c) => c,
                _ => Vec::new(),
            };
            let text = zeus_cobol::ebcdic::decode(&src);
            return Value::Char(match b {
                OnUchar | OnUsource => text.into_bytes(),
                _ => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            });
        }
        if let Some((source, bad)) = PENDING_CONV.with(|p| p.borrow().clone()) {
            if b == OnChar {
                return Value::Char(vec![bad]);
            }
            if matches!(b, OnSource | DataField) {
                return Value::Char(source);
            }
        }
        let mut a = Some(act);
        let mut info = None;
        while let Some(i) = a {
            if let Some(c) = &self.acts[i].cond {
                info = Some(c.clone());
                break;
            }
            a = self.acts[i].parent;
        }
        let info = info.unwrap_or_default();
        match b {
            OnCode => Value::int(i64::from(info.code)),
            OnCount => Value::int(0),
            OnChar => Value::Char(vec![if info.onchar == 0 { SPACE } else { info.onchar }]),
            OnSource | DataField => Value::Char(info.onsource),
            OnKey => Value::Char(info.onkey),
            OnFile => Value::Char(zeus_cobol::ebcdic::encode(&info.onfile)),
            OnLoc => Value::Char(zeus_cobol::ebcdic::encode(&info.onloc)),
            OnCondId => Value::int(i64::from(info.condid)),
            OnCondCond => Value::Char(zeus_cobol::ebcdic::encode(&info.condname)),
            OnText => Value::Char(info.ontext),
            OnActual => Value::Char(info.onactual),
            OnExpected => Value::Char(info.onexpected),
            OnOperator => Value::Char(zeus_cobol::ebcdic::encode(&format!(
                "{:2}",
                info.onoperator
            ))),
            OnPackage => Value::Char(zeus_cobol::ebcdic::encode(&info.onpackage)),
            OnSubscript => Value::int(info.onsub.0),
            OnSubCode => Value::int(i64::from(info.subcode)),
            OnSubCode2 => Value::int(i64::from(info.subcode2)),
            // ONOFFSET: Zeus has no machine code; it gives the source line
            // of the statement in the procedure (0 out of context, LRM)
            OnOffset => Value::int(if info.code == 0 {
                0
            } else {
                i64::from(info.online)
            }),
            OnLbound => Value::int(info.onsub.1),
            OnHbound => Value::int(info.onsub.2),
            OnLine => Value::int(i64::from(info.online)),
            OnArea => Value::Char(zeus_cobol::ebcdic::encode(&info.onarea)),
            _ => Value::int(0),
        }
    }
}

/// A target's evaluated location.
#[derive(Debug, Clone)]
pub enum TargetLoc {
    Condition(crate::builtin::Bif),
    Loc(Loc),
    Substr(Loc, i64, Option<i64>),
    Bytes(Ref),
}

/// All index combinations of the bounds, row-major.
fn index_space(bounds: &[(i64, i64)]) -> Vec<Vec<i64>> {
    let mut out = vec![Vec::new()];
    for &(lb, ub) in bounds {
        let mut next = Vec::new();
        for prefix in &out {
            for i in lb..=ub {
                let mut p = prefix.clone();
                p.push(i);
                next.push(p);
            }
        }
        out = next;
    }
    out
}

fn signal_code(c: &Cond) -> i32 {
    match c {
        Cond::Error => 9,
        Cond::Finish => 4,
        Cond::Name(_) => 10,
        Cond::Record(_) => 20,
        Cond::Transmit(_) => 40,
        Cond::Key(_) => 50,
        Cond::EndFile(_) => 70,
        Cond::UndefinedFile(_) => 80,
        Cond::EndPage(_) => 90,
        Cond::Overflow => 300,
        Cond::FixedOverflow => 310,
        Cond::ZeroDivide => 320,
        Cond::Underflow => 330,
        Cond::Size => 340,
        Cond::StringRange => 350,
        Cond::StringSize => 150,
        Cond::Condition(_) => 500,
        Cond::SubscriptRange => 520,
        Cond::Conversion => 600,
        Cond::Storage => 450,
        Cond::Area => 360,
        Cond::Attention => 400,
        Cond::InvalidOp => 290,
        Cond::Conformance => 550,
        Cond::AnyCondition => 0,
        Cond::Assertion => 430,
    }
}

/// The CICS program instances of called procedures: this plus a count
/// of calls (the CICS host numbers PL/I programs from 1 << 30 plus the
/// LINK level).
const CALLED_INSTANCE_BASE: usize = (1 << 30) + (1 << 20);

thread_local! {
    /// Calls of external procedures so far (their CICS instances).
    static CALLED_INSTANCE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CUR_ENABLED: std::cell::Cell<u16> = const { std::cell::Cell::new(cond::DEFAULT) };
    static CUR_LINE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static PTR_OVERRIDE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    /// REFER values while ALLOCATE sizes a new generation.
    static REFER_OVERRIDE: std::cell::RefCell<Option<Vec<i64>>> = const { std::cell::RefCell::new(None) };
    static PENDING_CONV: std::cell::RefCell<Option<(Vec<u8>, u8)>> = const { std::cell::RefCell::new(None) };
}

/// A module's coverage counts: runs of the statements on each line, and
/// the THEN / ELSE outcomes of the IF statements of each line.
#[derive(Default)]
struct PliCov {
    lines: HashMap<(u16, u32), u64>,
    branches: HashMap<(u16, u32), (u64, u64)>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.flush_coverage();
    }
}

impl Machine {
    /// The coverage counts so far go to the process's totals.
    pub fn flush_coverage(&mut self) {
        let Some(cov) = self.cov.take() else {
            return;
        };
        let m = &self.module;
        let mut lines: Vec<_> = m
            .stmt_lines
            .iter()
            .map(|&(f, l)| zeus_cobol::coverage::LineCount {
                file: u32::from(f),
                line: l,
                count: cov.lines.get(&(f, l)).copied().unwrap_or(0),
            })
            .collect();
        lines.sort_by_key(|l| (l.file, l.line));
        let mut branches: Vec<_> = cov
            .branches
            .iter()
            .map(|(&(f, l), &(t, e))| zeus_cobol::coverage::BranchCount {
                file: u32::from(f),
                line: l,
                id: 0,
                taken: t,
                not_taken: e,
            })
            .collect();
        branches.sort_by_key(|b| (b.file, b.line));
        // procedures: entered as often as their first statement ran
        let functions = m
            .procs
            .iter()
            .filter_map(|p| {
                let first = m
                    .blocks
                    .get(p.block as usize)?
                    .body
                    .stmts
                    .iter()
                    .find(|n| !matches!(n.stmt, Stmt::Null))?;
                Some(zeus_cobol::coverage::FnCount {
                    name: p.name.clone(),
                    file: u32::from(first.file),
                    line: first.line,
                    count: cov
                        .lines
                        .get(&(first.file, first.line))
                        .copied()
                        .unwrap_or(0),
                })
            })
            .collect();
        let sources = if m.source_paths.is_empty() {
            m.sources.clone()
        } else {
            m.source_paths.clone()
        };
        zeus_cobol::coverage::add(zeus_cobol::coverage::ProgramCov {
            language: "PL/I".into(),
            name: m.name.clone(),
            sources,
            lines,
            branches,
            functions,
        });
    }
}

/// The 2-byte length prefix of a varying string in its representation.
fn prefix16(l: &[u8], repr: u8) -> u16 {
    if repr & crate::ir::REPR_LITTLE != 0 {
        u16::from_le_bytes([l[0], l[1]])
    } else {
        u16::from_be_bytes([l[0], l[1]])
    }
}

fn prefix16_bytes(n: u16, repr: u8) -> [u8; 2] {
    if repr & crate::ir::REPR_LITTLE != 0 {
        n.to_le_bytes()
    } else {
        n.to_be_bytes()
    }
}
