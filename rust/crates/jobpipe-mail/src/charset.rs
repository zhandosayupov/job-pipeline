//! `bytes.decode(charset, errors)` for the character sets mail uses, under the names Python knows them by. Not here,
//! so treated as unknown: the multi-byte East Asian sets, UTF-7 and UTF-32.
//!
//! Python carries bytes that are no text through its strings as lone surrogates ("surrogateescape"). A Rust string
//! cannot hold those, so here byte `b` travels as the private character U+10FF00 + b until [`sanitize`].

use std::collections::HashMap;
use std::sync::OnceLock;

const ESCAPE: u32 = 0x10_ff00;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Charset {
    Ascii,
    /// `true`: a byte order mark at the start is dropped.
    Utf8(bool),
    /// None: the byte order mark says which end is first, little when there is none.
    Utf16(Option<Endian>),
    /// Code points of 0x80..=0xff, four hex digits each.
    Table(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Endian {
    Little,
    Big,
}

/// What happens to bytes that mean nothing.
#[derive(Clone, Copy, PartialEq)]
pub enum Errors {
    Replace,
    Escape,
}

fn tables() -> &'static HashMap<&'static str, &'static str> {
    static TABLES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLES.get_or_init(|| {
        include_str!("charsets.txt")
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .flat_map(|(names, table)| names.split(' ').map(move |n| (n, table)))
            .collect()
    })
}

/// `codecs.lookup`: case and punctuation do not matter. None for a name that is not known.
pub fn lookup(name: &str) -> Option<Charset> {
    let mut key = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_alphanumeric() || c == '.' {
            if gap && !key.is_empty() {
                key.push('_');
            }
            gap = false;
            if c.is_ascii() {
                key.push(c.to_ascii_lowercase());
            }
        } else {
            gap = true;
        }
    }
    Some(match key.as_str() {
        "utf_8" | "utf8" | "u8" | "utf" | "cp65001" | "utf8_ucs2" | "utf8_ucs4" => Charset::Utf8(false),
        "utf_8_sig" => Charset::Utf8(true),
        "ascii" | "us_ascii" | "us" | "646" | "ansi_x3.4_1968" | "ansi_x3_4_1968" | "ansi_x3.4_1986"
        | "cp367" | "csascii" | "ibm367" | "iso646_us" | "iso_646.irv_1991" | "iso_ir_6" => Charset::Ascii,
        "utf_16" | "utf16" | "u16" => Charset::Utf16(None),
        "utf_16_le" | "utf_16le" | "unicodelittleunmarked" => Charset::Utf16(Some(Endian::Little)),
        "utf_16_be" | "utf_16be" | "unicodebigunmarked" => Charset::Utf16(Some(Endian::Big)),
        other => Charset::Table(
            tables()
                .get(other)
                .or_else(|| tables().get(&*other.replace('.', "_")))?,
        ),
    })
}

fn escape(b: u8) -> char {
    char::from_u32(ESCAPE + u32::from(b)).unwrap_or('\u{fffd}')
}

/// The byte a character stands for, when it came from [`Errors::Escape`].
fn escaped(c: char) -> Option<u8> {
    u8::try_from(u32::from(c).checked_sub(ESCAPE)?)
        .ok()
        .filter(|b| *b >= 0x80)
}

impl Charset {
    /// None only where Python raises although errors are escaped (UTF-16 with a broken ASCII byte).
    pub fn decode(self, bytes: &[u8], errors: Errors) -> Option<String> {
        let bad = |out: &mut String, b: u8| {
            out.push(match errors {
                Errors::Replace => '\u{fffd}',
                Errors::Escape => escape(b),
            });
        };
        let mut out = String::with_capacity(bytes.len());
        match self {
            Self::Ascii => {
                for &b in bytes {
                    if b < 0x80 {
                        out.push(char::from(b))
                    } else {
                        bad(&mut out, b)
                    }
                }
            }
            Self::Table(table) => {
                for &b in bytes {
                    let at = usize::from(b & 0x7f) * 4;
                    let code = if b < 0x80 {
                        u32::from(b)
                    } else {
                        u32::from_str_radix(&table[at..at + 4], 16).ok()?
                    };
                    match char::from_u32(code) {
                        Some(c) if c != '\u{fffd}' => out.push(c),
                        _ => bad(&mut out, b),
                    }
                }
            }
            Self::Utf8(mark) => {
                let bytes = if mark {
                    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
                } else {
                    bytes
                };
                for chunk in bytes.utf8_chunks() {
                    out.push_str(chunk.valid());
                    match errors {
                        Errors::Replace if !chunk.invalid().is_empty() => out.push('\u{fffd}'),
                        Errors::Replace => {}
                        Errors::Escape => out.extend(chunk.invalid().iter().map(|b| escape(*b))),
                    }
                }
            }
            Self::Utf16(end) => return utf16(bytes, end, errors),
        }
        Some(out)
    }
}

fn utf16(bytes: &[u8], end: Option<Endian>, errors: Errors) -> Option<String> {
    let (end, bytes) = match (end, bytes) {
        (None, [0xff, 0xfe, rest @ ..]) => (Endian::Little, rest),
        (None, [0xfe, 0xff, rest @ ..]) => (Endian::Big, rest),
        (end, _) => (end.unwrap_or(Endian::Little), bytes),
    };
    let unit = |at: usize| {
        let pair = [*bytes.get(at)?, *bytes.get(at + 1)?];
        Some(match end {
            Endian::Little => u16::from_le_bytes(pair),
            Endian::Big => u16::from_be_bytes(pair),
        })
    };
    let mut out = String::with_capacity(bytes.len() / 2);
    let mut at = 0;
    while at < bytes.len() {
        let first = unit(at);
        let second = unit(at + 2);
        let bad = match (first, second) {
            (None, _) => bytes.len() - at,
            (Some(u @ 0xd800..=0xdbff), Some(low)) => match char::decode_utf16([u, low]).next() {
                Some(Ok(c)) => {
                    out.push(c);
                    at += 4;
                    continue;
                }
                _ => 2,
            },
            (Some(0xd800..=0xdbff), None) => bytes.len() - at, // the text ends inside a pair
            (Some(u), _) => match char::from_u32(u32::from(u)) {
                Some(c) => {
                    out.push(c);
                    at += 2;
                    continue;
                }
                None => 2,
            },
        };
        match errors {
            Errors::Replace => {
                out.push('\u{fffd}');
                at += bad;
            }
            Errors::Escape => {
                let raw = bytes[at..at + bad].iter().take_while(|b| **b >= 0x80);
                let before = out.len();
                out.extend(raw.map(|b| escape(*b)));
                if out.len() == before {
                    return None;
                }
                at += out[before..].chars().count();
            }
        }
    }
    Some(out)
}

/// ASCII, with every other byte escaped.
pub fn escape_all(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| if b.is_ascii() { char::from(*b) } else { escape(*b) })
        .collect()
}

/// `text.encode('ascii', 'surrogateescape')`: None when a character is neither ASCII nor an escaped byte.
pub fn to_bytes(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|c| {
            if c.is_ascii() {
                u8::try_from(c).ok()
            } else {
                escaped(c)
            }
        })
        .collect()
}

pub fn has_escapes(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(|c| escaped(c).is_some())
}

/// `email.utils._sanitize`: escaped bytes that are UTF-8 become text, the rest U+FFFD.
pub fn sanitize(text: String) -> String {
    if !has_escapes(&text) {
        return text;
    }
    let mut raw = Vec::with_capacity(text.len());
    for c in text.chars() {
        match escaped(c) {
            Some(b) => raw.push(b),
            None => raw.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_the_way_python_finds_them() {
        assert_eq!(lookup("UTF-8"), Some(Charset::Utf8(false)));
        assert!(matches!(lookup("Windows-1251"), Some(Charset::Table(_))));
        assert!(matches!(lookup(" ISO 8859-5 "), Some(Charset::Table(_))));
        assert_eq!((lookup("x-unknown"), lookup("")), (None, None));
    }

    #[test]
    fn escaped_bytes_come_back() {
        let raw = "приём".as_bytes();
        let carried = escape_all(raw);
        assert!(has_escapes(&carried));
        assert_eq!(to_bytes(&carried).as_deref(), Some(raw));
        assert_eq!(sanitize(carried), "приём");
    }
}
