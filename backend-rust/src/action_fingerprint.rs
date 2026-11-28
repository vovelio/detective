//! Canonical bytes of the existing Python idempotency receipts.

use std::{collections::BTreeMap, fmt::Write};

use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
#[error("INVALID_REQUEST")]
pub struct InvalidFingerprintInput;

pub fn action_fingerprint(
    action_type: &str,
    expected_revision: i64,
    payload: &RawValue,
) -> Result<String, InvalidFingerprintInput> {
    let mut canonical = format!(r#"{{"expected_revision":{expected_revision},"payload":"#);
    write_value(&mut canonical, payload, 0)?;
    canonical.push_str(r#","type":"#);
    write_string(&mut canonical, action_type);
    canonical.push('}');
    Ok(hex::encode(Sha256::digest(canonical.as_bytes())))
}

fn write_value(
    output: &mut String,
    value: &RawValue,
    depth: usize,
) -> Result<(), InvalidFingerprintInput> {
    if depth == 128 {
        return Err(InvalidFingerprintInput);
    }
    let value = value.get();
    match value.as_bytes().first() {
        Some(b'n' | b't' | b'f') => output.push_str(value),
        Some(b'"') => {
            let decoded: String =
                serde_json::from_str(value).map_err(|_| InvalidFingerprintInput)?;
            write_string(output, &decoded);
        }
        Some(b'[') => {
            let values: Vec<&RawValue> =
                serde_json::from_str(value).map_err(|_| InvalidFingerprintInput)?;
            output.push('[');
            for (index, value) in values.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_value(output, value, depth + 1)?;
            }
            output.push(']');
        }
        Some(b'{') => {
            let values: BTreeMap<String, &RawValue> =
                serde_json::from_str(value).map_err(|_| InvalidFingerprintInput)?;
            output.push('{');
            for (index, (key, value)) in values.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_string(output, &key);
                output.push(':');
                write_value(output, value, depth + 1)?;
            }
            output.push('}');
        }
        Some(b'-' | b'0'..=b'9') => write_number(output, value)?,
        _ => return Err(InvalidFingerprintInput),
    }
    Ok(())
}

fn write_string(output: &mut String, value: &str) {
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\x08' => output.push_str("\\b"),
            '\x0c' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ' '..='~' => output.push(character),
            _ => {
                for word in character.encode_utf16(&mut [0; 2]) {
                    write!(output, "\\u{word:04x}").unwrap();
                }
            }
        }
    }
    output.push('"');
}

fn write_number(output: &mut String, encoded: &str) -> Result<(), InvalidFingerprintInput> {
    if !encoded.contains(['.', 'e', 'E']) {
        // Python 3.13 defaults to a 4,300 digit limit for decimal integers.
        if encoded.trim_start_matches('-').len() > 4300 {
            return Err(InvalidFingerprintInput);
        }
        output.push_str(if encoded == "-0" { "0" } else { encoded });
        return Ok(());
    }
    let value: f64 = encoded.parse().map_err(|_| InvalidFingerprintInput)?;
    if !value.is_finite() {
        return Err(InvalidFingerprintInput);
    }
    if value.is_sign_negative() {
        output.push('-');
    }
    if value == 0.0 {
        output.push_str("0.0");
        return Ok(());
    }

    let mut shortest = ryu::Buffer::new();
    let rendered = shortest.format_finite(value.abs());
    let (mantissa, exponent) = rendered
        .split_once('e')
        .map_or((rendered, 0), |(mantissa, exponent)| {
            (mantissa, exponent.parse::<i32>().unwrap())
        });
    let point = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
    let digits = mantissa.replace('.', "");
    let significant = digits.trim_start_matches('0');
    let leading_zeroes = (digits.len() - significant.len()) as i32;
    let digits = significant.trim_end_matches('0');
    let exponent = point + exponent - leading_zeroes - 1;

    // Python repr switches to scientific notation for exponents < -4 or >= 16.
    match exponent {
        -4..=-1 => {
            output.push_str("0.");
            output.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
            output.push_str(digits);
        }
        0..=15 => {
            let point = (exponent + 1) as usize;
            if point < digits.len() {
                output.push_str(&digits[..point]);
                output.push('.');
                output.push_str(&digits[point..]);
            } else {
                output.push_str(digits);
                output.extend(std::iter::repeat_n('0', point - digits.len()));
                output.push_str(".0");
            }
        }
        _ => {
            output.push_str(&digits[..1]);
            if digits.len() > 1 {
                output.push('.');
                output.push_str(&digits[1..]);
            }
            write!(output, "e{exponent:+03}").unwrap();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn matches_python_v1_receipts() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        for vector in fixture["operations"].as_array().unwrap() {
            let input = &vector["input"];
            let payload = input["payload"].to_string();
            let raw = serde_json::from_str::<&RawValue>(&payload).unwrap();
            assert_eq!(
                action_fingerprint(
                    input["type"].as_str().unwrap(),
                    input["expected_revision"].as_i64().unwrap(),
                    raw,
                )
                .unwrap(),
                vector["sha256"].as_str().unwrap(),
                "{}",
                vector["name"]
            );
        }
    }

    #[test]
    fn preserves_nested_number_types_and_sorts_decoded_keys() {
        let payload = serde_json::from_str::<&RawValue>(
            r#"{"\u00e9":-0.0,"a":[-0,1e15,3],"z":"\u007f\ud83d\udd0e"}"#,
        )
        .unwrap();
        let mut canonical = String::new();
        write_value(&mut canonical, payload, 0).unwrap();
        assert_eq!(
            canonical,
            r#"{"a":[0,1000000000000000.0,3],"z":"\u007f\ud83d\udd0e","\u00e9":-0.0}"#
        );
    }

    #[test]
    fn formats_numbers_like_python() {
        for (input, expected) in [
            ("-0", "0"),
            ("-0.0", "-0.0"),
            ("0e1", "0.0"),
            ("1.0000000000000001", "1.0"),
            ("1e-5", "1e-05"),
            ("1e-4", "0.0001"),
            ("1e15", "1000000000000000.0"),
            ("1e16", "1e+16"),
            ("5e-324", "5e-324"),
            ("2.2250738585072014e-308", "2.2250738585072014e-308"),
            ("1.7976931348623157e308", "1.7976931348623157e+308"),
            ("18446744073709551616", "18446744073709551616"),
        ] {
            let mut output = String::new();
            write_number(&mut output, input).unwrap();
            assert_eq!(output, expected, "input {input}");
        }

        let mut output = String::new();
        assert!(write_number(&mut output, "1e400").is_err());
    }
}
