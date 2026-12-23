//! Reading an LLM's JSON the way pydantic does in Python: "25", 25.0 and 25 are the same integer, unknown fields are
//! ignored, and every problem is reported as `path: kind`. Never with the value: by then it may hold restored personal
//! data, and the text goes back to the provider in the repair prompt.

use serde_json::{Map, Value};

use jobpipe_core::pystr::{head, strip};

/// A type an LLM answer is read into.
pub trait Answer: Sized {
    fn read(fields: &mut Fields) -> Self;
}

/// Nothing is expected of the answer.
impl Answer for () {
    fn read(_: &mut Fields) -> Self {}
}

/// The fields of one object. A problem is noted and a default returned, so one pass finds them all.
pub struct Fields<'a> {
    object: &'a Map<String, Value>,
    path: String,
    problems: &'a mut Vec<String>,
}

/// Reads an answer, or says what is wrong with it.
pub fn read<T: Answer>(object: &Map<String, Value>) -> Result<T, String> {
    let mut problems = Vec::new();
    let out = T::read(&mut Fields {
        object,
        path: String::new(),
        problems: &mut problems,
    });
    if problems.is_empty() {
        return Ok(out);
    }
    Err(format!("invalid fields: {}", head(&problems.join("; "), 300)))
}

impl Fields<'_> {
    /// Records a problem with a field, for rules that only one answer type has.
    pub fn note(&mut self, name: &str, kind: &str) {
        self.problems.push(format!("{}{name}: {kind}", self.path));
    }

    /// The raw value of an optional field.
    pub fn raw(&self, name: &str) -> Option<&Value> {
        self.object.get(name)
    }

    fn required(&mut self, name: &str) -> Option<&Value> {
        if !self.object.contains_key(name) {
            self.note(name, "missing");
        }
        self.object.get(name)
    }

    fn take<T: Default>(&mut self, name: &str, value: Option<Result<T, &str>>, default: T) -> T {
        match value {
            Some(Ok(v)) => v,
            Some(Err(kind)) => {
                self.note(name, kind);
                default
            }
            None => default,
        }
    }

    pub fn string(&mut self, name: &str) -> String {
        let v = self.required(name).map(string);
        self.take(name, v, String::new())
    }

    pub fn string_or(&mut self, name: &str, default: &str) -> String {
        let v = self.raw(name).map(string);
        self.take(name, v, default.to_owned())
    }

    /// `str | None = None`
    pub fn maybe_string(&mut self, name: &str) -> Option<String> {
        let v = self
            .raw(name)
            .filter(|v| !v.is_null())
            .map(|v| string(v).map(Some));
        self.take(name, v, None)
    }

    pub fn int(&mut self, name: &str) -> i64 {
        let v = self.required(name).map(int);
        self.take(name, v, 0)
    }

    /// `int | None = None`
    pub fn maybe_int(&mut self, name: &str) -> Option<i64> {
        let v = self.raw(name).filter(|v| !v.is_null()).map(|v| int(v).map(Some));
        self.take(name, v, None)
    }

    pub fn int_or(&mut self, name: &str, default: i64) -> i64 {
        let v = self.raw(name).map(int);
        self.take(name, v, default)
    }

    pub fn boolean(&mut self, name: &str) -> bool {
        let v = self.required(name).map(boolean);
        self.take(name, v, false)
    }

    pub fn boolean_or(&mut self, name: &str, default: bool) -> bool {
        let v = self.raw(name).map(boolean);
        self.take(name, v, default)
    }

    /// `list[str] = []`
    pub fn strings(&mut self, name: &str) -> Vec<String> {
        let items = match self.raw(name) {
            None => return Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => {
                self.note(name, "list_type");
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for (i, v) in items.iter().enumerate() {
            match string(v) {
                Ok(s) => out.push(s),
                Err(kind) => self.note(&format!("{name}.{i}"), kind),
            }
        }
        out
    }

    /// One of the listed words after trimming, lower case and `_` for spaces and dashes; anything else becomes the
    /// default instead of rejecting a whole batch.
    pub fn word(&self, name: &str, allowed: &[&'static str], default: &'static str) -> &'static str {
        let said = self.raw(name).and_then(Value::as_str).unwrap_or(default);
        let said = strip(said).to_lowercase().replace([' ', '-'], "_");
        allowed.iter().find(|w| **w == said).copied().unwrap_or(default)
    }

    /// `Literal[...] = default`: one of the listed words exactly.
    pub fn literal_or(
        &mut self,
        name: &str,
        allowed: &[&'static str],
        default: &'static str,
    ) -> &'static str {
        let said = |v: &Value| allowed.iter().find(|w| v == **w).copied().ok_or("literal_error");
        let v = self.raw(name).map(said);
        self.take(name, v, default)
    }

    /// `extra="forbid"`: call it last, as pydantic reports the unknown fields after the known ones.
    pub fn no_other_fields(&mut self, known: &[&str]) {
        for name in self.object.keys().filter(|k| !known.contains(&k.as_str())) {
            self.problems
                .push(format!("{}{name}: extra_forbidden", self.path));
        }
    }

    pub fn object<T: Answer>(&mut self, name: &str) -> Option<T> {
        let object = self.object;
        self.required(name)?;
        self.nested(name, &object[name])
    }

    pub fn list<T: Answer>(&mut self, name: &str, needed: bool) -> Vec<T> {
        let object = self.object;
        let value = if needed {
            self.required(name)
        } else {
            self.raw(name)
        };
        if value.is_none() {
            return Vec::new();
        }
        let Value::Array(items) = &object[name] else {
            self.note(name, "list_type");
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            out.extend(self.nested(&format!("{name}.{i}"), item));
        }
        out
    }

    fn nested<T: Answer>(&mut self, name: &str, value: &Value) -> Option<T> {
        let Value::Object(object) = value else {
            self.note(name, "model_type");
            return None;
        };
        Some(T::read(&mut Fields {
            object,
            path: format!("{}{name}.", self.path),
            problems: self.problems,
        }))
    }
}

fn string(v: &Value) -> Result<String, &'static str> {
    v.as_str().map(str::to_owned).ok_or("string_type")
}

/// pydantic's lax integer. Values beyond i64 stop at its ends: every caller clamps or compares.
fn int(v: &Value) -> Result<i64, &'static str> {
    match v {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Ok(i),
            (None, Some(f)) if f.fract() != 0.0 => Err("int_from_float"),
            // the whole numbers an i64 can hold
            (None, Some(f)) if f.abs() < 9.3e18 => Ok(f as i64),
            (None, Some(_)) => Err("int_parsing_size"),
            _ => Err("int_from_float"),
        },
        Value::String(s) => parse_int(strip(s)).ok_or("int_parsing"),
        _ => Err("int_type"),
    }
}

fn parse_int(s: &str) -> Option<i64> {
    let whole = s.split_once('.').map_or(Some(s), |(w, zeros)| {
        (!zeros.is_empty() && zeros.bytes().all(|b| b == b'0')).then_some(w)
    })?;
    let (negative, digits) = match whole.as_bytes().first()? {
        b'-' => (true, &whole[1..]),
        b'+' => (false, &whole[1..]),
        _ => (false, whole),
    };
    let groups_ok = digits
        .split('_')
        .all(|g| !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit()));
    if !groups_ok {
        return None;
    }
    let n = digits.replace('_', "").parse::<i64>().unwrap_or(i64::MAX);
    Some(if negative { -n } else { n })
}

fn boolean(v: &Value) -> Result<bool, &'static str> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            Some(f) if f.fract() != 0.0 => Err("bool_type"),
            _ => Err("bool_parsing"),
        },
        Value::String(s) => match s.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err("bool_parsing"),
        },
        _ => Err("bool_type"),
    }
}
