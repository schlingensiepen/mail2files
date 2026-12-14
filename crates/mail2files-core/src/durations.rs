//! Human-friendly durations such as `30s`, `15m`, `1h30m` or `7d`.

use std::time::Duration;

use serde::{Deserialize, Deserializer, de};

/// Parses a duration made of `<number><unit>` groups.
///
/// Units: `s`, `m`, `h`, `d` (24 h) and `w` (7 d). Groups may be separated by
/// whitespace, e.g. `1h 30m`. A bare number is rejected to avoid ambiguity.
pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("empty duration".into());
    }
    let mut total: u64 = 0;
    let mut number = String::new();
    let mut seen_group = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
        } else if ch.is_whitespace() {
            if !number.is_empty() {
                return Err(format!("missing unit in duration {input:?}"));
            }
        } else {
            let factor = match ch {
                's' => 1,
                'm' => 60,
                'h' => 3600,
                'd' => 86_400,
                'w' => 604_800,
                _ => return Err(format!("unknown unit {ch:?} in duration {input:?}")),
            };
            if number.is_empty() {
                return Err(format!("missing number before unit in duration {input:?}"));
            }
            let value: u64 = number
                .parse()
                .map_err(|_| format!("number too large in duration {input:?}"))?;
            total = value
                .checked_mul(factor)
                .and_then(|v| total.checked_add(v))
                .ok_or_else(|| format!("duration {input:?} is too large"))?;
            number.clear();
            seen_group = true;
        }
    }
    if !number.is_empty() || !seen_group {
        return Err(format!("missing unit in duration {input:?}"));
    }
    Ok(Duration::from_secs(total))
}

/// Serde helper: deserialize a [`Duration`] from a string like `15m`.
pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let text = String::deserialize(d)?;
    parse_duration(&text).map_err(de::Error::custom)
}

/// Serde helper for `Option<Duration>`.
pub fn deserialize_opt<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    let text = Option::<String>::deserialize(d)?;
    text.map(|t| parse_duration(&t).map_err(de::Error::custom))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units_and_groups() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("1h 30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("7d").unwrap(), Duration::from_secs(604_800));
        assert_eq!(
            parse_duration("2w").unwrap(),
            Duration::from_secs(1_209_600)
        );
    }

    #[test]
    fn rejects_invalid_input() {
        for bad in ["", "15", "m", "15x", "1h 5", "abc"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should fail");
        }
    }
}
