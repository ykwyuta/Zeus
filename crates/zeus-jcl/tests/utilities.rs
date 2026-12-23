//! The sort and copy utilities through the JCL engine.

use zeus_cobol::ebcdic;
use zeus_ds::catalog::{Catalog, Entry, EntryKind, Recfm, WriteMode};
use zeus_jcl::job::{Env, Outcome, run_job};

struct Site {
    _dir: tempfile::TempDir,
    env: Env,
}

impl Site {
    fn new() -> Site {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Catalog::open(&dir.path().join("catalog")).unwrap();
        let env = Env {
            catalog,
            spool: dir.path().join("spool"),
            proclibs: Vec::new(),
            loadlibs: Vec::new(),
        };
        Site { _dir: dir, env }
    }

    fn define(&mut self, name: &str, recfm: Recfm, lrecl: u32, recs: &[&str]) {
        let kind = EntryKind::Sequential { recfm, lrecl };
        let name = name.to_string();
        self.env
            .catalog
            .define(Entry {
                name: name.clone(),
                kind,
            })
            .unwrap();
        let recs: Vec<Vec<u8>> = recs.iter().map(|r| ebcdic::encode(r)).collect();
        self.env
            .catalog
            .write_records(&name, &recs, WriteMode::Replace)
            .unwrap();
    }

    fn library(&mut self, name: &str, members: &[(&str, &str)]) {
        self.env
            .catalog
            .define(Entry {
                name: name.into(),
                kind: EntryKind::Partitioned {
                    recfm: Recfm::Fb,
                    lrecl: 80,
                },
            })
            .unwrap();
        let path = self.env.catalog.path(name);
        std::fs::create_dir_all(&path).unwrap();
        for (m, text) in members {
            std::fs::write(path.join(m), text).unwrap();
        }
    }

    fn run(&mut self, jcl: &str) -> Vec<Outcome> {
        let mut log = Vec::new();
        run_job(&mut self.env, jcl, &mut log)
            .unwrap()
            .into_iter()
            .map(|r| r.outcome)
            .collect()
    }

    /// What the last job printed.
    fn printed(&self) -> String {
        fn walk(d: &std::path::Path, out: &mut String) {
            for e in std::fs::read_dir(d).unwrap().filter_map(Result::ok) {
                if e.path().is_dir() {
                    walk(&e.path(), out);
                } else if let Ok(t) = std::fs::read_to_string(e.path()) {
                    out.push_str(&t);
                }
            }
        }
        let mut out = String::new();
        walk(&self.env.spool, &mut out);
        out
    }

    fn text(&self, name: &str) -> Vec<String> {
        self.env
            .catalog
            .read_records(name)
            .unwrap()
            .iter()
            .map(|r| ebcdic::decode(r))
            .collect()
    }
}

#[test]
fn outfil_report_and_split() {
    let mut s = Site::new();
    s.define("A.IN", Recfm::Fb, 6, &["B00020", "A00010", "B00005"]);
    let r = s.run(
        "\
//J JOB
//S EXEC PGM=SORT
//SYSOUT DD SYSOUT=*
//SORTIN DD DSN=A.IN,DISP=SHR
//SORTOUT DD DSN=A.OUT,DISP=(NEW,CATLG)
//RPT DD DSN=A.RPT,DISP=(NEW,CATLG)
//SORTOF1 DD DSN=A.B,DISP=(NEW,CATLG)
//SYSIN DD *
  SORT FIELDS=(1,1,CH,A)
  SUM FIELDS=(2,5,ZD)
  OUTFIL FILES=1,INCLUDE=(1,1,CH,EQ,C'B')
  OUTFIL FNAMES=RPT,REMOVECC,HEADER1=('LIST'),
    BUILD=(1,1,X,2,5,ZD,M12),
    TRAILER1=('SUM',TOTAL=(2,5,ZD,M11,LENGTH=5))
/*
",
    );
    assert_eq!(r, [Outcome::Rc(0)], "{}", s.printed());
    assert_eq!(s.text("A.OUT"), ["A00010", "B00025"]);
    assert_eq!(s.text("A.B"), ["B00025"]);
    assert_eq!(
        s.text("A.RPT"),
        ["LIST     ", "A      10", "B      25", "SUM00035 "]
    );
}

#[test]
fn variable_records_count_their_rdw() {
    let mut s = Site::new();
    s.define("V.IN", Recfm::Vb, 84, &["2BBBB", "1A", "3CC"]);
    let r = s.run(
        "\
//J JOB
//S EXEC PGM=SORT
//SYSOUT DD SYSOUT=*
//SORTIN DD DSN=V.IN,DISP=SHR
//SORTOUT DD DSN=V.OUT,DISP=(NEW,CATLG)
//SYSIN DD *
  SORT FIELDS=(5,1,CH,A)
  OMIT COND=(5,1,CH,EQ,C'3')
  OUTREC FIELDS=(1,4,C'<',5)
/*
",
    );
    assert_eq!(r, [Outcome::Rc(0)]);
    assert_eq!(s.text("V.OUT"), ["<1A", "<2BBBB"]);
}

#[test]
fn icetool_operators_and_return_codes() {
    let mut s = Site::new();
    s.define("A.IN", Recfm::Fb, 4, &["A001", "B002", "A003"]);
    let job = |tool: &str, dd: &str| {
        format!(
            "\
//J JOB
//S EXEC PGM=ICETOOL
//TOOLMSG DD SYSOUT=*
//DFSMSG DD SYSOUT=*
//IN DD DSN=A.IN,DISP=SHR
{dd}//TOOLIN DD *
{tool}/*
//CTL1CNTL DD *
  INCLUDE COND=(1,1,CH,EQ,C'A')
/*
"
        )
    };
    let r = s.run(&job(
        "COPY FROM(IN) TO(OUT) USING(CTL1)\nSELECT FROM(IN) TO(FST) DISCARD(RST) -\n  ON(1,1,CH) FIRST\n",
        "//OUT DD DSN=A.OUT,DISP=(NEW,CATLG)\n//FST DD DSN=A.FST,DISP=(NEW,CATLG)\n//RST DD DSN=A.RST,DISP=(NEW,CATLG)\n",
    ));
    assert_eq!(r, [Outcome::Rc(0)]);
    assert_eq!(s.text("A.OUT"), ["A001", "A003"]);
    assert_eq!(s.text("A.FST"), ["A001", "B002"]);
    assert_eq!(s.text("A.RST"), ["A003"]);
    // COUNT sets the return code when the criterion is met
    for (tool, rc) in [
        ("COUNT FROM(IN) EMPTY\n", 0),
        ("COUNT FROM(IN) NOTEMPTY\n", 12),
        ("COUNT FROM(IN) HIGHER(2) RC4\n", 4),
        ("VERIFY FROM(IN) ON(2,3,ZD)\n", 0),
        ("VERIFY FROM(IN) ON(1,2,PD)\n", 12),
        ("VERIFY FROM(IN) ON(3,1,PD) LIMIT(1)\n", 12),
        ("VERIFY FROM(IN) ON(2,3,ZD) NOSIGN\n", 0),
    ] {
        assert_eq!(s.run(&job(tool, "")), [Outcome::Rc(rc)], "{tool}");
    }
}

#[test]
fn iebcopy_selects_renames_and_replaces() {
    let mut s = Site::new();
    s.library("L.IN", &[("A", "a"), ("B", "b"), ("C", "c")]);
    s.library("L.OUT", &[("A", "old"), ("B", "old")]);
    let r = s.run(
        "\
//J JOB
//S EXEC PGM=IEBCOPY
//SYSPRINT DD SYSOUT=*
//I1 DD DSN=L.IN,DISP=SHR
//O1 DD DSN=L.OUT,DISP=SHR
//SYSIN DD *
  COPY OUTDD=O1,INDD=I1
  SELECT MEMBER=(A,(B,,R),(C,D))
/*
",
    );
    assert_eq!(r, [Outcome::Rc(4)]);
    let member = |m: &str| std::fs::read_to_string(s.env.catalog.path("L.OUT").join(m)).unwrap();
    assert_eq!([member("A"), member("B"), member("D")], ["old", "b", "c"]);
}

#[test]
fn iebgener_edits_records() {
    let mut s = Site::new();
    s.define("A.IN", Recfm::Fb, 4, &["AB12"]);
    let r = s.run(
        "\
//J JOB
//S EXEC PGM=IEBGENER
//SYSPRINT DD SYSOUT=*
//SYSUT1 DD DSN=A.IN,DISP=SHR
//SYSUT2 DD DSN=A.OUT,DISP=(NEW,CATLG)
//SYSIN DD *
  GENERATE MAXFLDS=2,MAXLITS=1
  RECORD FIELD=(2,3,,1),FIELD=(1,'-',,3)
/*
",
    );
    assert_eq!(r, [Outcome::Rc(0)]);
    assert_eq!(s.text("A.OUT"), ["12-"]);
}

#[test]
fn idcams_modal_commands_and_keyed_repro() {
    let mut s = Site::new();
    s.define("A.ONE", Recfm::Fb, 2, &["C1", "A1"]);
    s.define("A.TWO", Recfm::Fb, 2, &["B2", "C2"]);
    let job = |control: &str| {
        format!(
            "\
//J JOB
//S EXEC PGM=IDCAMS
//SYSPRINT DD SYSOUT=*
//SYSIN DD *
{control}/*
"
        )
    };
    for (control, rc) in [
        (
            "  DELETE A.NONE\n  IF LASTCC = 8 THEN -\n    SET MAXCC = 0\n",
            0,
        ),
        (
            "  DELETE A.NONE
  IF MAXCC LE 4 THEN DO
    SET MAXCC = 12
  END
  ELSE DO
    IF LASTCC GT 4 THEN SET MAXCC = 2
    ELSE SET MAXCC = 16
    SET LASTCC = 0
  END
  IF LASTCC EQ 0 THEN SET MAXCC = 4
",
            4,
        ),
        (
            "  DEF CL (NAME(A.K) KEYS(1 0) RECSZ(2 2))
  REPRO IDS(A.ONE) ODS(A.K)
  REPRO INDATASET(A.TWO) OUTDATASET(A.K)
",
            8,
        ),
    ] {
        assert_eq!(s.run(&job(control)), [Outcome::Rc(rc)], "{control}");
    }
    assert_eq!(s.text("A.K"), ["A1", "B2", "C1"]);
    let r = s.run(&job("  REPRO IDS(A.TWO) ODS(A.K) REPLACE\n"));
    assert_eq!(r, [Outcome::Rc(0)]);
    assert_eq!(s.text("A.K"), ["A1", "B2", "C2"]);
}

#[test]
fn a_generation_data_group_needs_force_while_it_has_generations() {
    let mut s = Site::new();
    s.define("A.IN", Recfm::Fb, 2, &["A1"]);
    let r = s.run(
        "\
//J JOB
//S1 EXEC PGM=IDCAMS
//SYSPRINT DD SYSOUT=*
//SYSIN DD *
  DEFINE GDG (NAME(A.G) LIMIT(2) SCRATCH EMPTY)
/*
//S2 EXEC PGM=ICEGENER
//SYSPRINT DD SYSOUT=*
//SYSUT1 DD DSN=A.IN,DISP=SHR
//SYSUT2 DD DSN=A.G(+1),DISP=(,CATLG)
//S3 EXEC PGM=IDCAMS
//SYSPRINT DD SYSOUT=*
//SYSIN DD *
  DELETE A.G GDG
  DEFINE GDG (NAME(A.H))
/*
//S4 EXEC PGM=IDCAMS
//SYSPRINT DD SYSOUT=*
//SYSIN DD *
  DELETE A.G GDG FORCE
/*
",
    );
    let rc: Vec<Outcome> = [0, 0, 12, 0].map(Outcome::Rc).to_vec();
    assert_eq!(r, rc, "{}", s.printed());
    assert!(s.env.catalog.get("A.G.G0001V00").is_none());
}

#[test]
fn tso_allocates_lists_renames_and_deletes() {
    let mut s = Site::new();
    s.define("A.IN", Recfm::Fb, 2, &["A1"]);
    let r = s.run(
        "\
//J JOB
//S1 EXEC PGM=IEFBR14
//L DD DSN=A.LIB,DISP=(NEW,CATLG),SPACE=(TRK,(1,1,5)),
//  DCB=(RECFM=FB,LRECL=80)
//S2 EXEC PGM=IEBGENER
//SYSPRINT DD SYSOUT=*
//SYSUT1 DD DSN=A.IN,DISP=SHR
//SYSUT2 DD DSN=A.LIB(M1),DISP=SHR
//S3 EXEC PGM=IKJEFT01
//SYSTSPRT DD SYSOUT=*
//SYSTSIN DD *
  ALLOCATE DATASET('A.NEW') FILE(OUT) NEW CATALOG -
    RECFM(F B) LRECL(10)
  FREE FILE(OUT)
  RENAME 'A.LIB(M1)' (M2)
  LISTDS 'A.LIB' MEMBERS
  RENAME 'A.IN' 'A.OLD'
/*
//S4 EXEC PGM=IKJEFT01
//SYSTSPRT DD SYSOUT=*
//SYSTSIN DD *
  DELETE 'A.LIB'
  LISTCAT ENTRIES('A.LIB')
/*
//S5 EXEC PGM=IKJEFT01
//SYSTSPRT DD SYSOUT=*
//SYSTSIN DD *
  FREE FILE(NONE)
/*
",
    );
    let rc: Vec<Outcome> = [0, 0, 0, 4, 12].map(Outcome::Rc).to_vec();
    assert_eq!(r, rc, "{}", s.printed());
    assert!(s.printed().contains("--MEMBERS--\n  M2"));
    assert_eq!(s.text("A.OLD"), ["A1"]);
    assert!(s.env.catalog.get("A.NEW").is_some());
}
