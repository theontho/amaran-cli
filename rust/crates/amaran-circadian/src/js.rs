//! Small helpers that reproduce JavaScript number semantics exactly, so results match the TypeScript implementation
//! bit for bit (rounding, `toFixed`, `String(number)`, `parseInt`/`parseFloat`, `Number(string)`).
//!
//! Transcendental functions: `sin`/`cos`/`atan2`/... go through the `libm` crate (musl/FreeBSD msun, fdlibm lineage)
//! and `pow` through the platform `powf`; measured against Node this combination gave the fewest last-bit
//! differences (V8 itself uses glibc-derived trig, so a handful of 1-ulp differences remain; they never changed a
//! rounded CCT/intensity/lux value in the golden vectors).

/// `Math.round`: round half towards positive infinity.
pub fn round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// `Math.min(hi, Math.max(lo, v))` with JavaScript NaN propagation.
pub fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    min(hi, max(lo, v))
}

/// `Math.min` for two numbers (NaN propagates, unlike `f64::min`).
pub fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else {
        b
    }
}

/// `Math.max` for two numbers (NaN propagates, unlike `f64::max`).
pub fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else {
        b
    }
}

pub fn sin(x: f64) -> f64 {
    libm::sin(x)
}
pub fn cos(x: f64) -> f64 {
    libm::cos(x)
}
pub fn tan(x: f64) -> f64 {
    libm::tan(x)
}
pub fn asin(x: f64) -> f64 {
    libm::asin(x)
}
pub fn acos(x: f64) -> f64 {
    libm::acos(x)
}
pub fn atan2(y: f64, x: f64) -> f64 {
    libm::atan2(y, x)
}
pub fn exp(x: f64) -> f64 {
    libm::exp(x)
}
pub fn pow(x: f64, y: f64) -> f64 {
    x.powf(y)
}

/// `new Date(ms).getTime()` for a fractional time value: JavaScript truncates towards zero (TimeClip).
pub fn time_clip(ms: f64) -> Option<i64> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        None
    } else {
        Some(ms.trunc() as i64)
    }
}

/// `String(x)` / template-literal formatting of a number.
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if x == 0.0 {
        return "0".into();
    }
    let abs = x.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{x}");
    }
    let s = format!("{x:e}");
    match s.split_once('e') {
        Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
        _ => s,
    }
}

/// `Number.prototype.toFixed(digits)`: exact decimal expansion, ties rounded away from zero.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return number_to_string(x);
    }
    let negative = x < 0.0;
    // Rust prints the exact binary value when given enough digits; 1100 covers every f64.
    let exact = format!("{:.1100}", x.abs());
    let (int_part, frac_part) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut digits_vec: Vec<u8> = int_part
        .bytes()
        .chain(frac_part.bytes().take(digits))
        .collect();
    let rest = &frac_part[digits.min(frac_part.len())..];
    let round_up = rest.as_bytes().first().is_some_and(|&d| d >= b'5');
    if round_up {
        let mut i = digits_vec.len();
        loop {
            if i == 0 {
                digits_vec.insert(0, b'1');
                break;
            }
            i -= 1;
            if digits_vec[i] == b'9' {
                digits_vec[i] = b'0';
            } else {
                digits_vec[i] += 1;
                break;
            }
        }
    }
    let int_len = digits_vec.len() - digits;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(&digits_vec[..int_len]).unwrap_or("0"));
    if digits > 0 {
        out.push('.');
        out.push_str(std::str::from_utf8(&digits_vec[int_len..]).unwrap_or(""));
    }
    out
}

fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

/// `String.prototype.trim`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// `parseInt(s, 10)`: leading whitespace, optional sign, then as many decimal digits as possible.
pub fn parse_int(s: &str) -> f64 {
    let s = s.trim_start_matches(is_js_whitespace);
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'-') => (-1.0, &s[1..]),
        Some(b'+') => (1.0, &s[1..]),
        _ => (1.0, s),
    };
    let digits: &str = &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()];
    if digits.is_empty() {
        return f64::NAN;
    }
    sign * digits.parse::<f64>().unwrap_or(f64::NAN)
}

/// Length of the longest prefix of `s` that is a JavaScript `StrDecimalLiteral` (without sign/Infinity).
fn decimal_prefix_len(s: &str) -> usize {
    let b = s.as_bytes();
    let mut i = 0;
    let int_digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    i += int_digits;
    let mut frac_digits = 0;
    if b.get(i) == Some(&b'.') {
        frac_digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if int_digits > 0 || frac_digits > 0 {
            i += 1 + frac_digits;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return 0;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp_digits = b[j.min(b.len())..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if exp_digits > 0 {
            i = j + exp_digits;
        }
    }
    i
}

fn parse_decimal(s: &str) -> f64 {
    // Rust's parser accepts the forms JavaScript does here ("5.", ".5", "1e3"), except a bare trailing dot.
    let s = s.strip_suffix('.').unwrap_or(s);
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// `parseFloat(s)`.
pub fn parse_float(s: &str) -> f64 {
    let s = s.trim_start_matches(is_js_whitespace);
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'-') => (-1.0, &s[1..]),
        Some(b'+') => (1.0, &s[1..]),
        _ => (1.0, s),
    };
    if rest.starts_with("Infinity") {
        return sign * f64::INFINITY;
    }
    let len = decimal_prefix_len(rest);
    if len == 0 {
        return f64::NAN;
    }
    sign * parse_decimal(&rest[..len])
}

/// `Number(s)` for a string.
pub fn number_from_str(s: &str) -> f64 {
    let t = trim(s);
    if t.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = t.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| {
                acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    let (sign, rest) = match t.as_bytes().first() {
        Some(b'-') => (-1.0, &t[1..]),
        Some(b'+') => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    if rest == "Infinity" {
        return sign * f64::INFINITY;
    }
    if decimal_prefix_len(rest) != rest.len() {
        return f64::NAN;
    }
    sign * parse_decimal(rest)
}

/// `String.prototype.padEnd(width)` with spaces (counting UTF-16 code units like JavaScript).
pub fn pad_end(s: &str, width: usize) -> String {
    let len: usize = s.chars().map(char::len_utf16).sum();
    let mut out = s.to_string();
    for _ in len..width {
        out.push(' ');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_matches_math_round() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(0.499_999_999_999_999_94), 0.0);
        assert_eq!(round(1.4), 1.0);
    }

    #[test]
    fn to_fixed_matches_js() {
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(0.5, 0), "1");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(99.95, 1), "100.0");
        assert_eq!(to_fixed(5.0, 1), "5.0");
        assert_eq!(to_fixed(-0.04, 1), "-0.0");
        assert_eq!(to_fixed(-1.25, 1), "-1.3");
    }

    #[test]
    fn number_formatting_matches_js() {
        assert_eq!(number_to_string(40.7128), "40.7128");
        assert_eq!(number_to_string(-74.0), "-74");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1.5e-7), "1.5e-7");
        assert_eq!(number_to_string(-0.0), "0");
    }

    #[test]
    fn parsing_matches_js() {
        assert_eq!(parse_int(" 2700abc"), 2700.0);
        assert_eq!(parse_int("27.9"), 27.0);
        assert!(parse_int("abc").is_nan());
        assert_eq!(parse_float("8000xyz"), 8000.0);
        assert_eq!(parse_float("1e3"), 1000.0);
        assert_eq!(parse_float("5."), 5.0);
        assert_eq!(parse_float(".5"), 0.5);
        assert_eq!(parse_float("Infinity"), f64::INFINITY);
        assert!(parse_float(".").is_nan());
        assert_eq!(number_from_str(" 12 "), 12.0);
        assert_eq!(number_from_str(""), 0.0);
        assert_eq!(number_from_str("0x10"), 16.0);
        assert!(number_from_str("12a").is_nan());
    }
}
