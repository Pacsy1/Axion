//! Tiny order-preserving JSON reader for the vendored 26.3 capture.
//!
//! The registry generator must reproduce the original NBT field order, so a
//! sorted map would produce different bytes. Objects therefore keep the order
//! in which keys appear in the source file. No external crates are used.

/// One JSON value from a captured protocol document.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// Raw number text, so integers keep their exact value until conversion.
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Looks up an object member; later duplicate keys win, as in Python.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(fields) => fields
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// Borrows this value as a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    /// Borrows this value as an array.
    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    /// Borrows this value as an ordered object.
    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Self::Object(fields) => Some(fields),
            _ => None,
        }
    }

    /// Borrows the unparsed text of a number.
    pub fn number_text(&self) -> Option<&str> {
        match self {
            Self::Number(text) => Some(text),
            _ => None,
        }
    }

    /// Parses a number as `f64` (vanilla codecs read floats/doubles this way).
    pub fn as_f64(&self) -> Option<f64> {
        self.number_text()?.parse().ok()
    }

    /// Parses an integral number as `i64`; fractional text is rejected.
    pub fn as_i64(&self) -> Option<i64> {
        let text = self.number_text()?;
        text.parse().ok().or_else(|| {
            let value: f64 = text.parse().ok()?;
            (value.fract() == 0.0 && value.abs() < 9.0e15).then_some(value as i64)
        })
    }

    /// Borrows this value as a boolean.
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Whether this value is JSON `null`.
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

/// Parses one complete JSON document.
pub fn parse(input: &str) -> Result<Json, String> {
    let mut parser = Parser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let value = parser.value()?;
    parser.whitespace();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing JSON data at byte {}", parser.pos));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn whitespace(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn byte(&mut self) -> Result<u8, String> {
        let byte = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| "unexpected end of JSON input".to_owned())?;
        self.pos += 1;
        Ok(byte)
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        let byte = self.byte()?;
        if byte == expected {
            Ok(())
        } else {
            Err(format!(
                "expected '{}' at byte {}, found '{}'",
                expected as char,
                self.pos - 1,
                byte as char
            ))
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        self.whitespace();
        match self.byte()? {
            b'n' => {
                self.literal(b"ull")?;
                Ok(Json::Null)
            }
            b't' => {
                self.literal(b"rue")?;
                Ok(Json::Bool(true))
            }
            b'f' => {
                self.literal(b"alse")?;
                Ok(Json::Bool(false))
            }
            b'"' => {
                self.pos -= 1;
                Ok(Json::String(self.string()?))
            }
            b'[' => {
                let mut values = Vec::new();
                self.whitespace();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(Json::Array(values));
                }
                loop {
                    values.push(self.value()?);
                    self.whitespace();
                    match self.byte()? {
                        b',' => {}
                        b']' => return Ok(Json::Array(values)),
                        other => {
                            return Err(format!("expected ',' or ']', found '{}'", other as char))
                        }
                    }
                }
            }
            b'{' => {
                let mut fields: Vec<(String, Json)> = Vec::new();
                self.whitespace();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(Json::Object(fields));
                }
                loop {
                    self.whitespace();
                    self.expect(b'"')?;
                    self.pos -= 1;
                    let name = self.string()?;
                    self.whitespace();
                    self.expect(b':')?;
                    let value = self.value()?;
                    match fields.iter_mut().find(|(key, _)| *key == name) {
                        Some((_, existing)) => *existing = value,
                        None => fields.push((name, value)),
                    }
                    self.whitespace();
                    match self.byte()? {
                        b',' => {}
                        b'}' => return Ok(Json::Object(fields)),
                        other => {
                            return Err(format!("expected ',' or '}}', found '{}'", other as char))
                        }
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                self.pos -= 1;
                Ok(Json::Number(self.number()?))
            }
            other => Err(format!(
                "unexpected JSON byte '{}' at {}",
                other as char,
                self.pos - 1
            )),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn literal(&mut self, rest: &[u8]) -> Result<(), String> {
        for expected in rest {
            let byte = self.byte()?;
            if byte != *expected {
                return Err(format!("invalid JSON literal at byte {}", self.pos - 1));
            }
        }
        Ok(())
    }

    fn number(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fraction at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number".to_owned())?;
        text.parse::<f64>()
            .map_err(|_| format!("invalid number {text}"))?;
        Ok(text.to_owned())
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self.byte()?;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let escape = self.byte()?;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xd800..=0xdbff).contains(&first) {
                                self.expect(b'\\')?;
                                self.expect(b'u')?;
                                let second = self.hex4()?;
                                if !(0xdc00..=0xdfff).contains(&second) {
                                    return Err("invalid low surrogate in JSON string".to_owned());
                                }
                                0x10000
                                    + ((u32::from(first) - 0xd800) << 10)
                                    + (u32::from(second) - 0xdc00)
                            } else {
                                u32::from(first)
                            };
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| format!("invalid code point {code:#x}"))?,
                            );
                        }
                        other => return Err(format!("invalid JSON escape '{}'", other as char)),
                    }
                }
                0x00..=0x7f => out.push(byte as char),
                _ => {
                    let start = self.pos - 1;
                    let width = match byte {
                        0xc0..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf7 => 4,
                        _ => return Err(format!("invalid UTF-8 lead byte at {start}")),
                    };
                    if self.pos + width - 1 > self.bytes.len() {
                        return Err("truncated UTF-8 in JSON string".to_owned());
                    }
                    self.pos += width - 1;
                    let text = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| format!("invalid UTF-8 at byte {start}"))?;
                    out.push_str(text);
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u16, String> {
        let mut value = 0u16;
        for _ in 0..4 {
            let byte = self.byte()?;
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => return Err("invalid \\u escape".to_owned()),
            };
            value = (value << 4) | u16::from(digit);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_object_order() {
        let value = parse("{\"z\":1,\"a\":2,\"m\":3}").unwrap();
        let fields = value.as_object().unwrap();
        assert_eq!(
            fields
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["z", "a", "m"]
        );
        assert_eq!(value.get("a").unwrap().number_text(), Some("2"));
    }

    #[test]
    fn decodes_escapes_and_surrogate_pairs() {
        assert_eq!(
            parse("\"a\\n\\u0041\\ud83d\\ude00\"").unwrap(),
            Json::String("a\nA😀".to_owned())
        );
    }

    #[test]
    fn parses_number_forms_and_literals() {
        assert_eq!(
            parse("-12.5e+3").unwrap(),
            Json::Number("-12.5e+3".to_owned())
        );
        assert_eq!(
            parse("[null,true,false]").unwrap(),
            Json::Array(vec![Json::Null, Json::Bool(true), Json::Bool(false)])
        );
    }

    #[test]
    fn rejects_trailing_data() {
        assert!(parse("{} {}").is_err());
    }
}
