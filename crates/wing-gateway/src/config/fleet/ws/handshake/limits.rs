use anyhow::Context;
use num_bigint::{BigInt, Sign};

pub(super) struct Limits {
    pub count: BigInt,
    pub line: BigInt,
    pub body: BigInt,
}

impl Limits {
    pub fn configured() -> anyhow::Result<Self> {
        Ok(Self {
            count: read("WEBSOCKETS_MAX_NUM_HEADERS", 128)?,
            line: read("WEBSOCKETS_MAX_LINE_LENGTH", 8192)?,
            body: read("WEBSOCKETS_MAX_BODY_SIZE", 1_048_576)?,
        })
    }
}

pub(super) fn permits(limit: &BigInt, size: usize) -> bool {
    limit.sign() != Sign::Minus && usize::try_from(limit).map_or(true, |max| size <= max)
}

fn read(key: &str, default: u32) -> anyhow::Result<BigInt> {
    match std::env::var(key) {
        Ok(value) => parse_integer(&value).with_context(|| format!("invalid {key}")),
        Err(std::env::VarError::NotPresent) => Ok(default.into()),
        Err(error) => Err(error.into()),
    }
}

fn parse_integer(value: &str) -> Option<BigInt> {
    let value = value.trim();
    let negative = value.starts_with('-');
    let value = value.strip_prefix(['-', '+']).unwrap_or(value);
    let mut digits = Vec::new();
    let mut need_digit = true;
    for ch in value.chars() {
        if ch == '_' && !need_digit {
            need_digit = true;
            continue;
        }
        digits.push(decimal_digit(ch)?);
        need_digit = false;
    }
    if need_digit {
        return None;
    }
    let sign = if negative { Sign::Minus } else { Sign::Plus };
    BigInt::from_radix_be(sign, &digits, 10)
}

// Decimal digit blocks in Unicode 15.0, as used by the locked CPython 3.12 int parser.
const DECIMAL_ZEROES: &[u32] = &[
    0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
    0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
    0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0, 0xff10,
    0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0, 0x11650,
    0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x11f50, 0x16a60, 0x16ac0,
    0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e950,
    0x1fbf0,
];

fn decimal_digit(ch: char) -> Option<u8> {
    if ch.is_ascii_digit() {
        return Some(ch as u8 - b'0');
    }
    let code = u32::from(ch);
    let index = DECIMAL_ZEROES.partition_point(|&start| start <= code);
    let zero = DECIMAL_ZEROES.get(index.checked_sub(1)?)?;
    let digit = code - zero;
    (digit < 10).then_some(digit as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_decimal_spelling_and_arbitrary_precision() {
        for (input, expected) in [
            (" \t+001_024\r\n", "1024"),
            ("\u{85}-١_２\u{a0}", "-12"),
            ("𝟘𝟣", "1"),
            ("-0_0", "0"),
            (
                "+1_208_925_819_614_629_174_706_176",
                "1208925819614629174706176",
            ),
        ] {
            assert_eq!(
                parse_integer(input).unwrap().to_string(),
                expected,
                "{input:?}"
            );
        }
        for input in [
            "xyz", "", " + ", "+ 1", "--1", "_1", "1_", "1__2", "0x10", "²", "\x1c1",
        ] {
            assert_eq!(parse_integer(input), None, "{input:?}");
        }
    }

    #[test]
    fn comparisons_keep_negative_zero_and_super_machine_values_distinct() {
        assert!(!permits(&BigInt::from(-1), 0));
        assert!(permits(&parse_integer("-0").unwrap(), 0));
        assert!(!permits(&BigInt::from(0), 1));
        assert!(!permits(&BigInt::from(usize::MAX - 1), usize::MAX));
        assert!(permits(&BigInt::from(usize::MAX), usize::MAX));
        assert!(permits(&(BigInt::from(usize::MAX) + 1), usize::MAX));
    }
}
