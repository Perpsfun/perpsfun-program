//! Fixed-point primitives. Amounts are integers (lamports, token base units); ratios and prices are
//! WAD-scaled (1e18). Products go through U256 so `a * b / d` never overflows in the middle.

mod u256 {
    // Own module: the macro expands using the ambient `Result`, which this file aliases.
    uint::construct_uint! {
        /// 256-bit unsigned integer for intermediate products.
        pub struct U256(4);
    }
}
pub use u256::U256;

/// 1.0 in WAD fixed point.
pub const WAD: u128 = 1_000_000_000_000_000_000;
/// 100% in basis points.
pub const BPS: u128 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathError {
    Overflow,
    DivByZero,
    /// Input outside the domain of the function (e.g. a trade that would empty a reserve).
    Invalid,
}

pub type Result<T> = core::result::Result<T, MathError>;

pub fn to_u128(x: U256) -> Result<u128> {
    if x > U256::from(u128::MAX) {
        Err(MathError::Overflow)
    } else {
        Ok(x.as_u128())
    }
}

/// floor(a * b / d)
pub fn mul_div_floor(a: u128, b: u128, d: u128) -> Result<u128> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    to_u128(U256::from(a) * U256::from(b) / U256::from(d))
}

/// ceil(a * b / d)
pub fn mul_div_ceil(a: u128, b: u128, d: u128) -> Result<u128> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    let p = U256::from(a) * U256::from(b);
    let d = U256::from(d);
    let q = p / d;
    to_u128(if p % d == U256::zero() { q } else { q + U256::one() })
}

/// ceil(n / d) for U256 numerator.
pub fn div_ceil_u256(n: U256, d: u128) -> Result<u128> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    let d = U256::from(d);
    let q = n / d;
    to_u128(if n % d == U256::zero() { q } else { q + U256::one() })
}

/// WAD multiply, floor.
pub fn wmul_floor(a: u128, b: u128) -> Result<u128> {
    mul_div_floor(a, b, WAD)
}

/// WAD multiply, ceil.
pub fn wmul_ceil(a: u128, b: u128) -> Result<u128> {
    mul_div_ceil(a, b, WAD)
}

/// floor(sqrt(n))
pub fn isqrt(n: U256) -> U256 {
    n.integer_sqrt()
}

/// x^n for a WAD-scaled x <= WAD (decay factors), by squaring. Rounds down at every step,
/// so the result is <= the true value.
pub fn wpow_floor(mut x: u128, mut n: u64) -> Result<u128> {
    let mut acc = WAD;
    while n > 0 {
        if n & 1 == 1 {
            acc = wmul_floor(acc, x)?;
        }
        x = wmul_floor(x, x)?;
        n >>= 1;
    }
    Ok(acc)
}

pub fn checked_add(a: u128, b: u128) -> Result<u128> {
    a.checked_add(b).ok_or(MathError::Overflow)
}

pub fn checked_sub(a: u128, b: u128) -> Result<u128> {
    a.checked_sub(b).ok_or(MathError::Invalid)
}

pub fn to_i128(a: u128) -> Result<i128> {
    i128::try_from(a).map_err(|_| MathError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn ceil_floor_basic() {
        assert_eq!(mul_div_floor(7, 3, 2).unwrap(), 10);
        assert_eq!(mul_div_ceil(7, 3, 2).unwrap(), 11);
        assert_eq!(mul_div_ceil(6, 3, 2).unwrap(), 9);
        assert_eq!(mul_div_floor(1, 1, 0), Err(MathError::DivByZero));
        assert_eq!(mul_div_floor(u128::MAX, u128::MAX, 1), Err(MathError::Overflow));
    }

    #[test]
    fn pow_matches_f64() {
        let x = 997_918_835_299_299_250u128; // exp(-1/480)
        for n in [0u64, 1, 2, 60, 480, 1440, 10_000] {
            let got = wpow_floor(x, n).unwrap() as f64 / WAD as f64;
            let want = (-(n as f64) / 480.0).exp();
            assert!((got - want).abs() < 1e-12, "n={n} got={got} want={want}");
        }
    }

    proptest! {
        #[test]
        fn ceil_is_floor_plus_rem(a in 0u128..u64::MAX as u128, b in 0u128..u64::MAX as u128, d in 1u128..u64::MAX as u128) {
            let f = mul_div_floor(a, b, d).unwrap();
            let c = mul_div_ceil(a, b, d).unwrap();
            let exact = (a * b) % d == 0;
            prop_assert_eq!(c, if exact { f } else { f + 1 });
        }
    }
}
