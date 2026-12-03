//! nlohmann::json's parser (3.11, `sax_parse` in strict mode, no comments), for the error it
//! reports on text that isn't JSON: spanner_pg's jsonb input reports `exception::what()`
//! verbatim, position and all. A port of the lexer and the SAX loop, without building values.

/// nlohmann's `what()` for `s`, e.g. `[json.exception.parse_error.101] parse error at line 1,
/// column 1: syntax error while parsing value - invalid literal; last read: 'a'`. `None` when
/// nlohmann parses it.
pub fn parse_error(s: &str) -> Option<String> {
    let mut p = Parser {
        lx: Lexer::new(s.as_bytes()),
        last: Token::Uninitialized,
    };
    p.next();
    p.document().err()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token {
    Uninitialized,
    LiteralTrue,
    LiteralFalse,
    LiteralNull,
    String,
    Number,
    BeginArray,
    BeginObject,
    EndArray,
    EndObject,
    NameSeparator,
    ValueSeparator,
    ParseError,
    EndOfInput,
    LiteralOrValue,
}

impl Token {
    fn name(self) -> &'static str {
        match self {
            Token::Uninitialized => "<uninitialized>",
            Token::LiteralTrue => "true literal",
            Token::LiteralFalse => "false literal",
            Token::LiteralNull => "null literal",
            Token::String => "string literal",
            Token::Number => "number literal",
            Token::BeginArray => "'['",
            Token::BeginObject => "'{'",
            Token::EndArray => "']'",
            Token::EndObject => "'}'",
            Token::NameSeparator => "':'",
            Token::ValueSeparator => "','",
            Token::ParseError => "<parse error>",
            Token::EndOfInput => "end of input",
            Token::LiteralOrValue => "'[', '{', or a literal",
        }
    }
}

/// The C0 control characters' names, as nlohmann's string errors spell them.
const CONTROL_NAMES: [&str; 32] = [
    "NUL", "SOH", "STX", "ETX", "EOT", "ENQ", "ACK", "BEL", "BS", "HT", "LF", "VT", "FF", "CR",
    "SO", "SI", "DLE", "DC1", "DC2", "DC3", "DC4", "NAK", "SYN", "ETB", "CAN", "EM", "SUB", "ESC",
    "FS", "GS", "RS", "US",
];

struct Lexer<'a> {
    input: &'a [u8],
    next: usize,
    /// The last character read; `None` at the end of the input.
    current: Option<u8>,
    next_unget: bool,
    chars_read_total: usize,
    chars_read_current_line: usize,
    lines_read: usize,
    /// What was read since the last string or number began (nlohmann's `token_string`).
    token_string: Vec<u8>,
    error_message: String,
}

impl<'a> Lexer<'a> {
    fn new(input: &'a [u8]) -> Lexer<'a> {
        Lexer {
            input,
            next: 0,
            current: None,
            next_unget: false,
            chars_read_total: 0,
            chars_read_current_line: 0,
            lines_read: 0,
            token_string: Vec::new(),
            error_message: String::new(),
        }
    }

    fn get(&mut self) -> Option<u8> {
        self.chars_read_total += 1;
        self.chars_read_current_line += 1;
        if self.next_unget {
            self.next_unget = false;
        } else {
            self.current = self.input.get(self.next).copied();
            if self.current.is_some() {
                self.next += 1;
            }
        }
        if let Some(c) = self.current {
            self.token_string.push(c);
        }
        if self.current == Some(b'\n') {
            self.lines_read += 1;
            self.chars_read_current_line = 0;
        }
        self.current
    }

    fn unget(&mut self) {
        self.next_unget = true;
        self.chars_read_total -= 1;
        if self.chars_read_current_line == 0 {
            self.lines_read = self.lines_read.saturating_sub(1);
        } else {
            self.chars_read_current_line -= 1;
        }
        if self.current.is_some() {
            self.token_string.pop();
        }
    }

    fn reset(&mut self) {
        self.token_string.clear();
        self.token_string.extend(self.current);
    }

    fn fail(&mut self, message: &str) -> Token {
        self.error_message = message.to_string();
        Token::ParseError
    }

    fn scan(&mut self) -> Token {
        if self.chars_read_total == 0 && !self.skip_bom() {
            return self.fail("invalid BOM; must be 0xEF 0xBB 0xBF if given");
        }
        loop {
            self.get();
            if !matches!(self.current, Some(b' ' | b'\t' | b'\n' | b'\r')) {
                break;
            }
        }
        match self.current {
            Some(b'[') => Token::BeginArray,
            Some(b']') => Token::EndArray,
            Some(b'{') => Token::BeginObject,
            Some(b'}') => Token::EndObject,
            Some(b':') => Token::NameSeparator,
            Some(b',') => Token::ValueSeparator,
            Some(b't') => self.literal(b"true", Token::LiteralTrue),
            Some(b'f') => self.literal(b"false", Token::LiteralFalse),
            Some(b'n') => self.literal(b"null", Token::LiteralNull),
            Some(b'"') => self.string(),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(0) | None => Token::EndOfInput,
            Some(_) => self.fail("invalid literal"),
        }
    }

    fn skip_bom(&mut self) -> bool {
        if self.get() == Some(0xEF) {
            return self.get() == Some(0xBB) && self.get() == Some(0xBF);
        }
        self.unget();
        true
    }

    fn literal(&mut self, text: &[u8], token: Token) -> Token {
        for &want in &text[1..] {
            if self.get() != Some(want) {
                return self.fail("invalid literal");
            }
        }
        token
    }

    fn string(&mut self) -> Token {
        self.reset();
        loop {
            match self.get() {
                None => return self.fail("invalid string: missing closing quote"),
                Some(b'"') => return Token::String,
                Some(b'\\') => match self.get() {
                    Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                    Some(b'u') => {
                        if let Err(m) = self.unicode_escape() {
                            return self.fail(m);
                        }
                    }
                    _ => return self.fail("invalid string: forbidden character after backslash"),
                },
                Some(c @ 0..=0x1F) => {
                    let alt = match c {
                        0x08 => " or \\b",
                        0x09 => " or \\t",
                        0x0A => " or \\n",
                        0x0C => " or \\f",
                        0x0D => " or \\r",
                        _ => "",
                    };
                    let name = CONTROL_NAMES[usize::from(c)];
                    return self.fail(&format!(
                        "invalid string: control character U+{c:04X} ({name}) must be escaped to \
                         \\u{c:04X}{alt}"
                    ));
                }
                Some(0x20..=0x7F) => {}
                Some(c) => {
                    let ranges: &[(u8, u8)] = match c {
                        0xC2..=0xDF => &[(0x80, 0xBF)],
                        0xE0 => &[(0xA0, 0xBF), (0x80, 0xBF)],
                        0xE1..=0xEC | 0xEE | 0xEF => &[(0x80, 0xBF), (0x80, 0xBF)],
                        0xED => &[(0x80, 0x9F), (0x80, 0xBF)],
                        0xF0 => &[(0x90, 0xBF), (0x80, 0xBF), (0x80, 0xBF)],
                        0xF1..=0xF3 => &[(0x80, 0xBF), (0x80, 0xBF), (0x80, 0xBF)],
                        0xF4 => &[(0x80, 0x8F), (0x80, 0xBF), (0x80, 0xBF)],
                        _ => return self.fail("invalid string: ill-formed UTF-8 byte"),
                    };
                    for &(lo, hi) in ranges {
                        if !self.get().is_some_and(|b| (lo..=hi).contains(&b)) {
                            return self.fail("invalid string: ill-formed UTF-8 byte");
                        }
                    }
                }
            }
        }
    }

    /// After `\u`: four hex digits, and a low surrogate's after a high one.
    fn unicode_escape(&mut self) -> Result<(), &'static str> {
        const HEX: &str = "invalid string: '\\u' must be followed by 4 hex digits";
        const NO_LOW: &str =
            "invalid string: surrogate U+D800..U+DBFF must be followed by U+DC00..U+DFFF";
        let first = self.codepoint().ok_or(HEX)?;
        if (0xD800..=0xDBFF).contains(&first) {
            if self.get() == Some(b'\\') && self.get() == Some(b'u') {
                let second = self.codepoint().ok_or(HEX)?;
                if !(0xDC00..=0xDFFF).contains(&second) {
                    return Err(NO_LOW);
                }
            } else {
                return Err(NO_LOW);
            }
        } else if (0xDC00..=0xDFFF).contains(&first) {
            return Err("invalid string: surrogate U+DC00..U+DFFF must follow U+D800..U+DBFF");
        }
        Ok(())
    }

    fn codepoint(&mut self) -> Option<u32> {
        let mut cp = 0;
        for _ in 0..4 {
            let d = char::from(self.get()?).to_digit(16)?;
            cp = cp * 16 + d;
        }
        Some(cp)
    }

    fn number(&mut self) -> Token {
        #[derive(Clone, Copy)]
        enum At {
            Minus,
            Zero,
            Any1,
            Decimal1,
            Decimal2,
            Exponent,
            Sign,
            Any2,
        }
        self.reset();
        let mut at = match self.current {
            Some(b'-') => At::Minus,
            Some(b'0') => At::Zero,
            _ => At::Any1,
        };
        loop {
            let c = self.get();
            let digit = c.is_some_and(|c| c.is_ascii_digit());
            at = match (at, c) {
                (At::Minus, Some(b'0')) => At::Zero,
                (At::Minus, _) if digit => At::Any1,
                (At::Minus, _) => return self.fail("invalid number; expected digit after '-'"),
                (At::Zero | At::Any1, Some(b'.')) => At::Decimal1,
                (At::Zero | At::Any1 | At::Decimal2, Some(b'e' | b'E')) => At::Exponent,
                (At::Any1, _) if digit => At::Any1,
                (At::Decimal1 | At::Decimal2, _) if digit => At::Decimal2,
                (At::Decimal1, _) => return self.fail("invalid number; expected digit after '.'"),
                (At::Exponent, Some(b'+' | b'-')) => At::Sign,
                (At::Exponent | At::Sign | At::Any2, _) if digit => At::Any2,
                (At::Exponent, _) => {
                    return self.fail("invalid number; expected '+', '-', or digit after exponent");
                }
                (At::Sign, _) => {
                    return self.fail("invalid number; expected digit after exponent sign");
                }
                (At::Zero | At::Any1 | At::Decimal2 | At::Any2, _) => {
                    self.unget();
                    return Token::Number;
                }
            };
        }
    }

    fn token_string(&self) -> String {
        let mut out = String::new();
        let mut bytes = Vec::new();
        for &c in &self.token_string {
            if c <= 0x1F {
                out.push_str(&String::from_utf8_lossy(&bytes));
                bytes.clear();
                out.push_str(&format!("<U+{c:04X}>"));
            } else {
                bytes.push(c);
            }
        }
        out.push_str(&String::from_utf8_lossy(&bytes));
        out
    }
}

struct Parser<'a> {
    lx: Lexer<'a>,
    last: Token,
}

impl Parser<'_> {
    fn next(&mut self) -> Token {
        self.last = self.lx.scan();
        self.last
    }

    fn error(&self, what: String) -> String {
        format!(
            "[json.exception.parse_error.101] parse error at line {}, column {}: {what}",
            self.lx.lines_read + 1,
            self.lx.chars_read_current_line
        )
    }

    /// `parser::exception_message`.
    fn syntax(&self, expected: Token, context: &str) -> String {
        let mut m = format!("syntax error while parsing {context} - ");
        if self.last == Token::ParseError {
            m.push_str(&format!(
                "{}; last read: '{}'",
                self.lx.error_message,
                self.lx.token_string()
            ));
        } else {
            m.push_str(&format!("unexpected {}", self.last.name()));
        }
        if expected != Token::Uninitialized {
            m.push_str(&format!("; expected {}", expected.name()));
        }
        self.error(m)
    }

    /// `sax_parse` in strict mode: one value, then the end of the input.
    fn document(&mut self) -> Result<(), String> {
        self.values()?;
        if self.next() != Token::EndOfInput {
            return Err(self.syntax(Token::EndOfInput, "value"));
        }
        Ok(())
    }

    /// `sax_parse_internal`: the value starting at the current token.
    fn values(&mut self) -> Result<(), String> {
        // true for an array, false for an object.
        let mut states: Vec<bool> = Vec::new();
        let mut closed = false;
        loop {
            if !closed {
                match self.last {
                    Token::BeginObject => {
                        if self.next() != Token::EndObject {
                            self.member()?;
                            states.push(false);
                            self.next();
                            continue;
                        }
                    }
                    Token::BeginArray => {
                        if self.next() != Token::EndArray {
                            states.push(true);
                            continue;
                        }
                    }
                    Token::LiteralTrue
                    | Token::LiteralFalse
                    | Token::LiteralNull
                    | Token::String
                    | Token::Number => {}
                    Token::ParseError => return Err(self.syntax(Token::Uninitialized, "value")),
                    Token::EndOfInput if self.lx.chars_read_total == 1 => {
                        return Err(self.error(
                            "attempting to parse an empty input; check that your input string \
                             or stream contains the expected JSON"
                                .into(),
                        ));
                    }
                    _ => return Err(self.syntax(Token::LiteralOrValue, "value")),
                }
            }
            closed = false;
            let Some(&array) = states.last() else {
                return Ok(());
            };
            if array {
                if self.next() == Token::ValueSeparator {
                    self.next();
                    continue;
                }
                if self.last != Token::EndArray {
                    return Err(self.syntax(Token::EndArray, "array"));
                }
            } else {
                if self.next() == Token::ValueSeparator {
                    self.next();
                    self.member()?;
                    self.next();
                    continue;
                }
                if self.last != Token::EndObject {
                    return Err(self.syntax(Token::EndObject, "object"));
                }
            }
            states.pop();
            closed = true;
        }
    }

    /// At an object member: its key and the `:` after it.
    fn member(&mut self) -> Result<(), String> {
        if self.last != Token::String {
            return Err(self.syntax(Token::String, "object key"));
        }
        if self.next() != Token::NameSeparator {
            return Err(self.syntax(Token::NameSeparator, "object separator"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_error;

    /// Recorded from the emulator and production (`conformance/cases/pg/function_fidelity.case`).
    #[test]
    fn words_errors_like_nlohmann() {
        let p = "[json.exception.parse_error.101] parse error at line";
        for (input, want) in [
            (
                "qux",
                "1, column 1: syntax error while parsing value - invalid literal; last read: 'q'",
            ),
            (
                r#"{"open": 1"#,
                "1, column 11: syntax error while parsing object - unexpected end of input; expected '}'",
            ),
            (
                "[4, 5,]",
                "1, column 7: syntax error while parsing value - unexpected ']'; expected '[', '{', or a literal",
            ),
            (
                "tru",
                "1, column 4: syntax error while parsing value - invalid literal; last read: 'tru'",
            ),
            (
                "",
                "1, column 1: attempting to parse an empty input; check that your input string or stream contains the expected JSON",
            ),
            (
                "-x",
                "1, column 2: syntax error while parsing value - invalid number; expected digit after '-'; last read: '-x'",
            ),
            (
                "[1.]",
                "1, column 4: syntax error while parsing value - invalid number; expected digit after '.'; last read: '1.]'",
            ),
            (
                r#"{"a": 1}}"#,
                "1, column 9: syntax error while parsing value - unexpected '}'; expected end of input",
            ),
            (
                "{1: 2}",
                "1, column 2: syntax error while parsing object key - unexpected number literal; expected string literal",
            ),
            (
                "[1,\n 2,\n x]",
                "3, column 2: syntax error while parsing value - invalid literal; last read: '2,<U+000A> x'",
            ),
            (
                r#"["abc"#,
                "1, column 6: syntax error while parsing value - invalid string: missing closing quote; last read: '\"abc'",
            ),
            (
                "[1 2]",
                "1, column 4: syntax error while parsing array - unexpected number literal; expected ']'",
            ),
            (
                r#"{"a" 1}"#,
                "1, column 6: syntax error while parsing object separator - unexpected number literal; expected ':'",
            ),
            (
                "   ",
                "1, column 4: syntax error while parsing value - unexpected end of input; expected '[', '{', or a literal",
            ),
            (
                "[1]x",
                "1, column 4: syntax error while parsing value - invalid literal; last read: '1]x'; expected end of input",
            ),
            (
                r#"["a\qb"]"#,
                "1, column 5: syntax error while parsing value - invalid string: forbidden character after backslash; last read: '\"a\\q'",
            ),
            (
                "[2e+]",
                "1, column 5: syntax error while parsing value - invalid number; expected digit after exponent sign; last read: '2e+]'",
            ),
            (
                r#"{"a": [{"b": nul}]}"#,
                "1, column 17: syntax error while parsing value - invalid literal; last read: '\"b\": nul}'",
            ),
        ] {
            assert_eq!(parse_error(input), Some(format!("{p} {want}")), "{input:?}");
        }
    }

    #[test]
    fn accepts_json() {
        for ok in [
            "1",
            " [1, -0.5e+3, \"a\\u00e9\\ud83d\\ude00\", {\"k\": [true, false, null]}] ",
            "{}",
            "[]",
            "\"æøå\"",
        ] {
            assert_eq!(parse_error(ok), None, "{ok:?}");
        }
    }
}
