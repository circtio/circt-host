//! Integer checks shared by graph normalization and typed construction.
use crate::{valid_width, Width};
use num_bigint::{BigInt, BigUint, Sign};

pub(crate) type Result<T> = std::result::Result<T, String>;

pub(crate) fn integer(value: &str) -> Result<BigInt> {
    value
        .parse::<BigInt>()
        .map_err(|_| format!("Invalid FIRRTL integer {value:?}"))
}

pub(crate) fn wrap(value: BigInt, bits: Width) -> Result<BigUint> {
    if !valid_width(bits) {
        return Err(format!("Invalid FIRRTL literal width {bits}"));
    }
    if value.sign() != Sign::Minus && value.bits() <= bits as u64 {
        return Ok(value.into_parts().1);
    }
    let mask = (BigInt::from(1u8) << bits) - 1u8;
    Ok((value & mask).into_parts().1)
}

// The original DSL treats literals and image words as fixed-width bit
// patterns. Canonicalize those before the strict typed literal checks.
pub(crate) fn unsigned(value: &str, width: Width) -> Result<String> {
    if !valid_width(width) {
        return Err(format!("Invalid FIRRTL literal width {width}"));
    }
    if let Ok(n) = value.parse::<u64>() {
        let word = if width >= 64 {
            n
        } else {
            n & ((1u64 << width) - 1)
        };
        return Ok(word.to_string());
    }
    Ok(wrap(integer(value)?, width)?.to_string())
}
