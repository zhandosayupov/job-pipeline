//! JSON text exactly as Python's `json.dumps(..., ensure_ascii=False)` writes it: `", "` and `": "` separators.
//! `serde_json::Map` is a sorted map here, which equals `sort_keys=True`.

use std::io;

use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};

struct PyFormatter;

impl Formatter for PyFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_key<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

pub fn dumps<T: Serialize>(value: &T) -> String {
    let mut out = Vec::new();
    let mut ser = Serializer::with_formatter(&mut out, PyFormatter);
    value.serialize(&mut ser).expect("plain data always serialises");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// The same as `json.dumps(...)` writes it by default: everything outside printable ASCII is escaped.
pub fn dumps_ascii<T: Serialize>(value: &T) -> String {
    let mut out = String::new();
    for c in dumps(value).chars() {
        if (' '..='~').contains(&c) {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn ascii_escapes_are_utf16() {
        assert_eq!(
            dumps_ascii(&["🗂 é\u{7f}\n"]),
            r#"["\ud83d\uddc2 \u00e9\u007f\n"]"#
        );
    }

    #[test]
    fn matches_python_dumps() {
        let v = json!({"b": [1, "é\n\u{1f}"], "a": null, "c": {}, "d": [], "e": true});
        assert_eq!(
            dumps(&v),
            "{\"a\": null, \"b\": [1, \"é\\n\\u001f\"], \"c\": {}, \"d\": [], \"e\": true}"
        );
    }
}
