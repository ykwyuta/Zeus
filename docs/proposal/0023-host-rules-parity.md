# Proposal 0023: cobol-on-java と揃えたホストの規則

- 状態: **完了 (2026-12)**
- 目的: Zeus と [cobol-on-java](https://github.com/ykwyuta/cobol-on-java) が、z/OS に対して同じ水準の互換性を持つようにする。
- 方針: 片方だけが正しい規則、片方だけが持つ機能を、もう片方に入れる。両方とも違っていれば IBM の公開文書に合わせる。
- **z/OS の実機とは突き合わせていない**。

## Zeus に入れたもの

| 対象 | 内容 |
|---|---|
| COBOL のデータ例外 | 数字でない COMP-3 / DISPLAY を算術に使うと S0C7。MOVE と DISPLAY はデータのまま続く |
| DISPLAY | COMP / COMP-3 は負のときだけ重ね符号。`DISPSIGN(SEP)`。COMP-1 / COMP-2 は `-.9(8)E-99` / `-.9(17)E-99`。LENGTH OF は 9 桁 |
| 浮動小数点 | 固定小数点の受取側へは最下位の桁で丸める |
| 報告書 | レコード長を書かないファイルは、いちばん長い行の幅 |
| IEBCOPY、ICETOOL | 新規 |
| IEBGENER | GENERATE / RECORD (IDENT、FIELD、PZ、ZP) |
| SORT | OUTFIL の振り分け・分割・見出し・合計、SYMNAMES、Mn / EDIT / SIGNS / TO / LENGTH、UFF / SFF / FS、可変長 |
| IDCAMS | IF / ELSE / DO / SET の入れ子 |
| TSO | CALL、ALLOCATE / FREE、LISTDS、LISTCAT、RENAME、DELETE |
| CICS | 処置の無い condition の AEIx / AEYx / AEXx、HANDLE ABEND PROGRAM / CANCEL / RESET、PUSH / POP HANDLE、LINK 先の異常終了が LINK 元の出口へ届くこと、上でない level の RETURN TRANSID の INVREQ |
| SQL | 受取側に入らない数の SQLCODE -304、列のほうが多いときの SQLSTATE 01503 |

共通の規則のテストは `crates/zeus-cobol/tests/host_rules.rs` にあり、cobol-on-java の `DisplayGenerationTest` と同じ原文・同じ期待値を使う。

残っている違いは cobol-on-java の `docs/design/93-zeus-parity.md` の表にまとめた。
