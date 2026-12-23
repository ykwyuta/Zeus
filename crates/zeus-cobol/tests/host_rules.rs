//! Rules of the z/OS compiler and its run time that the same programs check
//! in cobol-on-java too: signs and floating-point values in DISPLAY, the
//! data exception, and moves of data that is not a number.

use std::{cell::RefCell, io::Write, rc::Rc};
use zeus_cobol::{front::FrontOptions, vm::Machine, zir::Module};

#[derive(Clone, Default)]
struct Capture(Rc<RefCell<Vec<u8>>>);
impl Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn compile(src: &str) -> Result<Module, zeus_cobol::diag::Diag> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("C.cbl");
    assert!(src.lines().all(|l| l.chars().count() <= 65));
    std::fs::write(
        &path,
        src.lines()
            .map(|l| format!("       {l}\n"))
            .collect::<String>(),
    )
    .unwrap();
    zeus_cobol::compile_file(&path, &FrontOptions::default())
}
fn run_module(module: Module) -> String {
    let mut vm = Machine::new(vec![]);
    let out = Capture::default();
    vm.set_stdout(Box::new(out.clone()));
    let ended = vm.run_main(module);
    let mut text = String::from_utf8(out.0.borrow().clone()).unwrap();
    if let Err(e) = ended {
        text.push_str(&format!("{e:?}"));
    }
    text
}
fn run(cbl: &str, entries: &str, statements: &str) -> String {
    let source = format!(
        "{cbl}ID DIVISION.\nPROGRAM-ID. T.\nDATA DIVISION.\nWORKING-STORAGE SECTION.\n{entries}\nPROCEDURE DIVISION.\n{statements}\nSTOP RUN."
    );
    run_module(compile(&source).unwrap())
}

const SIGNED: &str = "01 Z PIC S9(3) VALUE 34.
01 P PIC S9(3) COMP-3 VALUE 34.
01 N PIC S9(3) COMP VALUE -34.
01 W PIC S9(4) COMP-5 VALUE 12.
01 L PIC S9(3) SIGN LEADING VALUE -34.";

#[test]
fn display_shows_the_sign_of_computational_items_only_when_negative() {
    assert_eq!(
        run(
            "",
            SIGNED,
            "DISPLAY Z DISPLAY P DISPLAY N\nDISPLAY W DISPLAY L"
        ),
        "03D\n034\n03M\n00012\n}34\n"
    );
    assert_eq!(
        run(
            "CBL DISPSIGN(SEP)\n",
            SIGNED,
            "DISPLAY Z DISPLAY P DISPLAY N DISPLAY L"
        ),
        "+034\n+034\n-034\n-034\n"
    );
}

#[test]
fn display_of_lengths_and_floating_point_items() {
    assert_eq!(
        run(
            "",
            "01 T PIC X(5).\n01 A COMP-1 VALUE 1.5E2.\n01 B COMP-2 VALUE -3.25.",
            "DISPLAY LENGTH OF T DISPLAY FUNCTION LENGTH(T)\nDISPLAY A DISPLAY B"
        ),
        "000000005\n000000005\n .15000000E 03\n-.32500000000000000E 01\n"
    );
}

#[test]
fn floating_point_results_round_into_fixed_point_receivers() {
    assert_eq!(
        run(
            "",
            "01 A COMP-1 VALUE 1.23.\n01 F PIC 9V99.\n01 G PIC 9V9(3).",
            "MOVE A TO F COMPUTE G = A / 7\nDISPLAY F ' ' G"
        ),
        "123 0176\n"
    );
}

#[test]
fn arithmetic_on_spaces_is_a_data_exception_but_moves_and_displays_go_on() {
    let entries = "01 X PIC X(3) VALUE SPACES.
01 P REDEFINES X PIC S9(5) COMP-3.
01 C PIC X(5).
01 R PIC S9(5).";
    assert_eq!(
        run("", entries, "MOVE P TO C DISPLAY C DISPLAY P"),
        "40404\n40404\n"
    );
    let text = run("", entries, "DISPLAY 'A' ADD 1 TO P DISPLAY 'B'");
    assert!(text.starts_with("A\n") && text.contains("S0C7"), "{text}");
}
