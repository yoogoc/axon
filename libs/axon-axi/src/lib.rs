#![no_std]
extern crate alloc;
use alloc::{string::String, vec::Vec};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub package: String,
    pub protocols: Vec<Protocol>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Protocol {
    pub name: String,
    pub methods: Vec<Method>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Method {
    pub name: String,
    pub arguments: Vec<Field>,
    pub result: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub ty: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub line: usize,
    pub column: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub position: Position,
    pub kind: ErrorKind,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    UnexpectedEnd,
    UnexpectedToken,
}

pub fn parse(source: &str) -> Result<Document, ParseError> {
    let mut lexer = Lexer {
        source,
        offset: 0,
        line: 1,
        column: 1,
    };
    let package = expect_package(&mut lexer)?;
    skip_ws(&mut lexer);
    if lexer.source.as_bytes().get(lexer.offset) == Some(&b';') {
        lexer.offset += 1;
        lexer.column += 1;
    }
    skip_ws(&mut lexer);
    let mut protocols = Vec::new();
    while lexer.offset < source.len() {
        let start = Position {
            line: lexer.line,
            column: lexer.column,
        };
        if take_word(&mut lexer) != Some("protocol") {
            return Err(ParseError {
                position: start,
                kind: ErrorKind::UnexpectedToken,
            });
        }
        skip_ws(&mut lexer);
        let name = take_word(&mut lexer)
            .ok_or(ParseError {
                position: start,
                kind: ErrorKind::UnexpectedEnd,
            })?
            .into();
        skip_ws(&mut lexer);
        if lexer.source.as_bytes().get(lexer.offset) != Some(&b'{') {
            return Err(ParseError {
                position: start,
                kind: ErrorKind::UnexpectedToken,
            });
        }
        lexer.offset += 1;
        lexer.column += 1;
        skip_ws(&mut lexer);
        if lexer.source.as_bytes().get(lexer.offset) != Some(&b'}') {
            return Err(ParseError {
                position: start,
                kind: ErrorKind::UnexpectedToken,
            });
        }
        lexer.offset += 1;
        lexer.column += 1;
        protocols.push(Protocol {
            name,
            methods: Vec::new(),
        });
        skip_ws(&mut lexer);
    }
    Ok(Document { package, protocols })
}

struct Lexer<'a> {
    source: &'a str,
    offset: usize,
    line: usize,
    column: usize,
}
fn expect_package(lexer: &mut Lexer<'_>) -> Result<String, ParseError> {
    skip_ws(lexer);
    let start = Position {
        line: lexer.line,
        column: lexer.column,
    };
    let word = take_word(lexer).ok_or(ParseError {
        position: start,
        kind: ErrorKind::UnexpectedEnd,
    })?;
    if word != "package" {
        return Err(ParseError {
            position: start,
            kind: ErrorKind::UnexpectedToken,
        });
    }
    skip_ws(lexer);
    let name = take_word(lexer).ok_or(ParseError {
        position: start,
        kind: ErrorKind::UnexpectedEnd,
    })?;
    skip_ws(lexer);
    if lexer.source.as_bytes().get(lexer.offset) != Some(&b';') {
        return Err(ParseError {
            position: Position {
                line: lexer.line,
                column: lexer.column,
            },
            kind: ErrorKind::UnexpectedToken,
        });
    }
    Ok(name.into())
}
fn skip_ws(l: &mut Lexer<'_>) {
    while let Some(&b) = l.source.as_bytes().get(l.offset) {
        if b.is_ascii_whitespace() {
            l.offset += 1;
            if b == b'\n' {
                l.line += 1;
                l.column = 1;
            } else {
                l.column += 1;
            }
        } else {
            break;
        }
    }
}
fn take_word<'a>(l: &mut Lexer<'a>) -> Option<&'a str> {
    let start = l.offset;
    while let Some(&b) = l.source.as_bytes().get(l.offset) {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
            l.offset += 1;
            l.column += 1;
        } else {
            break;
        }
    }
    (l.offset > start).then(|| &l.source[start..l.offset])
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn package_parser_reports_position() {
        assert_eq!(
            parse("package net.core; protocol Socket {}"),
            Ok(Document {
                package: "net.core".into(),
                protocols: vec![Protocol {
                    name: "Socket".into(),
                    methods: Vec::new()
                }]
            })
        );
        let e = parse("pack").unwrap_err();
        assert_eq!(e.position, Position { line: 1, column: 1 });
    }
}
