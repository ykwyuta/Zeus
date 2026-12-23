//! Zeus PL/I: a compiler for the Enterprise PL/I for z/OS dialect and an
//! interpreter for the compiled modules.
//!
//! The source (margins, `%INCLUDE`) is tokenised ([`lexer`]), parsed
//! ([`parser`]) and translated ([`sema`]) into a typed program ([`ir`])
//! in which every conversion follows the language's rules (RULES(IBM),
//! LIMITS(FIXEDDEC(15) FIXEDBIN(31))). The interpreter ([`vm`]) keeps
//! data in z/OS representations: EBCDIC characters, packed decimal,
//! big-endian binary and hexadecimal floating point.

pub mod ast;
pub mod builtin;
pub mod ir;
pub mod lexer;
pub mod link;
pub mod parser;
pub mod picture;
pub mod preproc;
pub mod sema;
pub mod types;
pub mod vm;

use std::path::{Path, PathBuf};

/// Compiler options.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Directories searched for %INCLUDE members.
    pub include_dirs: Vec<PathBuf>,
    /// MARGINS(m,n); default (2,72).
    pub margins: Option<(usize, usize)>,
}

/// The result of a compilation.
pub struct Compiled {
    pub module: Option<ir::Module>,
    /// Messages in listing form.
    pub messages: Vec<String>,
}

/// Magic prefix of a serialised PL/I module.
const MAGIC: &str = "{\"zeus_pli\":";

fn messages(diags: &[lexer::Diag], files: &[String]) -> Vec<String> {
    diags
        .iter()
        .map(|d| {
            let file = files
                .get(d.pos.file as usize)
                .map(String::as_str)
                .unwrap_or("?");
            let code = match d.severity {
                'S' => "IBM1000I S",
                'E' => "IBM1000I E",
                'W' => "IBM1000I W",
                _ => "IBM1000I I",
            };
            let _ = code;
            format!("{file}:{}: {}: {}", d.pos.line, d.severity, d.message)
        })
        .collect()
}

/// Compiles a source file. Returns the return code (0, 4 with warnings,
/// 12 or 16 on errors) and the result.
pub fn compile_file(path: &Path, opts: &Options) -> (i32, Compiled) {
    let dirs = {
        let mut d = opts.include_dirs.clone();
        if let Some(p) = path.parent() {
            d.push(p.to_path_buf());
        }
        d
    };
    let process = match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|t| lexer::process_lines(&t, &dirs))
    {
        Ok(p) => p,
        Err(m) => {
            let d = lexer::Diag::error(
                lexer::Pos {
                    file: 0,
                    line: 1,
                    col: 0,
                },
                m,
            );
            return (
                12,
                Compiled {
                    module: None,
                    messages: messages(&[d], &[path.display().to_string()]),
                },
            );
        }
    };
    if let Some(d) = linedir_check(path, &process) {
        return (
            12,
            Compiled {
                module: None,
                messages: messages(&[d], &[path.display().to_string()]),
            },
        );
    }
    let lo = lexer::LexOptions {
        margins: opts.margins.unwrap_or((2, 72)),
        include_dirs: {
            let mut d = opts.include_dirs.clone();
            if let Some(p) = path.parent() {
                d.push(p.to_path_buf());
            }
            d
        },
    };
    let mut files = lexer::Files::default();
    let toks = match lexer::tokenize(path, &lo, &mut files) {
        Ok(t) => t,
        Err(d) => {
            return (
                16,
                Compiled {
                    module: None,
                    messages: messages(&[d], &files.names),
                },
            );
        }
    };
    let (toks, pp_diags) = match preproc::preprocess(toks, &lo, &mut files) {
        Ok(t) => t,
        Err(d) => {
            return (
                16,
                Compiled {
                    module: None,
                    messages: messages(&[d], &files.names),
                },
            );
        }
    };
    let cics = toks.windows(2).any(|w| {
        matches!(&w[0].tok, lexer::Tok::Ident(e) if e == "EXEC")
            && matches!(&w[1].tok, lexer::Tok::Ident(c) if c == "CICS")
    });
    let mut stmts = match parser::Parser::new(toks).program() {
        Ok(s) => s,
        Err(d) => {
            let mut all = pp_diags;
            all.push(d);
            return (
                12,
                Compiled {
                    module: None,
                    messages: messages(&all, &files.names),
                },
            );
        }
    };
    if cics {
        add_eib(&mut stmts);
    }
    // *PROCESS / %PROCESS の行 (ソースの先頭と %PROCINC の先) から読む
    // 翻訳オプション
    let assert_condition = process.iter().any(|l| l.contains("ASSERT(CONDITION)"));
    // CODEPAGE(n): Zeus が変換できる CCSID のときだけ従う。--ccsid と
    // ZEUS_CCSID の指定はこれより強い
    let ccsid = process
        .iter()
        .filter_map(|l| {
            let at = l.find("CODEPAGE(")? + 9;
            l[at..].split(')').next()?.trim().parse::<u32>().ok()
        })
        .find(|c| zeus_cobol::codepage::get(*c).is_some())
        .filter(|_| !zeus_cobol::codepage::overridden())
        .unwrap_or_else(|| zeus_cobol::codepage::active().ccsid);
    // FLOAT(DFP): FLOAT DECIMAL is IEEE decimal floating point
    let dfp = process.iter().any(|l| {
        let l: std::string::String = l.chars().filter(|c| !c.is_whitespace()).collect();
        l.contains("FLOAT(DFP)") || l.contains("FLOAT(DFP,")
    });
    sema::DFP.with(|d| d.set(dfp));
    let (module, sema_diags) =
        sema::compile_with(&stmts, ccsid, files.names.clone(), assert_condition);
    sema::DFP.with(|d| d.set(false));
    let mut diags = pp_diags;
    diags.extend(sema_diags);
    let msgs = messages(&diags, &files.names);
    let rc = if module.is_none() || diags.iter().any(|d| d.severity == 'S' || d.severity == 'E') {
        12
    } else if diags.iter().any(|d| d.severity == 'W') {
        4
    } else {
        0
    };
    (
        rc,
        Compiled {
            module: if rc >= 12 { None } else { module },
            messages: msgs,
        },
    )
}

/// The EXEC interface block of a CICS program: `DFHEIPTR` addresses it
/// (set when the task starts); the layout is that of the COBOL DFHEIBLK.
const DFHEIBLK: &str = "DCL DFHEIPTR POINTER STATIC; \
DCL 1 DFHEIBLK BASED(DFHEIPTR) UNALIGNED, 2 EIBTIME FIXED DEC(7), \
2 EIBDATE FIXED DEC(7), 2 EIBTRNID CHAR(4), 2 EIBTASKN FIXED DEC(7), \
2 EIBTRMID CHAR(4), 2 DFHEIGDI FIXED BIN(15), 2 EIBCPOSN FIXED BIN(15), \
2 EIBCALEN FIXED BIN(15), 2 EIBAID CHAR(1), 2 EIBFN CHAR(2), \
2 EIBRCODE CHAR(6), 2 EIBDS CHAR(8), 2 EIBREQID CHAR(8), 2 EIBRSRCE CHAR(8), \
2 EIBSYNC CHAR(1), 2 EIBFREE CHAR(1), 2 EIBRECV CHAR(1), 2 EIBFIL01 CHAR(1), \
2 EIBATT CHAR(1), 2 EIBEOC CHAR(1), 2 EIBFMH CHAR(1), 2 EIBCOMPL CHAR(1), \
2 EIBSIG CHAR(1), 2 EIBCONF CHAR(1), 2 EIBERR CHAR(1), 2 EIBERRCD CHAR(4), \
2 EIBSYNRB CHAR(1), 2 EIBNODAT CHAR(1), 2 EIBRESP FIXED BIN(31), \
2 EIBRESP2 FIXED BIN(31), 2 EIBRLDBK CHAR(1);";

/// Declares the EXEC interface block in the first external procedure.
fn add_eib(stmts: &mut [ast::Stmt]) {
    let Some(p) = stmts.iter_mut().find_map(|s| match &mut s.kind {
        ast::StmtKind::Procedure(p) => Some(p),
        _ => None,
    }) else {
        return;
    };
    let pos = p.pos;
    let Ok(mut toks) = lexer::tokenize_raw(DFHEIBLK, pos) else {
        return;
    };
    toks.push(lexer::Token {
        tok: lexer::Tok::Eof,
        pos,
    });
    if let Ok(dcls) = parser::Parser::new(toks).program() {
        p.body.splice(0..0, dcls);
    }
}

/// The serialised form of a module.
pub fn module_bytes(m: &ir::Module) -> std::io::Result<Vec<u8>> {
    let body = serde_json::to_vec(m).map_err(std::io::Error::other)?;
    let mut out = MAGIC.as_bytes().to_vec();
    out.extend(body);
    out.push(b'}');
    Ok(out)
}

pub fn save_module(m: &ir::Module, path: &Path) -> std::io::Result<()> {
    std::fs::write(path, module_bytes(m)?)
}

/// Whether the bytes are a serialised PL/I module.
pub fn is_module(data: &[u8]) -> bool {
    data.starts_with(MAGIC.as_bytes())
}

pub fn load_module_bytes(data: &[u8]) -> std::io::Result<ir::Module> {
    use serde::Deserialize;
    if !is_module(data) {
        return Err(std::io::Error::other("not a PL/I module"));
    }
    let body = &data[MAGIC.len()..data.len() - 1];
    let mut de = serde_json::Deserializer::from_slice(body);
    de.disable_recursion_limit();
    ir::Module::deserialize(&mut de).map_err(std::io::Error::other)
}

pub fn load_module(path: &Path) -> std::io::Result<ir::Module> {
    load_module_bytes(&std::fs::read(path)?)
}

/// Runs a module.
pub fn run(module: ir::Module, env: vm::RunEnv) -> vm::RunEnd {
    zeus_cobol::codepage::set_default(module.ccsid);
    let mut m = vm::Machine::new(module, env);
    m.run()
}

/// Runs a module as the main program of the run unit `sys` (a COBOL
/// machine: its storage, COBOL programs and EXEC interface); gives the
/// run unit back.
pub fn run_in(
    module: ir::Module,
    env: vm::RunEnv,
    sys: zeus_cobol::vm::Machine,
) -> (vm::RunEnd, zeus_cobol::vm::Machine) {
    zeus_cobol::codepage::set_default(module.ccsid);
    let mut m = vm::Machine::with_storage(module, env, sys);
    let end = m.run();
    (end, m.detach())
}

/// %LINE and the LINEDIR option (LRM, %LINE directive: "invalid unless the
/// LINEDIR compiler option is in effect"; Programming Guide, LINEDIR: "the
/// compiler will reject all %INCLUDE statements"). The line mapping itself
/// is not kept: Zeus's messages give the lines of the file.
fn linedir_check(path: &Path, process: &[String]) -> Option<lexer::Diag> {
    let text = std::fs::read_to_string(path).ok()?;
    let linedir = process.iter().any(|l| {
        l.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "LINEDIR")
    });
    for (n, line) in text.lines().enumerate() {
        let pos = lexer::Pos {
            file: 0,
            line: n as u32 + 1,
            col: 0,
        };
        let u = line.to_ascii_uppercase();
        if u.starts_with("%LINE") && !linedir {
            return Some(lexer::Diag::error(
                pos,
                "%LINE is invalid unless the LINEDIR option is in effect",
            ));
        }
        if linedir
            && !u.starts_with("*PROCESS")
            && !u.starts_with("%PROCESS")
            && lexer::procinc_name(&u).is_none()
        {
            let words: Vec<&str> = u.split(|c: char| c == ';' || c.is_whitespace()).collect();
            if words.iter().any(|w| matches!(*w, "%INCLUDE" | "%XINCLUDE")) {
                return Some(lexer::Diag::error(
                    pos,
                    "%INCLUDE is rejected under the LINEDIR option",
                ));
            }
        }
    }
    None
}
