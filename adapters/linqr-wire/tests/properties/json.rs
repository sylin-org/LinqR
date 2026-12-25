//! JSON as a client can send it, including what `serde_json::Value` cannot hold: a number in
//! its own spelling, a key written twice, and a token that is not JSON at all.

use proptest::prelude::*;

#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    /// A number token, written as given.
    Num(String),
    Str(String),
    /// Text written into the document as it is.
    Raw(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn str(text: impl Into<String>) -> J {
        J::Str(text.into())
    }

    pub fn num(value: impl ToString) -> J {
        J::Num(value.to_string())
    }

    pub fn obj<const N: usize>(entries: [(&str, J); N]) -> J {
        J::Obj(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            J::Num(n) | J::Raw(n) => out.push_str(n),
            J::Str(s) => out.push_str(&serde_json::to_string(s).expect("a string is JSON")),
            J::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            J::Obj(entries) => {
                out.push('{');
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key).expect("a key is JSON"));
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }

    pub fn repeats_a_key(&self) -> bool {
        match self {
            J::Arr(items) => items.iter().any(J::repeats_a_key),
            J::Obj(entries) => {
                entries
                    .iter()
                    .enumerate()
                    .any(|(i, (key, _))| entries[..i].iter().any(|(k, _)| k == key))
                    || entries.iter().any(|(_, v)| v.repeats_a_key())
            }
            _ => false,
        }
    }

    /// Every node in document order, as the path of child positions that reaches it.
    pub fn paths(&self) -> Vec<Vec<usize>> {
        fn walk(node: &J, here: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
            out.push(here.clone());
            let children: Vec<&J> = match node {
                J::Arr(items) => items.iter().collect(),
                J::Obj(entries) => entries.iter().map(|(_, v)| v).collect(),
                _ => Vec::new(),
            };
            for (i, child) in children.into_iter().enumerate() {
                here.push(i);
                walk(child, here, out);
                here.pop();
            }
        }
        let mut out = Vec::new();
        walk(self, &mut Vec::new(), &mut out);
        out
    }

    pub fn at_mut(&mut self, path: &[usize]) -> &mut J {
        let Some((&first, rest)) = path.split_first() else {
            return self;
        };
        match self {
            J::Arr(items) => items[first].at_mut(rest),
            J::Obj(entries) => entries[first].1.at_mut(rest),
            _ => unreachable!("a path ends at a leaf"),
        }
    }

    pub fn at(&self, path: &[usize]) -> &J {
        let Some((&first, rest)) = path.split_first() else {
            return self;
        };
        match self {
            J::Arr(items) => items[first].at(rest),
            J::Obj(entries) => entries[first].1.at(rest),
            _ => unreachable!("a path ends at a leaf"),
        }
    }
}

/// Numbers at and past every width a column or a limit has, in the spellings JSON allows.
pub const NUMBERS: [&str; 44] = [
    "0",
    "-0",
    "1",
    "-1",
    "0.0",
    "-0.0",
    "1.0",
    "1e0",
    "1E2",
    "1.5",
    "0.1",
    "5e-1",
    "255",
    "256",
    "32767",
    "32768",
    "-32768",
    "-32769",
    "65536",
    "2147483647",
    "2147483648",
    "-2147483649",
    "16777216",
    "16777217",
    "9007199254740992",
    "9007199254740993",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "18446744073709551615",
    "18446744073709551616",
    "1e19",
    "1e308",
    "1e309",
    "-1e309",
    "1e-400",
    "1e999999999",
    "1e-999999999",
    "79228162514264337593543950335",
    "79228162514264337593543950336",
    "340282366920938463463374607431768211456",
    "0.00000000000000000000000000001",
    "1e99999999999999999999",
];

/// Strings a column parser has to refuse or read exactly: empty, control and non-BMP text,
/// and near misses of each literal form.
pub const STRINGS: [&str; 79] = [
    "",
    " ",
    "\0",
    "a\0b",
    "\u{1f600}",
    "\u{10ffff}",
    "\u{fffd}",
    "\u{202e}abc",
    "id",
    "label",
    "depot.region",
    "depot",
    "depot.",
    ".region",
    "ID",
    " id",
    "1",
    "true",
    "null",
    "eq",
    "in",
    "asc",
    "desc",
    "ASC",
    "0x",
    "0X00",
    "0xzz",
    "0x0",
    "00ff",
    "base64:",
    "base64:====",
    "base64:AA==",
    "base64:AB==",
    "AAAA",
    "AA=A",
    "A",
    "2024-02-29",
    "2024-02-30",
    "2024-13-01",
    "0000-00-00",
    "-0001-01-01",
    "+2024-01-01",
    "2024-1-1",
    "\u{661}\u{669}\u{667}\u{660}-01-01",
    "2024-01-01T00:00:00Z",
    "2024-01-01T24:00:00Z",
    "2024-01-01T23:59:60Z",
    "2024-01-01T00:00:00+24:00",
    "2024-01-01T00:00:00.1234567Z",
    "2024-01-01T00:00:00.1234560Z",
    "2024-01-01t00:00:00z",
    "2024-01-01T00:00:00",
    "9999-12-31T23:59:59.999999-23:59",
    "0001-01-01T00:00:00+23:59",
    "2024-01-01T00:00:00.Z",
    "T",
    "00000000-0000-0000-0000-000000000000",
    "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
    "0000000000000000000000000000000g",
    "00000000+0000-0000-0000-000000000000",
    "\u{e9}0000000-0000-0000-0000-00000000000",
    "Quartz",
    "quartz",
    "Opal ",
    "NaN",
    "Infinity",
    "1e5",
    " 1 ",
    "+1",
    "1.",
    ".5",
    "range",
    "-0000-01-01",
    "-0001-01-01T00:00:00Z",
    "10000-01-01",
    "-001-01-01",
    "cafe",
    "base64:cafe",
    "q80=",
];

/// Tokens that are not JSON, or are JSON only by a lenient reading.
pub const BROKEN: [&str; 14] = [
    "",
    "NaN",
    "Infinity",
    "-Infinity",
    "01",
    "1.",
    ".5",
    "+1",
    "'x'",
    "\"\\ud800\"",
    "\"\\udc00\\ud800\"",
    "\"\\u12\"",
    "\"unterminated",
    "tru",
];

pub fn arb_number() -> BoxedStrategy<J> {
    prop_oneof![
        6 => prop::sample::select(NUMBERS.to_vec()).prop_map(J::num),
        2 => any::<i64>().prop_map(J::num),
        1 => any::<u64>().prop_map(J::num),
        1 => (-1000i32..1000, 0u32..4).prop_map(|(n, scale)| J::Num(format!("{}", f64::from(n) / 10f64.powi(scale as i32)))),
        1 => (1usize..400).prop_map(|zeros| J::Num(format!("1{}", "0".repeat(zeros)))),
    ]
    .boxed()
}

pub fn arb_string() -> BoxedStrategy<J> {
    prop_oneof![
        8 => prop::sample::select(STRINGS.to_vec()).prop_map(J::str),
        2 => any::<String>().prop_map(J::Str),
        1 => (1usize..2_000).prop_map(|len| J::Str("x".repeat(len))),
        1 => (1usize..40).prop_map(|len| J::Str("\u{1f600}".repeat(len))),
    ]
    .boxed()
}

pub fn arb_scalar() -> BoxedStrategy<J> {
    prop_oneof![
        1 => Just(J::Null),
        1 => any::<bool>().prop_map(J::Bool),
        4 => arb_number(),
        4 => arb_string(),
    ]
    .boxed()
}
