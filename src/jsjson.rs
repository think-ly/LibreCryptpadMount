//! JSON written exactly the way CryptPad's JavaScript writes it, so edits
//! made here look the same as edits made in a browser
//!
//! - `sortify`: chainpad-listmap's serialisation of the drive object (compact
//!   `JSON.stringify` with object keys ordered: integer-looking keys first,
//!   numerically, then the others in JavaScript's default sort order, which
//!   compares UTF-16 code units)
//! - `string`: `JSON.stringify` of a string given as UTF-16 code units, which
//!   may hold lone surrogates (written as `\udxxx`, like JavaScript does)

use serde_json::Value;

/// Keys listmap treats as numbers (`/^(0|[1-9]\d*)$/`)
fn is_numeric_key(k: &str) -> bool {
    match k.as_bytes() {
        [] => false,
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => rest.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// `+key` for an integer-looking key is exact only below 2^53; beyond that
/// JavaScript would rewrite the key, which `sortify` can't reproduce
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// chainpad-listmap's `JSON.stringify(sortKeys(value))`. `None` if the
/// value holds something JavaScript would write differently (a number this
/// can't format like JavaScript, or an integer-looking key of 2^53 or more)
pub fn sortify(v: &Value) -> Option<String> {
    let mut out = String::new();
    write_value(v, &mut out)?;
    Some(out)
}

/// Where UTF-16 order and UTF-8 (byte) order start to differ: characters
/// from here on sort after surrogate pairs in bytes, but not in UTF-16
fn plain_order(k: &str) -> bool {
    k.is_ascii() || k.chars().all(|c| (c as u32) < 0xd800)
}

fn write_value(v: &Value, out: &mut String) -> Option<()> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number(n)?),
        Value::String(s) => string_utf8(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(x, out)?;
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            let mut first = true;
            let mut member = |k: &str, v: &Value, out: &mut String| {
                if !std::mem::take(&mut first) {
                    out.push(',');
                }
                string_utf8(k, out);
                out.push(':');
                write_value(v, out)
            };
            let mut numeric: Vec<(u64, &String, &Value)> = Vec::new();
            // The map may already be in the right order (it's sorted by bytes)
            let mut in_order = true;
            let mut last: Option<&str> = None;
            for (k, v) in o {
                if is_numeric_key(k) {
                    let n: u64 = k.parse().ok().filter(|n| *n <= MAX_SAFE_INTEGER)?;
                    numeric.push((n, k, v));
                } else {
                    in_order &= plain_order(k) && last.is_none_or(|l| l < k.as_str());
                    last = Some(k);
                }
            }
            numeric.sort_unstable_by_key(|(n, ..)| *n);
            let none = numeric.is_empty();
            for (_, k, v) in numeric {
                member(k, v, out)?;
            }
            let others = o.iter().filter(|(k, _)| none || !is_numeric_key(k));
            if in_order {
                for (k, v) in others {
                    member(k, v, out)?;
                }
            } else {
                let mut others: Vec<(Vec<u16>, &String, &Value)> =
                    others.map(|(k, v)| (k.encode_utf16().collect(), k, v)).collect();
                others.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                for (_, k, v) in others {
                    member(k, v, out)?;
                }
            }
            out.push('}');
        }
    }
    Some(())
}

/// `JSON.stringify(str)` for a Rust string (which can't hold lone surrogates)
pub fn string_utf8(s: &str, out: &mut String) {
    out.push('"');
    let mut from = 0;
    for (i, b) in s.bytes().enumerate() {
        if b >= 0x20 && b != b'"' && b != b'\\' {
            continue;
        }
        out.push_str(&s[from..i]);
        from = i + 1;
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b => out.push_str(&format!("\\u{b:04x}")),
        }
    }
    out.push_str(&s[from..]);
    out.push('"');
}

/// Numbers as JavaScript prints them, for the forms CryptPad documents use:
/// integers, and plain decimals. Anything else is refused
fn number(n: &serde_json::Number) -> Option<String> {
    if let Some(i) = n.as_i64() {
        return (i.unsigned_abs() <= MAX_SAFE_INTEGER).then(|| i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return (u <= MAX_SAFE_INTEGER).then(|| u.to_string());
    }
    let f = n.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    // Rust and JavaScript both print the shortest string that reads back as
    // the same number; they only differ in exponent notation, so refuse that
    let s = format!("{f}");
    let plain = s.bytes().all(|c| c.is_ascii_digit() || c == b'.' || c == b'-');
    (plain && (1e-6..1e21).contains(&f.abs())).then_some(s)
}

/// `JSON.stringify(str)` for UTF-16 code units
pub fn string(units: &[u16], out: &mut Vec<u16>) {
    out.push(b'"' as u16);
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        match u {
            0x22 => out.extend(utf16("\\\"")),
            0x5c => out.extend(utf16("\\\\")),
            0x08 => out.extend(utf16("\\b")),
            0x0c => out.extend(utf16("\\f")),
            0x0a => out.extend(utf16("\\n")),
            0x0d => out.extend(utf16("\\r")),
            0x09 => out.extend(utf16("\\t")),
            0..=0x1f => out.extend(utf16(&format!("\\u{u:04x}"))),
            0xd800..=0xdbff if units.get(i + 1).is_some_and(|n| (0xdc00..=0xdfff).contains(n)) => {
                out.push(u);
                out.push(units[i + 1]);
                i += 1;
            }
            // A lone surrogate
            0xd800..=0xdfff => out.extend(utf16(&format!("\\u{u:04x}"))),
            _ => out.push(u),
        }
        i += 1;
    }
    out.push(b'"' as u16);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_order_and_escapes() {
        let v: Value = serde_json::from_str(
            r#"{"b":1,"a":{"10":true,"9":null,"x":[1,"é\n"]},"B":"\u0001","Ä":2,"😀":3,"ｚ":4,"0":0}"#,
        )
        .unwrap();
        assert_eq!(
            sortify(&v).unwrap(),
            r#"{"0":0,"B":"\u0001","a":{"9":null,"10":true,"x":[1,"é\n"]},"b":1,"Ä":2,"😀":3,"ｚ":4}"#
        );
    }

    #[test]
    fn lone_surrogates() {
        let mut out = Vec::new();
        string(&[0x61, 0xd83d, 0x62, 0xde00], &mut out);
        assert_eq!(String::from_utf16(&out).unwrap(), r#""a\ud83db\ude00""#);
    }

    /// The quick way of writing strings gives what the UTF-16 one does, and
    /// keys outside the plain order still sort the way JavaScript does
    #[test]
    fn strings_and_unusual_keys() {
        for s in ["", "plain", "q\"b\\s/\u{8}\u{c}\n\r\t\u{1}\u{1f}\u{7f}", "é😀ｚ\n", "\\\\"] {
            let (mut quick, mut units) = (String::new(), Vec::new());
            string_utf8(s, &mut quick);
            string(&utf16(s), &mut units);
            assert_eq!(quick, String::from_utf16(&units).unwrap(), "{s:?}");
        }
        // U+FF5A sorts before U+1F600 in bytes, after it in UTF-16
        let v = serde_json::json!({"ｚ": 1, "😀": 2, "2": 3, "10": 4, "a": 5});
        assert_eq!(sortify(&v).unwrap(), r#"{"2":3,"10":4,"a":5,"😀":2,"ｚ":1}"#);
    }

    /// Vectors from chainpad-listmap's own Sortify, run in node:
    /// `CPM_SORTIFY_VECTORS=file.jsonl cargo test sortify_matches_listmap`
    #[test]
    fn sortify_matches_listmap() {
        let Some(path) = std::env::var_os("CPM_SORTIFY_VECTORS") else {
            return;
        };
        let text = std::fs::read_to_string(path).unwrap();
        let mut n = 0;
        for line in text.lines() {
            let case: Value = serde_json::from_str(line).unwrap();
            let input: Value = serde_json::from_str(case["input"].as_str().unwrap()).unwrap();
            assert_eq!(sortify(&input).as_deref(), case["expected"].as_str(), "{line}");
            n += 1;
        }
        assert!(n > 0);
    }

    #[test]
    fn refuses_what_javascript_writes_differently() {
        assert!(sortify(&serde_json::json!({"99999999999999999999": 1})).is_none());
        assert!(sortify(&serde_json::json!(1e21)).is_none());
        assert_eq!(sortify(&serde_json::json!(1.5)).unwrap(), "1.5");
    }
}
