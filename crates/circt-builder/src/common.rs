//! Arbitrary-precision integers in FIRRTL parameters and presets.
use crate::MAX_WIDTH;
use num_bigint::{BigInt, BigUint, Sign};

pub(crate) type Result<T> = std::result::Result<T, String>;

pub(crate) fn integer(value: &str) -> Result<BigInt> {
    value
        .parse::<BigInt>()
        .map_err(|_| format!("Invalid FIRRTL integer {value:?}"))
}

pub(crate) fn wrap(value: BigInt, bits: u32) -> Result<BigUint> {
    if !(1..=MAX_WIDTH).contains(&bits) {
        return Err(format!("Invalid FIRRTL literal width {bits}"));
    }
    if value.sign() != Sign::Minus && value.bits() <= bits as u64 {
        return Ok(value.into_parts().1);
    }
    let mask = (BigInt::from(1u8) << bits) - 1u8;
    Ok((value & mask).into_parts().1)
}
