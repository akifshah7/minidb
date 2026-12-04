//! SQL values and the rules for converting, comparing and printing them.
//!
//! minidb follows SQLite's typing model: every value carries its own type
//! (NULL, INTEGER, REAL, TEXT or BLOB) and a column only has an *affinity*,
//! a preferred type that values are nudged towards when they are stored.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// The preferred storage type of a column, derived from its declared type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affinity {
    /// No preference: values are stored exactly as given.
    Blob,
    Text,
    Numeric,
    Integer,
    Real,
}

impl Affinity {
    /// SQLite's rules for turning a declared type name into an affinity.
    pub fn from_type_name(decl: Option<&str>) -> Affinity {
        let Some(decl) = decl else { return Affinity::Blob };
        let upper = decl.to_ascii_uppercase();
        if upper.contains("INT") {
            Affinity::Integer
        } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
            Affinity::Text
        } else if upper.contains("BLOB") {
            Affinity::Blob
        } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
            Affinity::Real
        } else {
            Affinity::Numeric
        }
    }

    /// SQLite's guess at how much room a column of this declared type
    /// takes, where a whole number is 1 and `TEXT` is 5. The planner uses
    /// it to tell a narrow index from a wide one.
    pub fn width_of_type_name(decl: Option<&str>) -> u32 {
        let Some(decl) = decl else { return 1 };
        if !matches!(Affinity::from_type_name(Some(decl)), Affinity::Text | Affinity::Blob) {
            return 1;
        }
        let upper = decl.to_ascii_uppercase();
        // `VARCHAR(20)` and `BLOB(20)` say how long; otherwise assume 16.
        let length = match upper.find("CHAR").or_else(|| upper.find("BLOB(")) {
            None => 16,
            Some(at) => upper[at..]
                .split(|c: char| !c.is_ascii_digit())
                .find(|digits| !digits.is_empty())
                .map_or(0, |digits| digits.parse().unwrap_or(u32::MAX)),
        };
        (length / 4 + 1).min(255)
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Affinity::Numeric | Affinity::Integer | Affinity::Real)
    }
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn from_bool(b: bool) -> Value {
        Value::Integer(b as i64)
    }

    /// The name `typeof()` reports.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Integer(_) => "integer",
            Value::Real(_) => "real",
            Value::Text(_) => "text",
            Value::Blob(_) => "blob",
        }
    }

    /// The value as text, the way it is printed and concatenated.
    /// NULL has no text form and gives `None`.
    pub fn to_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Integer(i) => Some(i.to_string()),
            Value::Real(r) => Some(format_real(*r)),
            Value::Text(s) => Some(s.clone()),
            Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
        }
    }

    /// The bytes written to the terminal for this value. NULL prints as
    /// nothing. Like sqlite3, output stops at the first zero byte.
    pub fn output_bytes(&self) -> Vec<u8> {
        let mut bytes = match self {
            Value::Null => Vec::new(),
            Value::Blob(b) => b.clone(),
            other => other.to_text().unwrap_or_default().into_bytes(),
        };
        if let Some(nul) = bytes.iter().position(|b| *b == 0) {
            bytes.truncate(nul);
        }
        bytes
    }

    /// The value as a number for arithmetic: an INTEGER or a REAL. Text is
    /// read as far as it looks like a number (`'12abc'` is 12, `'abc'` is 0).
    /// NULL stays NULL.
    pub fn to_numeric(&self) -> Value {
        match self {
            Value::Null => Value::Null,
            Value::Integer(_) | Value::Real(_) => self.clone(),
            Value::Text(s) => numeric_prefix(s),
            Value::Blob(b) => numeric_prefix(&String::from_utf8_lossy(b)),
        }
    }

    /// The value as a whole number, the way `%` reads its operands: reals
    /// are cut off at the decimal point and text is read up to its first
    /// non-digit (so `'1e3'` is 1, where `to_numeric` would say 1000.0).
    pub fn to_integer(&self) -> i64 {
        match self {
            Value::Null => 0,
            Value::Integer(i) => *i,
            Value::Real(r) => *r as i64,
            Value::Text(s) => integer_prefix(s),
            Value::Blob(b) => integer_prefix(&String::from_utf8_lossy(b)),
        }
    }

    pub fn as_f64(&self) -> f64 {
        match self.to_numeric() {
            Value::Integer(i) => i as f64,
            Value::Real(r) => r,
            _ => 0.0,
        }
    }

    /// SQL truth: `Some(true)`, `Some(false)`, or `None` for NULL (unknown).
    pub fn truth(&self) -> Option<bool> {
        match self.to_numeric() {
            Value::Null => None,
            Value::Integer(i) => Some(i != 0),
            Value::Real(r) => Some(r != 0.0),
            _ => Some(false),
        }
    }

    /// Convert the value the way a column with this affinity stores it.
    pub fn apply_affinity(self, affinity: Affinity) -> Value {
        match affinity {
            Affinity::Blob => self,
            Affinity::Text => match self {
                Value::Integer(_) | Value::Real(_) => Value::Text(self.to_text().unwrap()),
                other => other,
            },
            Affinity::Numeric | Affinity::Integer => match self {
                Value::Text(s) => match numeric_exact(&s) {
                    Some(Value::Real(r)) => real_to_integer_if_exact(r),
                    Some(v) => v,
                    None => Value::Text(s),
                },
                Value::Real(r) => real_to_integer_if_exact(r),
                other => other,
            },
            Affinity::Real => match self {
                Value::Text(s) => match numeric_exact(&s) {
                    Some(Value::Integer(i)) => Value::Real(i as f64),
                    Some(v) => v,
                    None => Value::Text(s),
                },
                Value::Integer(i) => Value::Real(i as f64),
                other => other,
            },
        }
    }

    /// Convert an operand before a comparison. Weaker than `apply_affinity`:
    /// text that looks like a number becomes that number (numeric affinity),
    /// or numbers become text (text affinity); nothing else changes.
    pub fn apply_comparison_affinity(self, affinity: Affinity) -> Value {
        match affinity {
            Affinity::Blob => self,
            Affinity::Text => self.apply_affinity(Affinity::Text),
            _ => match self {
                Value::Text(s) => numeric_exact(&s).unwrap_or(Value::Text(s)),
                other => other,
            },
        }
    }
}

/// A REAL that holds a whole number becomes an INTEGER, if it fits.
fn real_to_integer_if_exact(r: f64) -> Value {
    let i = r as i64; // saturates at the i64 limits
    if i as f64 == r && i > i64::MIN && i < i64::MAX {
        Value::Integer(i)
    } else {
        Value::Real(r)
    }
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Length of the longest prefix of `s` that is a decimal number, and whether
/// that number has a fraction or exponent. `(0, false)` if `s` does not start
/// with a number.
fn scan_number(s: &[u8]) -> (usize, bool) {
    let mut i = 0;
    if matches!(s.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let int_start = i;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - int_start;
    let mut is_real = false;
    if i < s.len() && s[i] == b'.' {
        let frac_start = i + 1;
        let mut j = frac_start;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
        }
        if digits + (j - frac_start) > 0 {
            digits += j - frac_start;
            is_real = true;
            i = j;
        }
    }
    if digits == 0 {
        return (0, false);
    }
    if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
        let mut j = i + 1;
        if matches!(s.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp_start = j;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            is_real = true;
            i = j;
        }
    }
    (i, is_real)
}

fn parse_scanned(text: &str, is_real: bool) -> Value {
    if !is_real
        && let Ok(i) = text.parse::<i64>() {
            return Value::Integer(i);
        }
    Value::Real(text.parse::<f64>().unwrap_or(0.0))
}

/// Read the whole number at the start of `s`: optional sign, then digits.
/// Too many digits gives the largest (or smallest) integer.
fn integer_prefix(s: &str) -> i64 {
    let trimmed = s.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let mut value: i64 = 0;
    for d in digits.bytes().take_while(u8::is_ascii_digit) {
        let d = (d - b'0') as i64;
        let next = value.checked_mul(10).and_then(|v| if negative { v.checked_sub(d) } else { v.checked_add(d) });
        match next {
            Some(v) => value = v,
            None => return if negative { i64::MIN } else { i64::MAX },
        }
    }
    value
}

/// Read the number at the start of `s`, ignoring anything after it.
fn numeric_prefix(s: &str) -> Value {
    let trimmed = s.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let (len, is_real) = scan_number(trimmed.as_bytes());
    if len == 0 {
        return Value::Integer(0);
    }
    parse_scanned(&trimmed[..len], is_real)
}

/// Read `s` as a number only if the whole string is one (surrounding
/// whitespace allowed).
fn numeric_exact(s: &str) -> Option<Value> {
    let trimmed = s.trim_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let (len, is_real) = scan_number(trimmed.as_bytes());
    if len == 0 || len != trimmed.len() {
        return None;
    }
    Some(parse_scanned(trimmed, is_real))
}

/// Compare an integer with a real exactly, without rounding the integer.
fn compare_int_real(i: i64, r: f64) -> Ordering {
    if r < -9223372036854775808.0 {
        return Ordering::Greater;
    }
    if r >= 9223372036854775808.0 {
        return Ordering::Less;
    }
    let truncated = r as i64;
    match i.cmp(&truncated) {
        Ordering::Equal => (i as f64).partial_cmp(&r).unwrap_or(Ordering::Equal),
        other => other,
    }
}

/// The total order SQLite sorts by: NULL, then numbers, then text (byte
/// order), then blobs. Integers and reals compare by numeric value.
pub fn compare(a: &Value, b: &Value) -> Ordering {
    use Value::*;
    match (a, b) {
        (Null, Null) => Ordering::Equal,
        (Null, _) => Ordering::Less,
        (_, Null) => Ordering::Greater,
        (Integer(x), Integer(y)) => x.cmp(y),
        (Real(x), Real(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (Integer(x), Real(y)) => compare_int_real(*x, *y),
        (Real(x), Integer(y)) => compare_int_real(*y, *x).reverse(),
        (Integer(_) | Real(_), _) => Ordering::Less,
        (_, Integer(_) | Real(_)) => Ordering::Greater,
        (Text(x), Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Text(_), Blob(_)) => Ordering::Less,
        (Blob(_), Text(_)) => Ordering::Greater,
        (Blob(x), Blob(y)) => x.cmp(y),
    }
}

/// A value usable as a key in an ordered map, ordered by [`compare`].
#[derive(Debug, Clone)]
pub struct Key(pub Value);

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        compare(&self.0, &other.0) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Key) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Key) -> Ordering {
        compare(&self.0, &other.0)
    }
}

/// The 15 significant decimal digits of a positive, finite `f` (trailing
/// zeros dropped) and its decimal exponent, so that `f` is about
/// `d.dddd × 10^exp`.
fn significant_digits(f: f64) -> (String, i32) {
    let split = |sci: String| -> (String, i32) {
        let (mantissa, exp) = sci.split_once('e').unwrap();
        (mantissa.chars().filter(|c| *c != '.').collect(), exp.parse().unwrap())
    };
    let (mut digits, mut exp) = split(format!("{:.14e}", f));

    // Rust rounds a value lying exactly halfway between two 15-digit numbers
    // to the even one; sqlite3 always rounds it up. Find that case by
    // looking at 16 digits: a halfway value is exactly those digits, ending
    // in 5.
    let (digits16, exp16) = split(format!("{:.15e}", f));
    let as_integer: u64 = digits16.parse().unwrap();
    if as_integer % 10 == 5 && is_exactly(f, as_integer, exp16 - 15) {
        let rounded_up = as_integer / 10 + 1;
        (digits, exp) = if rounded_up == 1_000_000_000_000_000 {
            ("1".to_string(), exp16 + 1)
        } else {
            (rounded_up.to_string(), exp16)
        };
    }

    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    (digits, exp)
}

/// Is `f` exactly equal to `digits × 10^pow10`? Done in integer arithmetic,
/// since asking the question in floating point would round the answer away.
fn is_exactly(f: f64, digits: u64, pow10: i32) -> bool {
    // Take the float apart: f = mantissa × 2^exp2, exactly.
    let bits = f.to_bits();
    let raw_exp = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1u64 << 52) - 1);
    let (mantissa, exp2) =
        if raw_exp == 0 { (fraction, -1074) } else { (fraction | (1u64 << 52), raw_exp - 1075) };

    // Since 10^n = 2^n × 5^n, the question becomes
    //   mantissa × 2^(exp2 - pow10) == digits × 5^pow10
    // with the power of five moved to the left side when pow10 is negative.
    // If anything overflows 128 bits the two sides cannot be equal.
    let Some(five_power) = 5u128.checked_pow(pow10.unsigned_abs()) else { return false };
    let (left, right) = (mantissa as u128, digits as u128);
    let (left, right) = if pow10 >= 0 {
        (Some(left), right.checked_mul(five_power))
    } else {
        (left.checked_mul(five_power), Some(right))
    };
    let (Some(left), Some(right)) = (left, right) else { return false };
    let shift = exp2 - pow10;
    let (small, big, shift) =
        if shift >= 0 { (left, right, shift as u32) } else { (right, left, shift.unsigned_abs()) };
    shift < 128 && shift <= small.leading_zeros() && small << shift == big
}

/// Print a real the way sqlite3 does: 15 significant digits, always with a
/// decimal point, switching to exponent form for very large or small values.
pub fn format_real(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Inf".to_string() } else { "-Inf".to_string() };
    }
    if f == 0.0 {
        return "0.0".to_string();
    }
    let (digits, exp) = significant_digits(f.abs());

    let mut out = String::new();
    if f < 0.0 {
        out.push('-');
    }
    if !(-4..15).contains(&exp) {
        out.push_str(&digits[..1]);
        out.push('.');
        out.push_str(if digits.len() > 1 { &digits[1..] } else { "0" });
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.abs()));
    } else if exp >= 0 {
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            out.push_str(&digits);
            out.push_str(&"0".repeat(int_len - digits.len()));
            out.push_str(".0");
        } else {
            out.push_str(&digits[..int_len]);
            out.push('.');
            out.push_str(&digits[int_len..]);
        }
    } else {
        out.push_str("0.");
        out.push_str(&"0".repeat((-exp - 1) as usize));
        out.push_str(&digits);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reals_print_like_sqlite() {
        let cases = [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (-0.0, "0.0"),
            (1e20, "1.0e+20"),
            (1.5e-7, "1.5e-07"),
            (-1e-5, "-1.0e-05"),
            (0.0001, "0.0001"),
            (std::f64::consts::PI, "3.14159265358979"),
            (1e14, "100000000000000.0"),
            (1e15, "1.0e+15"),
            (123456789012345678.0, "1.23456789012346e+17"),
            (2.0 / 3.0, "0.666666666666667"),
            (999999999999999.9, "1.0e+15"),
            (5e-324, "4.94065645841247e-324"),
            // Exactly halfway between two 15-digit values: rounds up.
            (1e14 + 0.5, "100000000000001.0"),
            (1234567890123.125, "1234567890123.13"),
            (1000000000000005.0, "1.00000000000001e+15"),
            (10000000000000050.0, "1.00000000000001e+16"),
            (123456789012344.5, "123456789012345.0"),
            (999999999999999.5, "1.0e+15"),
            (2.2250738585072014e-308, "2.2250738585072e-308"),
            (f64::INFINITY, "Inf"),
            (f64::NEG_INFINITY, "-Inf"),
        ];
        for (input, expected) in cases {
            assert_eq!(format_real(input), expected, "formatting {input:e}");
        }
    }

    #[test]
    fn text_reads_as_number_prefix() {
        assert_eq!(numeric_prefix("12abc"), Value::Integer(12));
        assert_eq!(numeric_prefix("abc"), Value::Integer(0));
        assert_eq!(numeric_prefix("  -3.5e2x"), Value::Real(-350.0));
        assert_eq!(numeric_prefix("1e"), Value::Integer(1));
        assert_eq!(numeric_prefix(".5"), Value::Real(0.5));
        assert_eq!(numeric_prefix("5."), Value::Real(5.0));
        assert_eq!(numeric_prefix("."), Value::Integer(0));
        assert_eq!(numeric_prefix("99999999999999999999"), Value::Real(1e20));
    }

    #[test]
    fn whole_text_reads_as_number() {
        assert_eq!(numeric_exact(" 42 "), Some(Value::Integer(42)));
        assert_eq!(numeric_exact("4.0"), Some(Value::Real(4.0)));
        assert_eq!(numeric_exact("42x"), None);
        assert_eq!(numeric_exact(""), None);
        assert_eq!(numeric_exact("inf"), None);
    }

    #[test]
    fn affinity_from_declared_type() {
        assert_eq!(Affinity::from_type_name(Some("BIGINT")), Affinity::Integer);
        assert_eq!(Affinity::from_type_name(Some("varchar(20)")), Affinity::Text);
        assert_eq!(Affinity::from_type_name(Some("double precision")), Affinity::Real);
        assert_eq!(Affinity::from_type_name(Some("decimal(10,2)")), Affinity::Numeric);
        assert_eq!(Affinity::from_type_name(None), Affinity::Blob);
    }

    #[test]
    fn storing_applies_affinity() {
        let int = Affinity::Integer;
        assert_eq!(Value::Text("7".into()).apply_affinity(int), Value::Integer(7));
        assert_eq!(Value::Text("7.0".into()).apply_affinity(int), Value::Integer(7));
        assert_eq!(Value::Text("7.5".into()).apply_affinity(int), Value::Real(7.5));
        assert_eq!(Value::Text("x".into()).apply_affinity(int), Value::Text("x".into()));
        assert_eq!(Value::Real(3.0).apply_affinity(int), Value::Integer(3));
        assert_eq!(Value::Integer(3).apply_affinity(Affinity::Real), Value::Real(3.0));
        assert_eq!(Value::Integer(3).apply_affinity(Affinity::Text), Value::Text("3".into()));
        assert_eq!(Value::Real(1.5).apply_affinity(Affinity::Text), Value::Text("1.5".into()));
    }

    #[test]
    fn ordering_across_types() {
        let ordered = [
            Value::Null,
            Value::Real(-1.5),
            Value::Integer(0),
            Value::Real(0.5),
            Value::Integer(9007199254740993),
            Value::Text("A".into()),
            Value::Text("a".into()),
            Value::Blob(vec![0]),
        ];
        for pair in ordered.windows(2) {
            assert_eq!(compare(&pair[0], &pair[1]), Ordering::Less, "{pair:?}");
        }
        assert_eq!(compare(&Value::Integer(1), &Value::Real(1.0)), Ordering::Equal);
        // 2^53 + 1 is not representable as f64; the comparison must still be exact.
        assert_eq!(
            compare(&Value::Integer(9007199254740993), &Value::Real(9007199254740992.0)),
            Ordering::Greater
        );
    }
}
