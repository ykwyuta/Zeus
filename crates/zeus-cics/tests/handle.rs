//! HANDLE ABEND (LABEL, PROGRAM, CANCEL, RESET), PUSH and POP HANDLE, and
//! the abends of conditions that are not handled, across LINK levels.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use zeus_cics::csd::Csd;
use zeus_cics::region::{self, Event, Region, Terminal, aid};
use zeus_cobol::front::FrontOptions;
use zeus_ds::catalog::Catalog;

fn program(loadlib: &Path, name: &str, lines: &str) {
    let mut text = format!(
        "       IDENTIFICATION DIVISION.
       PROGRAM-ID. {name}.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01 WS-CODE PIC X(4).
       01 WS-RESP PIC S9(8) COMP.
       LINKAGE SECTION.
       01 DFHCOMMAREA PIC X(4).
       PROCEDURE DIVISION.
"
    );
    for l in lines.lines() {
        text += &format!("       {l}\n");
    }
    let src = loadlib.join(format!("{name}.cbl"));
    std::fs::write(&src, text).unwrap();
    let module = zeus_cobol::compile_file(&src, &FrontOptions::default()).unwrap();
    zeus_cobol::save_module(&module, &loadlib.join(format!("{name}.zo"))).unwrap();
}

/// Runs transaction MAIN with the given programs: how it ended and what
/// the programs displayed.
fn run(programs: &[(&str, &str)]) -> (Event, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    for (n, l) in programs {
        program(dir.path(), n, l);
    }
    let region = Rc::new(RefCell::new(Region::new(
        Csd::parse(" DEFINE TRANSACTION(MAIN) GROUP(T) PROGRAM(MAINP)\n"),
        Catalog::open(&dir.path().join("catalog")).unwrap(),
        vec![dir.path().to_path_buf()],
        vec![],
    )));
    let term = Rc::new(RefCell::new(Terminal::new("T001")));
    term.borrow_mut().screen.type_at(1, 1, "MAIN").unwrap();
    let e = region::attention(&region, &term, aid::ENTER);
    let shown = region
        .borrow()
        .log
        .iter()
        .filter_map(|l| l.strip_prefix("CEEOUT MAIN ").map(str::to_string))
        .collect();
    (e, shown)
}

const CHILD: &str = "    EXEC CICS LINK PROGRAM('NOWHERE') END-EXEC
    GOBACK.";

#[test]
fn linked_abend_reaches_the_exit_of_the_linker() {
    let (e, shown) = run(&[
        (
            "MAINP",
            "    EXEC CICS HANDLE ABEND LABEL(EXITP) END-EXEC
    EXEC CICS LINK PROGRAM('CHILD') END-EXEC
    DISPLAY 'NOT HERE'
    GOBACK.
EXITP.
    EXEC CICS ASSIGN ABCODE(WS-CODE) END-EXEC
    DISPLAY 'EXIT ' WS-CODE
    EXEC CICS LINK PROGRAM('OTHER') END-EXEC
    EXEC CICS RETURN END-EXEC.",
        ),
        ("CHILD", CHILD),
        (
            "OTHER",
            "    EXEC CICS RETURN TRANSID('NEXT') RESP(WS-RESP) END-EXEC
    DISPLAY 'OTHER ' WS-RESP
    EXEC CICS RETURN END-EXEC.",
        ),
    ]);
    assert!(!matches!(e, Event::Abended { .. }), "{e:?}");
    assert_eq!(shown, ["EXIT AEI0", "OTHER 00000016"]);
}

#[test]
fn abend_program_takes_the_place_of_the_program() {
    let (e, shown) = run(&[
        (
            "MAINP",
            "    MOVE 'AAAA' TO WS-CODE
    EXEC CICS LINK PROGRAM('CHILD') COMMAREA(WS-CODE) END-EXEC
    DISPLAY 'BACK ' WS-CODE
    EXEC CICS RETURN END-EXEC.",
        ),
        (
            "CHILD",
            "    EXEC CICS HANDLE ABEND PROGRAM('ONABEND') END-EXEC
    EXEC CICS ABEND ABCODE('B123') END-EXEC
    DISPLAY 'NOT HERE'.",
        ),
        (
            "ONABEND",
            "    DISPLAY 'GOT ' DFHCOMMAREA
    EXEC CICS ASSIGN ABCODE(DFHCOMMAREA) END-EXEC
    EXEC CICS RETURN END-EXEC.",
        ),
    ]);
    assert!(!matches!(e, Event::Abended { .. }), "{e:?}");
    assert_eq!(shown, ["GOT AAAA", "BACK B123"]);
}

#[test]
fn cancelled_exits_and_the_handle_stack() {
    // CANCEL deactivates, RESET activates again; PUSH hides, POP restores
    let (e, shown) = run(&[(
        "MAINP",
        "    EXEC CICS HANDLE ABEND LABEL(EXITP) END-EXEC
    EXEC CICS HANDLE ABEND CANCEL END-EXEC
    EXEC CICS HANDLE ABEND RESET END-EXEC
    EXEC CICS HANDLE CONDITION PGMIDERR(NOPGM) END-EXEC
    EXEC CICS PUSH HANDLE END-EXEC
    EXEC CICS IGNORE CONDITION PGMIDERR END-EXEC
    EXEC CICS LINK PROGRAM('NOWHERE') END-EXEC
    DISPLAY 'IGNORED'
    EXEC CICS POP HANDLE END-EXEC
    EXEC CICS POP HANDLE RESP(WS-RESP) END-EXEC
    DISPLAY 'POP ' WS-RESP
    EXEC CICS LINK PROGRAM('NOWHERE') END-EXEC
    GOBACK.
NOPGM.
    DISPLAY 'NOPGM'
    EXEC CICS ABEND ABCODE('B001') END-EXEC.
EXITP.
    DISPLAY 'EXIT'
    EXEC CICS HANDLE ABEND RESET END-EXEC
    EXEC CICS ABEND ABCODE('B002') CANCEL END-EXEC.",
    )]);
    assert!(
        matches!(e, Event::Abended { ref code, .. } if code == "B002"),
        "{e:?}"
    );
    assert_eq!(shown, ["IGNORED", "POP 00000016", "NOPGM", "EXIT"]);
}
