//! Python text forms the model-facing output keeps byte-identical.
//!
//! The rendered accessibility tree quotes titles and values with Python's
//! `repr()`, formats coordinates through `round(x, 1)` and float `repr`, and
//! app matching compares `str.casefold()` forms. These are the exact `CPython`
//! algorithms, with the Unicode data taken from the kernel's interpreter
//! ([`tables`]).

mod tables;

/// `repr(text)` for a Python `str`.
#[must_use]
pub fn repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        let code = u32::from(character);
        match character {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ if character == quote => {
                out.push('\\');
                out.push(character);
            }
            _ if code < 0x20 || code == 0x7F => push_escape(&mut out, 'x', code, 2),
            _ if code < 0x7F => out.push(character),
            _ if is_printable(code) => out.push(character),
            _ if code <= 0xFF => push_escape(&mut out, 'x', code, 2),
            _ if code <= 0xFFFF => push_escape(&mut out, 'u', code, 4),
            _ => push_escape(&mut out, 'U', code, 8),
        }
    }
    out.push(quote);
    out
}

/// `\\{kind}` plus `code` in `width` lowercase hex digits.
fn push_escape(out: &mut String, kind: char, code: u32, width: usize) {
    use std::fmt::Write;
    let _ = write!(out, "\\{kind}{code:0width$x}");
}

fn is_printable(code: u32) -> bool {
    tables::NON_PRINTABLE
        .binary_search_by(|&(start, end)| {
            if end < code {
                std::cmp::Ordering::Less
            } else if start > code {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_err()
}

/// `repr(value)` for a Python `float` (the shortest round-tripping digits,
/// positional between `1e-4` and `1e16`, scientific outside).
#[must_use]
pub fn repr_float(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_string();
    }
    // `{:e}` is Rust's shortest round-trip form: `-1.25e3`.
    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return scientific;
    };
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if (-4..16).contains(&exponent) {
        let point = exponent + 1;
        let body = if point <= 0 {
            let zeros = "0".repeat(usize::try_from(-point).unwrap_or_default());
            format!("0.{zeros}{digits}")
        } else {
            let point = usize::try_from(point).unwrap_or_default();
            if digits.len() <= point {
                format!("{digits}{}.0", "0".repeat(point - digits.len()))
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        };
        format!("{sign}{body}")
    } else {
        let (first, rest) = digits.split_at(1);
        let fraction = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        format!(
            "{sign}{first}{fraction}e{exponent_sign}{:02}",
            exponent.unsigned_abs()
        )
    }
}

/// Python's `round(value, 1)`: the correctly rounded one-decimal value
/// (ties to even on the exact binary value), back as a float.
#[must_use]
pub fn round1(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.1}").parse().unwrap_or(value)
}

/// Python's `f"{value:.0f}"`.
#[must_use]
pub fn fixed0(value: f64) -> String {
    format!("{value:.0}")
}

/// Python's `str.casefold()`.
#[must_use]
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match tables::CASEFOLD_EXCEPTIONS.binary_search_by_key(&character, |&(key, _)| key) {
            Ok(index) => out.push_str(tables::CASEFOLD_EXCEPTIONS[index].1),
            Err(_) => out.extend(character.to_lowercase()),
        }
    }
    out
}

/// Python's `a.casefold() == b.casefold()`.
#[must_use]
pub fn casefold_eq(left: &str, right: &str) -> bool {
    casefold(left) == casefold(right)
}

/// Python's `str(value)` for an `int` or `float` JSON number from the kernel.
#[must_use]
pub fn str_number(value: &serde_json::Number) -> String {
    if let Some(integer) = value.as_i64() {
        integer.to_string()
    } else if let Some(integer) = value.as_u64() {
        integer.to_string()
    } else {
        repr_float(value.as_f64().unwrap_or(f64::NAN))
    }
}
