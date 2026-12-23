//! Tokenizer for COBOL source text.

use super::source::Pos;
use crate::diag::{Diag, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    /// A COBOL word (upper-cased): reserved word or user-defined name.
    Word(String),
    /// Numeric literal as written, e.g. `-12.5` or `007`.
    Num(String),
    /// Alphanumeric literal (characters as written, quotes removed).
    Str(String),
    /// Hexadecimal literal `X"..."` (bytes as written).
    Hex(Vec<u8>),
    /// National literal `N"..."` (NSYMBOL(NATIONAL)) or `NX"..."`:
    /// UTF-16 big-endian.
    National(Vec<u8>),
    /// UTF-8 literal U"..." / UX"..." (UTF-8 bytes).
    Utf8(Vec<u8>),
    /// PICTURE character-string.
    Pic(String),
    /// An embedded `EXEC <kind> ... END-EXEC` block: the kind (`CICS`,
    /// `SQL`, `DLI`) and the source characters between it and END-EXEC.
    Exec(String, Vec<(char, Pos)>),
    /// `== ... ==` pseudo-text.
    Pseudo(Vec<Token>),
    /// Parser directive; None restores DLL/DYNAM compiler defaults.
    CallInterface(Option<crate::zir::CallInterface>),
    /// `-word` written without a separator after a literal, `)` or `:`
    /// (`'X'-KEY`, `:TAG:-KEY`): joins the word that COPY REPLACING or
    /// REPLACE puts in place of that text; see [`join_suffixes`].
    Suffix(String),
    Period,
    LParen,
    RParen,
    Colon,
    Plus,
    Minus,
    Star,
    Slash,
    Power,
    Eq,
    Lt,
    Gt,
    Le,
    Ge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub tok: Tok,
    pub pos: Pos,
}

impl Token {
    pub fn is_word(&self, w: &str) -> bool {
        matches!(&self.tok, Tok::Word(x) if x == w)
    }

    pub fn word(&self) -> Option<&str> {
        match &self.tok {
            Tok::Word(w) => Some(w),
            _ => None,
        }
    }

    /// Text used for pseudo-text comparison and diagnostics.
    pub fn text(&self) -> String {
        match &self.tok {
            Tok::Word(w) | Tok::Num(w) | Tok::Pic(w) | Tok::Suffix(w) => w.clone(),
            Tok::Str(s) => format!("\"{s}\""),
            Tok::Hex(b) => format!(
                "X\"{}\"",
                b.iter().map(|x| format!("{x:02X}")).collect::<String>()
            ),
            Tok::National(b) => format!(
                "NX\"{}\"",
                b.iter().map(|x| format!("{x:02X}")).collect::<String>()
            ),
            Tok::Utf8(b) => format!(
                "UX\"{}\"",
                b.iter().map(|x| format!("{x:02X}")).collect::<String>()
            ),
            Tok::Pseudo(_) => "==...==".to_string(),
            Tok::Exec(k, _) => format!("EXEC {k}"),
            Tok::CallInterface(mode) => match mode {
                Some(crate::zir::CallInterface::Dynamic) => ">>CALLINTERFACE DYNAMIC",
                Some(crate::zir::CallInterface::Static) => ">>CALLINTERFACE STATIC",
                Some(crate::zir::CallInterface::Dll) => ">>CALLINTERFACE DLL",
                None => ">>CALLINTERFACE",
            }
            .into(),
            Tok::Period => ".".into(),
            Tok::LParen => "(".into(),
            Tok::RParen => ")".into(),
            Tok::Colon => ":".into(),
            Tok::Plus => "+".into(),
            Tok::Minus => "-".into(),
            Tok::Star => "*".into(),
            Tok::Slash => "/".into(),
            Tok::Power => "**".into(),
            Tok::Eq => "=".into(),
            Tok::Lt => "<".into(),
            Tok::Gt => ">".into(),
            Tok::Le => "<=".into(),
            Tok::Ge => ">=".into(),
        }
    }
}

/// Resolves [`Tok::Suffix`] once COPY and REPLACE are done: a suffix after a
/// word (the replacement of the literal, `)` or `:` it followed) extends
/// that word; any other suffix is the `-` and word as written.
pub fn join_suffixes(tokens: Vec<Token>) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    for t in tokens {
        let Tok::Suffix(suffix) = &t.tok else {
            out.push(t);
            continue;
        };
        if let Some(Token {
            tok: Tok::Word(w), ..
        }) = out.last_mut()
        {
            w.push_str(suffix);
            continue;
        }
        out.push(Token {
            tok: Tok::Minus,
            pos: t.pos,
        });
        out.push(Token {
            tok: Tok::Word(suffix[1..].to_string()),
            pos: t.pos,
        });
    }
    out
}

struct Lexer<'a> {
    s: &'a [(char, Pos)],
    i: usize,
    out: Vec<Token>,
    decimal_comma: bool,
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || is_dbcs_word_char(c)
}

/// A character of a DBCS user-defined word (Japanese data names and
/// paragraph names): any letter outside ASCII, such as kanji, kana and
/// full-width letters and digits.
fn is_dbcs_word_char(c: char) -> bool {
    !c.is_ascii() && c.is_alphanumeric()
}

fn is_space(c: char) -> bool {
    c == ' ' || c == '\n'
}

impl Lexer<'_> {
    fn peek(&self, k: usize) -> Option<char> {
        self.s.get(self.i + k).map(|(c, _)| *c)
    }

    fn pos(&self) -> Pos {
        self.s
            .get(self.i)
            .or(self.s.last())
            .map(|(_, p)| *p)
            .unwrap_or_default()
    }

    fn at_separator_end(&self, k: usize) -> bool {
        self.peek(k).is_none_or(is_space)
    }

    /// Whether the previous token allows a picture string to follow.
    fn expects_picture(&self) -> bool {
        let n = self.out.len();
        let is = |k: usize, w: &str| n >= k && self.out[n - k].is_word(w);
        is(1, "PIC") || is(1, "PICTURE") || (is(1, "IS") && (is(2, "PIC") || is(2, "PICTURE")))
    }

    /// Whether a sign here starts a numeric literal (unary sign attached to
    /// the number): previous character blank or `(`, next a digit.
    fn signed_number_start(&self) -> bool {
        let prev = if self.i == 0 {
            ' '
        } else {
            self.s[self.i - 1].0
        };
        let next = self.peek(1);
        let next2 = self.peek(2);
        (is_space(prev) || prev == '(' || prev == '=')
            && (next.is_some_and(|c| c.is_ascii_digit())
                || (next == Some(self.point()) && next2.is_some_and(|c| c.is_ascii_digit())))
    }

    fn point(&self) -> char {
        if self.decimal_comma { ',' } else { '.' }
    }

    fn push(&mut self, tok: Tok, pos: Pos) {
        self.out.push(Token { tok, pos });
    }

    /// A `-` directly after the closing quote of a literal, a `)` or a `:`,
    /// followed by a word.
    fn suffix_start(&self) -> bool {
        self.i > 0
            && matches!(self.s[self.i - 1].0, '\'' | '"' | ')' | ':')
            && matches!(
                self.out.last().map(|t| &t.tok),
                Some(Tok::Str(_) | Tok::RParen | Tok::Colon)
            )
            && self.peek(1).is_some_and(|c| c.is_ascii_alphabetic())
    }

    fn literal(&mut self, quote: char) -> Result<String> {
        let pos = self.pos();
        self.i += 1;
        let mut s = String::new();
        loop {
            match self.peek(0) {
                None | Some('\n') => {
                    return Err(Diag::error(pos, "unterminated literal"));
                }
                Some(c) if c == quote => {
                    if self.peek(1) == Some(quote) {
                        s.push(quote);
                        self.i += 2;
                    } else {
                        self.i += 1;
                        return Ok(s);
                    }
                }
                Some(c) => {
                    s.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn number(&mut self) -> String {
        let mut s = String::new();
        if let Some(c @ ('+' | '-')) = self.peek(0) {
            s.push(c);
            self.i += 1;
        }
        let point = self.point();
        while let Some(c) = self.peek(0) {
            if c.is_ascii_digit() {
                s.push(c);
                self.i += 1;
            } else if c == point
                && self
                    .peek(1)
                    .is_some_and(|d| d.is_ascii_digit() || matches!(d, 'E' | 'e'))
            {
                s.push('.');
                self.i += 1;
            } else {
                break;
            }
        }
        if matches!(self.peek(0), Some('E' | 'e')) {
            s.push('E');
            self.i += 1;
            if let Some(c @ ('+' | '-')) = self.peek(0) {
                s.push(c);
                self.i += 1;
            }
            while let Some(c) = self.peek(0).filter(char::is_ascii_digit) {
                s.push(c);
                self.i += 1;
            }
        }
        s
    }

    fn picture(&mut self) {
        let pos = self.pos();
        let mut s = String::new();
        while let Some(c) = self.peek(0) {
            if is_space(c) {
                break;
            }
            // A period, comma or semicolon followed by a blank ends the
            // picture string.
            if matches!(c, '.' | ',' | ';') && self.at_separator_end(1) {
                break;
            }
            // end of pseudo-text
            if c == '=' && self.peek(1) == Some('=') {
                break;
            }
            s.push(c.to_ascii_uppercase());
            self.i += 1;
        }
        self.push(Tok::Pic(s), pos);
    }

    fn run(&mut self) -> Result<()> {
        while let Some(c) = self.peek(0) {
            let pos = self.pos();
            if is_space(c) {
                self.i += 1;
                continue;
            }
            if c == '>' && self.peek(1) == Some('>') {
                self.call_interface()?;
                continue;
            }
            if (c == ',' || c == ';') && self.at_separator_end(1) {
                self.i += 1;
                continue;
            }
            let is_word_is = matches!(self.peek(0), Some('I' | 'i'))
                && matches!(self.peek(1), Some('S' | 's'))
                && self.at_separator_end(2);
            if self.expects_picture() && !is_word_is {
                self.picture();
                continue;
            }
            match c {
                '"' | '\'' => {
                    let s = self.literal(c)?;
                    self.push(Tok::Str(s), pos);
                }
                // national hexadecimal literal NX"..." (UTF-16 code units)
                'N' | 'n'
                    if matches!(self.peek(1), Some('X' | 'x'))
                        && matches!(self.peek(2), Some('"' | '\'')) =>
                {
                    self.i += 2;
                    let q = self.peek(0).unwrap();
                    let s = self.literal(q)?;
                    let bytes = parse_hex(&s).filter(|b| b.len() % 2 == 0).ok_or_else(|| {
                        Diag::error(
                            pos,
                            format!("invalid national hexadecimal literal NX\"{s}\""),
                        )
                    })?;
                    self.push(Tok::National(bytes), pos);
                }
                // UTF-8 literal in hexadecimal notation UX"..."
                'U' | 'u'
                    if matches!(self.peek(1), Some('X' | 'x'))
                        && matches!(self.peek(2), Some('"' | '\'')) =>
                {
                    self.i += 2;
                    let q = self.peek(0).unwrap();
                    let s = self.literal(q)?;
                    // "validated to ensure that it contains a legal sequence
                    // of UTF-8 bytes" (LRM, UTF-8 literals)
                    let bytes = parse_hex(&s)
                        .filter(|b| !b.is_empty() && b.len() <= 160)
                        .filter(|b| std::str::from_utf8(b).is_ok())
                        .ok_or_else(|| {
                            Diag::error(pos, format!("invalid UTF-8 hexadecimal literal UX\"{s}\""))
                        })?;
                    self.push(Tok::Utf8(bytes), pos);
                }
                // basic UTF-8 literal U"..."
                'U' | 'u' if matches!(self.peek(1), Some('"' | '\'')) => {
                    self.i += 1;
                    let q = self.peek(0).unwrap();
                    let s = self.literal(q)?;
                    let bytes = utf8_literal(&s).map_err(|e| Diag::error(pos, e))?;
                    self.push(Tok::Utf8(bytes), pos);
                }
                // N"...": national (UTF-16) or, with NSYMBOL(DBCS), DBCS;
                // G"...": DBCS (double-byte characters of the code page)
                'G' | 'g' | 'N' | 'n' if matches!(self.peek(1), Some('"' | '\'')) => {
                    let national = matches!(c, 'N' | 'n') && !super::nsymbol_dbcs();
                    self.i += 1;
                    let q = self.peek(0).unwrap();
                    let s = self.literal(q)?;
                    if national {
                        let bytes = s.encode_utf16().flat_map(u16::to_be_bytes).collect();
                        self.push(Tok::National(bytes), pos);
                    } else {
                        let bytes = crate::codepage::active().encode_dbcs(&s);
                        self.push(Tok::Hex(bytes), pos);
                    }
                }
                'X' | 'x' if matches!(self.peek(1), Some('"' | '\'')) => {
                    self.i += 1;
                    let q = self.peek(0).unwrap();
                    let s = self.literal(q)?;
                    let bytes = parse_hex(&s).ok_or_else(|| {
                        Diag::error(pos, format!("invalid hexadecimal literal X\"{s}\""))
                    })?;
                    self.push(Tok::Hex(bytes), pos);
                }
                '.' if self.at_separator_end(1) => {
                    self.i += 1;
                    self.push(Tok::Period, pos);
                }
                '=' if self.peek(1) == Some('=') => {
                    self.i += 2;
                    let start = self.out.len();
                    loop {
                        // Skip blanks to find the closing delimiter.
                        while self.peek(0).is_some_and(is_space) {
                            self.i += 1;
                        }
                        match self.peek(0) {
                            None => return Err(Diag::error(pos, "unterminated pseudo-text")),
                            Some('=') if self.peek(1) == Some('=') => {
                                self.i += 2;
                                break;
                            }
                            Some('>')
                                if self.peek(1) == Some('>')
                                    && matches!(
                                        self.word_at(self.i + 2).0.as_str(),
                                        "CALLINT" | "CALLINTERFACE"
                                    ) =>
                            {
                                return Err(Diag::error(
                                    self.pos(),
                                    "CALLINTERFACE cannot occur within pseudo-text",
                                ));
                            }
                            _ => {
                                let is_word_is = matches!(self.peek(0), Some('I' | 'i'))
                                    && matches!(self.peek(1), Some('S' | 's'))
                                    && self.at_separator_end(2);
                                if self.expects_picture() && !is_word_is {
                                    self.picture();
                                } else {
                                    self.one()?;
                                }
                            }
                        }
                    }
                    let inner = self.out.split_off(start);
                    self.push(Tok::Pseudo(inner), pos);
                }
                _ => self.one()?,
            }
        }
        Ok(())
    }

    /// Word at `i` (upper-cased) and the index after it.
    fn word_at(&self, mut i: usize) -> (String, usize) {
        let mut w = String::new();
        while let Some((c, _)) = self.s.get(i) {
            if !is_word_char(*c) {
                break;
            }
            w.push(c.to_ascii_uppercase());
            i += 1;
        }
        (w, i)
    }

    /// `EXEC CICS|SQL|DLI ... END-EXEC` at the current position: one
    /// [`Tok::Exec`] holding the raw text (literals kept intact).
    fn exec_block(&mut self) -> Result<Option<()>> {
        let pos = self.pos();
        let (w, mut j) = self.word_at(self.i);
        if w != "EXEC" && w != "EXECUTE" {
            return Ok(None);
        }
        while self.s.get(j).is_some_and(|(c, _)| is_space(*c)) {
            j += 1;
        }
        let (kind, k) = self.word_at(j);
        if !matches!(kind.as_str(), "CICS" | "SQL" | "DLI" | "SQLIMS") {
            return Ok(None);
        }
        let start = k;
        let mut i = k;
        let mut quote: Option<char> = None;
        loop {
            let Some((c, _)) = self.s.get(i) else {
                return Err(Diag::error(pos, "END-EXEC expected"));
            };
            match quote {
                Some(q) if *c == q => quote = None,
                Some(_) => {}
                None if *c == '\'' || *c == '"' => quote = Some(*c),
                None if matches!(kind.as_str(), "SQL" | "SQLIMS")
                    && *c == '-'
                    && self.s.get(i + 1).is_some_and(|(c, _)| *c == '-') =>
                {
                    while self.s.get(i).is_some_and(|(c, _)| *c != '\n') {
                        i += 1;
                    }
                    continue;
                }
                None if c.is_ascii_alphabetic() && (i == 0 || !is_word_char(self.s[i - 1].0)) => {
                    let (w, e) = self.word_at(i);
                    if w == "END-EXEC" {
                        let text = self.s[start..i].to_vec();
                        self.i = e;
                        self.push(Tok::Exec(kind, text), pos);
                        return Ok(Some(()));
                    }
                    i = e;
                    continue;
                }
                None => {}
            }
            i += 1;
        }
    }

    /// Read the whole physical directive line into a protected token.
    fn call_interface(&mut self) -> Result<()> {
        let pos = self.pos();
        if self.s[..self.i]
            .iter()
            .rev()
            .take_while(|(_, p)| *p == pos)
            .any(|(c, _)| !c.is_whitespace())
        {
            return Err(Diag::error(
                pos,
                "CALLINTERFACE must occupy its own source line",
            ));
        }
        let start = self.i;
        while self.s.get(self.i).is_some_and(|(_, p)| *p == pos) {
            self.i += 1;
        }
        let text: String = self.s[start..self.i].iter().map(|(c, _)| *c).collect();
        let words: Vec<_> = text
            .split_whitespace()
            .map(str::to_ascii_uppercase)
            .collect();
        if !matches!(
            words.first().map(String::as_str),
            Some(">>CALLINTERFACE" | ">>CALLINT")
        ) {
            return Err(Diag::error(pos, "unknown compiler directive"));
        }
        let mode = match words.get(1).map(String::as_str) {
            None => None,
            Some("STATIC") if words.len() == 2 => Some(crate::zir::CallInterface::Static),
            Some("DYNAMIC") if words.len() == 2 => Some(crate::zir::CallInterface::Dynamic),
            Some("DLL") if words.len() == 2 => Some(crate::zir::CallInterface::Dll),
            _ => return Err(Diag::error(pos, "invalid CALLINTERFACE suboptions")),
        };
        self.push(Tok::CallInterface(mode), pos);
        Ok(())
    }

    /// Lexes one ordinary token at the current position.
    fn one(&mut self) -> Result<()> {
        let pos = self.pos();
        let c = self.peek(0).unwrap();
        let point = self.point();
        if c == '"' || c == '\'' {
            let s = self.literal(c)?;
            self.push(Tok::Str(s), pos);
            return Ok(());
        }
        if c == '-' && self.suffix_start() {
            self.i += 1;
            let start = self.i;
            while self.peek(0).is_some_and(is_word_char) {
                self.i += 1;
            }
            let word: String = self.s[start..self.i]
                .iter()
                .map(|(c, _)| c.to_ascii_uppercase())
                .collect();
            self.push(Tok::Suffix(format!("-{word}")), pos);
            return Ok(());
        }
        if (c == '+' || c == '-') && self.signed_number_start() {
            let n = self.number();
            self.push(Tok::Num(n), pos);
            return Ok(());
        }
        if c == point && self.peek(1).is_some_and(|d| d.is_ascii_digit()) {
            let n = self.number();
            self.push(Tok::Num(n), pos);
            return Ok(());
        }
        if c.is_ascii_alphanumeric() || is_dbcs_word_char(c) {
            if let Some(()) = self.exec_block()? {
                return Ok(());
            }
            let start = self.i;
            while self.peek(0).is_some_and(is_word_char) {
                self.i += 1;
            }
            let word: String = self.s[start..self.i]
                .iter()
                .map(|(c, _)| c.to_ascii_uppercase())
                .collect();
            if word.chars().all(|c| c.is_ascii_digit()) {
                // Possibly a decimal number like 12.5
                self.i = start;
                let n = self.number();
                self.push(Tok::Num(n), pos);
            } else {
                self.push(Tok::Word(word), pos);
            }
            return Ok(());
        }
        self.i += 1;
        let tok = match c {
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            ':' => Tok::Colon,
            '+' => Tok::Plus,
            '-' => Tok::Minus,
            '/' => Tok::Slash,
            '*' if self.peek(0) == Some('*') => {
                self.i += 1;
                Tok::Power
            }
            '*' => Tok::Star,
            '=' => Tok::Eq,
            '<' if self.peek(0) == Some('=') => {
                self.i += 1;
                Tok::Le
            }
            '>' if self.peek(0) == Some('=') => {
                self.i += 1;
                Tok::Ge
            }
            '<' => Tok::Lt,
            '>' => Tok::Gt,
            '.' => Tok::Period,
            ',' | ';' => return Ok(()),
            other => {
                return Err(Diag::error(pos, format!("unexpected character {other:?}")));
            }
        };
        self.push(tok, pos);
        Ok(())
    }
}

fn parse_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

pub fn lex(stream: &[(char, Pos)], decimal_comma: bool) -> Result<Vec<Token>> {
    let mut lx = Lexer {
        s: stream,
        i: 0,
        out: Vec::new(),
        decimal_comma,
    };
    lx.run()?;
    Ok(lx.out)
}

/// Content of a basic UTF-8 literal: the source characters as UTF-8, with
/// the Unicode escapes \uhhhh and \U00hhhhhh replaced and a backslash
/// before an escape taken literally (LRM, basic UTF-8 literals). At most
/// 160 bytes are kept, truncated on a character boundary.
fn utf8_literal(s: &str) -> std::result::Result<Vec<u8>, String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\'
            && chars.get(i + 1) == Some(&'\\')
            && matches!(chars.get(i + 2), Some('u' | 'U'))
        {
            out.push('\\');
            i += 2;
            continue;
        }
        let width = match (c, chars.get(i + 1)) {
            ('\\', Some('u')) => 4,
            ('\\', Some('U')) => 8,
            _ => 0,
        };
        if width > 0 {
            let digits: String = chars.iter().skip(i + 2).take(width).collect();
            let code = (digits.len() == width && digits.chars().all(|d| d.is_ascii_hexdigit()))
                .then(|| u32::from_str_radix(&digits, 16).ok())
                .flatten()
                .filter(|_| width == 4 || digits.starts_with("00"));
            let ch = code.and_then(char::from_u32).ok_or_else(|| {
                format!(
                    "invalid Unicode escape sequence in UTF-8 literal: \\{}{digits}",
                    chars[i + 1]
                )
            })?;
            out.push(ch);
            i += 2 + width;
            continue;
        }
        out.push(c);
        i += 1;
    }
    if out.is_empty() {
        return Err("a UTF-8 literal must contain at least one character".into());
    }
    let mut bytes = out.into_bytes();
    if bytes.len() > 160 {
        let mut end = 160;
        while end > 0 && (bytes[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        bytes.truncate(end);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Tok> {
        let stream: Vec<(char, Pos)> = s.chars().map(|c| (c, Pos::default())).collect();
        lex(&stream, false)
            .unwrap()
            .into_iter()
            .map(|t| t.tok)
            .collect()
    }

    fn w(s: &str) -> Tok {
        Tok::Word(s.into())
    }

    #[test]
    fn utf8_literals() {
        // LRM example: u'caf\u00E9' represents 'café'
        assert_eq!(toks("u'caf\\u00E9'"), [Tok::Utf8("café".into())]);
        assert_eq!(
            toks("U'\\U0001F600'"),
            [Tok::Utf8(vec![0xF0, 0x9F, 0x98, 0x80])]
        );
        // an escaped backslash keeps the sequence as text
        assert_eq!(toks("U'\\\\u00E9'"), [Tok::Utf8("\\u00E9".into())]);
        assert_eq!(toks("UX'C3A9'"), [Tok::Utf8(vec![0xC3, 0xA9])]);
        // surrogate code points and ill-formed UTF-8 are refused
        let stream: Vec<(char, Pos)> = "U'\\uD800'".chars().map(|c| (c, Pos::default())).collect();
        assert!(lex(&stream, false).is_err());
        let stream: Vec<(char, Pos)> = "UX'C3'".chars().map(|c| (c, Pos::default())).collect();
        assert!(lex(&stream, false).is_err());
    }

    #[test]
    fn words_numbers_period() {
        assert_eq!(
            toks("move -1.5 to a-b. 100-x"),
            [
                w("MOVE"),
                Tok::Num("-1.5".into()),
                w("TO"),
                w("A-B"),
                Tok::Period,
                w("100-X")
            ]
        );
        assert_eq!(
            toks("VALUE .5."),
            [w("VALUE"), Tok::Num(".5".into()), Tok::Period]
        );
        assert_eq!(toks("A - 1"), [w("A"), Tok::Minus, Tok::Num("1".into())]);
        assert_eq!(
            toks("(-1)"),
            [Tok::LParen, Tok::Num("-1".into()), Tok::RParen]
        );
    }

    #[test]
    fn pictures() {
        assert_eq!(
            toks("PIC S9(3)V99. PICTURE IS $**,**9.99CR."),
            [
                w("PIC"),
                Tok::Pic("S9(3)V99".into()),
                Tok::Period,
                w("PICTURE"),
                w("IS"),
                Tok::Pic("$**,**9.99CR".into()),
                Tok::Period
            ]
        );
    }

    #[test]
    fn literals() {
        assert_eq!(
            toks("\"A\"\"B\" 'C' X\"C1F0\""),
            [
                Tok::Str("A\"B".into()),
                Tok::Str("C".into()),
                Tok::Hex(vec![0xC1, 0xF0])
            ]
        );
    }

    #[test]
    fn operators_and_pseudo_text() {
        assert_eq!(
            toks("A ** 2 >= B <= C"),
            [
                w("A"),
                Tok::Power,
                Tok::Num("2".into()),
                Tok::Ge,
                w("B"),
                Tok::Le,
                w("C")
            ]
        );
        let t = toks("REPLACING ==X Y== BY ====");
        assert_eq!(t.len(), 4);
        match &t[1] {
            Tok::Pseudo(inner) => assert_eq!(inner.len(), 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(t[3], Tok::Pseudo(vec![]));
    }

    #[test]
    fn comma_separators() {
        assert_eq!(toks("A, B; C"), [w("A"), w("B"), w("C")]);
    }
}
