//! Strict JSON subset for AXI. Borrow unescaped strings and number tokens so
//! we never round integers through a float or allocate per byte in `bytes`.
use super::{Error, MAX_BYTES, MAX_DEPTH, MAX_VALUES, Result};
use alloc::{borrow::Cow, string::String, vec::Vec};
use core::{fmt, fmt::Write, str::FromStr};

pub(super) enum Json<'a> {
    Null,
    Bool(bool),
    Number(&'a str),
    String(Cow<'a, str>),
    Array(Vec<Json<'a>>),
    Object(Vec<(Cow<'a, str>, Json<'a>)>),
}

impl Json<'_> {
    pub fn number<T: FromStr>(&self) -> Result<T> {
        let Self::Number(token) = self else {
            return Err(Error::TypeMismatch);
        };
        token.parse().map_err(|_| Error::NumberOutOfRange)
    }
}

pub(super) fn parse(input: &str) -> Result<Json<'_>> {
    let (value, rest) = prefix(input)?;
    if !rest.is_empty() {
        return Err(Error::InvalidJson);
    }
    Ok(value)
}

/// Split a command at the end of one JSON value without interpreting quoted
/// delimiters. The returned suffix starts at the first non-whitespace byte.
pub fn split_json(input: &str) -> Result<(&str, &str)> {
    let (_, rest) = prefix(input)?;
    Ok((&input[..input.len() - rest.len()], rest))
}

fn prefix(input: &str) -> Result<(Json<'_>, &str)> {
    if input.len() > MAX_BYTES {
        return Err(Error::LimitExceeded);
    }
    let mut parser = Parser {
        rest: input,
        left: MAX_VALUES,
    };
    let value = parser.value(0)?;
    parser.space();
    Ok((value, parser.rest))
}

/// Decode a single quoted literal prefix, leaving the IDL delimiter untouched.
pub(crate) fn quoted(input: &str) -> Result<(String, usize)> {
    let mut parser = Parser {
        rest: input,
        left: 1,
    };
    let value = parser.string()?;
    Ok((value.into_owned(), input.len() - parser.rest.len()))
}

struct Parser<'a> {
    rest: &'a str,
    left: usize,
}

impl<'a> Parser<'a> {
    fn space(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn take(&mut self, prefix: &str) -> bool {
        if let Some(rest) = self.rest.strip_prefix(prefix) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json<'a>> {
        if depth >= MAX_DEPTH || self.left == 0 {
            return Err(Error::LimitExceeded);
        }
        self.left -= 1;
        self.space();
        if self.take("{") {
            let mut object = Vec::new();
            self.space();
            if !self.take("}") {
                loop {
                    self.space();
                    let key = self.string()?;
                    self.space();
                    if !self.take(":") || object.iter().any(|(k, _)| k == &key) {
                        return Err(Error::InvalidJson);
                    }
                    object.push((key, self.value(depth + 1)?));
                    self.space();
                    if self.take("}") {
                        break;
                    }
                    if !self.take(",") {
                        return Err(Error::InvalidJson);
                    }
                }
            }
            Ok(Json::Object(object))
        } else if self.take("[") {
            let mut array = Vec::new();
            self.space();
            if !self.take("]") {
                loop {
                    array.push(self.value(depth + 1)?);
                    self.space();
                    if self.take("]") {
                        break;
                    }
                    if !self.take(",") {
                        return Err(Error::InvalidJson);
                    }
                }
            }
            Ok(Json::Array(array))
        } else if self.take("null") {
            Ok(Json::Null)
        } else if self.take("true") {
            Ok(Json::Bool(true))
        } else if self.take("false") {
            Ok(Json::Bool(false))
        } else if self.rest.starts_with('"') {
            Ok(Json::String(self.string()?))
        } else {
            let start = self.rest;
            self.take("-");
            if !self.take("0") {
                self.digits()?;
            }
            if self.take(".") {
                self.digits()?;
            }
            if self.take("e") || self.take("E") {
                if !self.take("+") {
                    self.take("-");
                }
                self.digits()?;
            }
            Ok(Json::Number(&start[..start.len() - self.rest.len()]))
        }
    }

    fn digits(&mut self) -> Result<()> {
        let rest = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() == self.rest.len() {
            return Err(Error::InvalidJson);
        }
        self.rest = rest;
        Ok(())
    }

    fn string(&mut self) -> Result<Cow<'a, str>> {
        if !self.take("\"") {
            return Err(Error::InvalidJson);
        }
        let mut text = String::new();
        loop {
            let end = self
                .rest
                .find(|c| c == '"' || c == '\\' || c < ' ')
                .ok_or(Error::InvalidJson)?;
            let (part, rest) = self.rest.split_at(end);
            self.rest = rest;
            if self.take("\"") {
                if text.is_empty() {
                    return Ok(Cow::Borrowed(part));
                }
                text.push_str(part);
                return Ok(Cow::Owned(text));
            }
            if !self.take("\\") {
                return Err(Error::InvalidJson);
            }
            text.push_str(part);
            let mut chars = self.rest.chars();
            let escape = chars.next().ok_or(Error::InvalidJson)?;
            self.rest = chars.as_str();
            text.push(match escape {
                '"' | '\\' | '/' => escape,
                'b' => '\x08',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => {
                    let first = self.hex4()?;
                    let second = if (0xd800..=0xdbff).contains(&first) {
                        if !self.take("\\u") {
                            return Err(Error::InvalidJson);
                        }
                        Some(self.hex4()?)
                    } else {
                        None
                    };
                    char::decode_utf16([first].into_iter().chain(second))
                        .next()
                        .and_then(core::result::Result::ok)
                        .ok_or(Error::InvalidJson)?
                }
                _ => return Err(Error::InvalidJson),
            });
        }
    }

    fn hex4(&mut self) -> Result<u16> {
        let hex = self.rest.get(..4).ok_or(Error::InvalidJson)?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::InvalidJson);
        }
        self.rest = &self.rest[4..];
        u16::from_str_radix(hex, 16).map_err(|_| Error::InvalidJson)
    }
}

/// Bound decoded output while writing, including expansion from JSON escapes.
#[derive(Default)]
pub(super) struct Output(pub String);

impl fmt::Write for Output {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > MAX_BYTES - self.0.len() {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

impl Output {
    pub fn quoted(&mut self, text: &str) -> fmt::Result {
        self.write_char('"')?;
        crate::write_json_escaped(self, text)?;
        self.write_char('"')
    }
}

impl From<fmt::Error> for Error {
    fn from(_: fmt::Error) -> Self {
        Self::LimitExceeded
    }
}
