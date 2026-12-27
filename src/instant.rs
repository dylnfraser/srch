use std::time::{SystemTime, UNIX_EPOCH};

use crate::types::InstantAnswer;

/// Evaluate fast, zero-network local instant answers (< 50µs):
/// - Arithmetic expressions (`24 * 365`, `(100 + 50) / 3`, `2^16`)
/// - Unit conversions (`100 km to mi`, `72 f to c`, `16 gb to mb`)
/// - Hex/binary/decimal conversions (`0xff`, `0b101010`)
/// - Unix timestamps (`unix now`, `timestamp 1700000000`)
pub fn evaluate(raw_query: &str) -> Option<InstantAnswer> {
    let q = raw_query.trim();
    if q.is_empty() || q.len() > 160 {
        return None;
    }

    if let Some(ans) = eval_timestamp(q) {
        return Some(ans);
    }
    if let Some(ans) = eval_radix(q) {
        return Some(ans);
    }
    if let Some(ans) = eval_unit_conversion(q) {
        return Some(ans);
    }
    if let Some(ans) = eval_math(q) {
        return Some(ans);
    }

    None
}

fn eval_timestamp(q: &str) -> Option<InstantAnswer> {
    let lower = q.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "unix" | "unix now" | "epoch" | "epoch now" | "timestamp" | "timestamp now"
    ) {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        return Some(InstantAnswer {
            kind: "timestamp".to_string(),
            title: "Current Unix Timestamp".to_string(),
            value: format!("{secs} ({})", format_utc_timestamp(secs as i64)),
        });
    }

    let rest = lower
        .strip_prefix("timestamp ")
        .or_else(|| lower.strip_prefix("unix "))
        .or_else(|| lower.strip_prefix("epoch "))?;
    let raw_num: i64 = rest.trim().parse().ok()?;
    // Auto-detect milliseconds vs seconds.
    let secs = if raw_num.abs() > 10_000_000_000 {
        raw_num / 1000
    } else {
        raw_num
    };
    Some(InstantAnswer {
        kind: "timestamp".to_string(),
        title: format!("Unix Timestamp {raw_num}"),
        value: format_utc_timestamp(secs),
    })
}

/// Howard Hinnant's civil-from-days algorithm (zero external deps).
fn format_utc_timestamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn eval_radix(q: &str) -> Option<InstantAnswer> {
    let trimmed = q.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        && !hex.is_empty()
        && let Ok(val) = u128::from_str_radix(hex, 16)
    {
        return Some(InstantAnswer {
            kind: "radix".to_string(),
            title: trimmed.to_string(),
            value: format!("dec: {val} | bin: 0b{val:b}"),
        });
    }
    if let Some(bin) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
        && !bin.is_empty()
        && let Ok(val) = u128::from_str_radix(bin, 2)
    {
        return Some(InstantAnswer {
            kind: "radix".to_string(),
            title: trimmed.to_string(),
            value: format!("dec: {val} | hex: 0x{val:x}"),
        });
    }
    None
}

fn eval_unit_conversion(q: &str) -> Option<InstantAnswer> {
    let lower = q.to_ascii_lowercase();
    let (lhs, rhs) = lower
        .split_once(" to ")
        .or_else(|| lower.split_once(" in "))?;
    let rhs_unit = rhs.trim();
    if rhs_unit.is_empty() || rhs_unit.contains(' ') {
        return None;
    }

    let lhs_trimmed = lhs.trim();
    // Support both "100 km" and "100km".
    let split_idx = lhs_trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-' && c != '+')?;
    let num_str = lhs_trimmed[..split_idx].trim();
    let lhs_unit = lhs_trimmed[split_idx..].trim();
    if num_str.is_empty() || lhs_unit.is_empty() || lhs_unit.contains(' ') {
        return None;
    }

    let value: f64 = num_str.parse().ok()?;
    let converted = convert_units(value, lhs_unit, rhs_unit)?;

    Some(InstantAnswer {
        kind: "conversion".to_string(),
        title: format!("{value} {lhs_unit} to {rhs_unit}"),
        value: format!("{} {rhs_unit}", format_number(converted)),
    })
}

fn convert_units(val: f64, from: &str, to: &str) -> Option<f64> {
    // Temperature
    if let (Some(c_val), Some(res)) = (to_celsius(val, from), from_celsius_fn(to)) {
        return Some(res(c_val));
    }
    // Length (meters)
    if let (Some(f), Some(t)) = (length_to_m(from), length_to_m(to)) {
        return Some(val * f / t);
    }
    // Mass (grams)
    if let (Some(f), Some(t)) = (mass_to_g(from), mass_to_g(to)) {
        return Some(val * f / t);
    }
    // Digital storage (bytes)
    if let (Some(f), Some(t)) = (data_to_bytes(from), data_to_bytes(to)) {
        return Some(val * f / t);
    }
    None
}

fn to_celsius(val: f64, unit: &str) -> Option<f64> {
    match unit {
        "c" | "celsius" => Some(val),
        "f" | "fahrenheit" => Some((val - 32.0) * 5.0 / 9.0),
        "k" | "kelvin" => Some(val - 273.15),
        _ => None,
    }
}

fn from_celsius_fn(unit: &str) -> Option<fn(f64) -> f64> {
    match unit {
        "c" | "celsius" => Some(|c| c),
        "f" | "fahrenheit" => Some(|c| c * 9.0 / 5.0 + 32.0),
        "k" | "kelvin" => Some(|c| c + 273.15),
        _ => None,
    }
}

fn length_to_m(unit: &str) -> Option<f64> {
    match unit {
        "mm" => Some(0.001),
        "cm" => Some(0.01),
        "m" | "meter" | "meters" => Some(1.0),
        "km" | "kilometer" | "kilometers" => Some(1000.0),
        "in" | "inch" | "inches" => Some(0.0254),
        "ft" | "foot" | "feet" => Some(0.3048),
        "yd" | "yard" | "yards" => Some(0.9144),
        "mi" | "mile" | "miles" => Some(1609.344),
        _ => None,
    }
}

fn mass_to_g(unit: &str) -> Option<f64> {
    match unit {
        "mg" => Some(0.001),
        "g" | "gram" | "grams" => Some(1.0),
        "kg" | "kilogram" | "kilograms" => Some(1000.0),
        "oz" | "ounce" | "ounces" => Some(28.349523125),
        "lb" | "lbs" | "pound" | "pounds" => Some(453.59237),
        _ => None,
    }
}

fn data_to_bytes(unit: &str) -> Option<f64> {
    match unit {
        "b" | "byte" | "bytes" => Some(1.0),
        "kb" => Some(1_000.0),
        "mb" => Some(1_000_000.0),
        "gb" => Some(1_000_000_000.0),
        "tb" => Some(1_000_000_000_000.0),
        "kib" => Some(1024.0),
        "mib" => Some(1024.0 * 1024.0),
        "gib" => Some(1024.0 * 1024.0 * 1024.0),
        "tib" => Some(1024.0 * 1024.0 * 1024.0 * 1024.0),
        _ => None,
    }
}

fn eval_math(q: &str) -> Option<InstantAnswer> {
    // Must contain at least one operator and only math characters so plain numbers don't trigger.
    let mut has_op = false;
    let mut has_digit = false;
    for b in q.bytes() {
        match b {
            b'0'..=b'9' => has_digit = true,
            b'+' | b'-' | b'*' | b'/' | b'%' | b'^' => has_op = true,
            b'(' | b')' | b'.' | b' ' => {}
            _ => return None,
        }
    }
    if !has_op || !has_digit {
        return None;
    }

    let mut parser = MathParser {
        bytes: q.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_expr()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() || !val.is_finite() {
        return None;
    }

    Some(InstantAnswer {
        kind: "calculator".to_string(),
        title: q.to_string(),
        value: format_number(val),
    })
}

struct MathParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> MathParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos] == b' ' {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut lhs = self.parse_term()?;
        while let Some(op) = self.peek() {
            match op {
                b'+' => {
                    self.pos += 1;
                    lhs += self.parse_term()?;
                }
                b'-' => {
                    self.pos += 1;
                    lhs -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut lhs = self.parse_power()?;
        while let Some(op) = self.peek() {
            match op {
                b'*' => {
                    self.pos += 1;
                    lhs *= self.parse_power()?;
                }
                b'/' => {
                    self.pos += 1;
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs /= rhs;
                }
                b'%' => {
                    self.pos += 1;
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_unary()?;
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exp = self.parse_power()?;
            return Some(base.powf(exp));
        }
        Some(base)
    }

    fn parse_unary(&mut self) -> Option<f64> {
        match self.peek()? {
            b'-' => {
                self.pos += 1;
                Some(-self.parse_unary()?)
            }
            b'+' => {
                self.pos += 1;
                self.parse_unary()
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Option<f64> {
        if self.peek()? == b'(' {
            self.pos += 1;
            let val = self.parse_expr()?;
            if self.peek() != Some(b')') {
                return None;
            }
            self.pos += 1;
            return Some(val);
        }

        let start = self.pos;
        let mut seen_dot = false;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'0'..=b'9' => self.pos += 1,
                b'.' if !seen_dot => {
                    seen_dot = true;
                    self.pos += 1;
                }
                _ => break,
            }
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<f64>()
            .ok()
    }
}

fn format_number(val: f64) -> String {
    if (val - val.round()).abs() < 1e-9 && val.abs() < 1e15 {
        format!("{}", val.round() as i64)
    } else {
        let s = format!("{val:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_math_and_conversions() {
        assert_eq!(evaluate("24 * 365").unwrap().value, "8760");
        assert_eq!(evaluate("(100 + 50) / 3").unwrap().value, "50");
        assert_eq!(evaluate("2^16").unwrap().value, "65536");
        assert_eq!(evaluate("72 f to c").unwrap().value, "22.222222 c");
        assert_eq!(evaluate("100 km to mi").unwrap().value, "62.137119 mi");
        assert_eq!(evaluate("0xff").unwrap().value, "dec: 255 | bin: 0b11111111");
        assert_eq!(
            evaluate("timestamp 1700000000").unwrap().value,
            "2023-11-14T22:13:20Z"
        );
        assert!(evaluate("rust programming language").is_none());
    }
}
