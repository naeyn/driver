//! Number fields of the Settings view: what the user may type, and how a value is shown.

/// Bounds of one number field. Empty text always parses as `None`: the core's default (or
/// "no cap"); the view decides what that means for the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumSpec {
    pub min: u64,
    pub max: u64,
}

/// Parses "150000", "150,000", "150 000", "150_000", "150k" and "1.5m". Empty: `Ok(None)`.
pub fn parse_number(text: &str, spec: NumSpec) -> Result<Option<u64>, String> {
    let t: String = text.trim().chars().filter(|c| !matches!(c, ',' | ' ' | '_' | '\'')).collect::<String>().to_ascii_lowercase();
    if t.is_empty() {
        return Ok(None);
    }
    let (digits, factor) = match t.strip_suffix('k') {
        Some(d) => (d, 1_000u64),
        None => match t.strip_suffix('m') {
            Some(d) => (d, 1_000_000u64),
            None => (t.as_str(), 1u64),
        },
    };
    let value = if factor > 1 && digits.contains('.') {
        let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
        if int.is_empty() && frac.is_empty() || !int.chars().chain(frac.chars()).all(|c| c.is_ascii_digit()) {
            return Err("Enter a whole number, like 150000 or 150k.".into());
        }
        let int: u64 = if int.is_empty() { 0 } else { int.parse().map_err(|_| "That number is too large.".to_string())? };
        // Fractions of the suffix must land on a whole number ("1.5k" is fine, "1.0005k" is not).
        let scale = 10u64.checked_pow(frac.len() as u32).ok_or("Too many decimals.")?;
        let frac_v: u64 = if frac.is_empty() { 0 } else { frac.parse().map_err(|_| "Too many decimals.".to_string())? };
        let frac_part = frac_v.checked_mul(factor).ok_or("That number is too large.")?;
        if frac_part % scale != 0 {
            return Err("Enter a whole number, like 150000 or 150k.".into());
        }
        int.checked_mul(factor).and_then(|v| v.checked_add(frac_part / scale)).ok_or("That number is too large.")?
    } else {
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(if digits.starts_with('-') { "Enter zero or more.".into() } else { "Enter a whole number, like 150000 or 150k.".into() });
        }
        digits.parse::<u64>().ok().and_then(|v| v.checked_mul(factor)).ok_or("That number is too large.")?
    };
    if value < spec.min {
        return Err(format!("Enter at least {}.", fmt_number(spec.min)));
    }
    if value > spec.max {
        return Err(format!("Enter at most {}.", fmt_number(spec.max)));
    }
    Ok(Some(value))
}

/// 150000 → "150,000" (what the field shows; `parse_number` reads it back).
pub fn fmt_number(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY: NumSpec = NumSpec { min: 0, max: u32::MAX as u64 };

    #[test]
    fn parses_plain_grouped_and_suffixed_numbers() {
        assert_eq!(parse_number("150000", ANY), Ok(Some(150_000)));
        assert_eq!(parse_number(" 150,000 ", ANY), Ok(Some(150_000)));
        assert_eq!(parse_number("150 000", ANY), Ok(Some(150_000)));
        assert_eq!(parse_number("150_000", ANY), Ok(Some(150_000)));
        assert_eq!(parse_number("150k", ANY), Ok(Some(150_000)));
        assert_eq!(parse_number("150K", ANY), Ok(Some(150_000)));
        assert_eq!(parse_number("1.5k", ANY), Ok(Some(1_500)));
        assert_eq!(parse_number("1.5m", ANY), Ok(Some(1_500_000)));
        assert_eq!(parse_number(".5k", ANY), Ok(Some(500)));
        assert_eq!(parse_number("0", ANY), Ok(Some(0)));
    }

    #[test]
    fn empty_means_default() {
        assert_eq!(parse_number("", ANY), Ok(None));
        assert_eq!(parse_number("   ", ANY), Ok(None));
    }

    #[test]
    fn rejects_garbage_fractions_and_negatives() {
        assert!(parse_number("ten", ANY).is_err());
        assert!(parse_number("1.5", ANY).is_err());
        assert!(parse_number("1.0005k", ANY).is_err());
        assert!(parse_number("k", ANY).is_err());
        assert!(parse_number(".k", ANY).is_err());
        assert_eq!(parse_number("-3", ANY), Err("Enter zero or more.".into()));
        assert!(parse_number("99999999999999999999", ANY).is_err());
    }

    #[test]
    fn enforces_bounds() {
        let spec = NumSpec { min: 1, max: 64 };
        assert_eq!(parse_number("0", spec), Err("Enter at least 1.".into()));
        assert_eq!(parse_number("65", spec), Err("Enter at most 64.".into()));
        assert_eq!(parse_number("64", spec), Ok(Some(64)));
        let big = NumSpec { min: 10_000, max: 10_000_000 };
        assert_eq!(parse_number("5k", big), Err("Enter at least 10,000.".into()));
    }

    #[test]
    fn formats_with_thousands_separators_and_round_trips() {
        assert_eq!(fmt_number(0), "0");
        assert_eq!(fmt_number(999), "999");
        assert_eq!(fmt_number(1_000), "1,000");
        assert_eq!(fmt_number(150_000), "150,000");
        assert_eq!(fmt_number(1_234_567), "1,234,567");
        for n in [0, 7, 10_000, 150_000, 4_294_967_295] {
            assert_eq!(parse_number(&fmt_number(n), ANY), Ok(Some(n)));
        }
    }
}
