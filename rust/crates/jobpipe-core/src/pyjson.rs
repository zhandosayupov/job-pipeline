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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn matches_python_dumps() {
        let v = json!({"b": [1, "é\n\u{1f}"], "a": null, "c": {}, "d": [], "e": true});
        assert_eq!(
            dumps(&v),
            "{\"a\": null, \"b\": [1, \"é\\n\\u001f\"], \"c\": {}, \"d\": [], \"e\": true}"
        );
    }
}
