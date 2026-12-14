//! Margin and liquidation checks (CLAUDE.md 3.6). Amounts in lamports, sizes in token base units,
//! prices WAD lamports per base unit. Rounding always makes the trader look poorer.

use crate::fp::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub side: Side,
    /// Token base units (long: held; short: owed).
    pub size: u128,
    /// SOL notional at entry, lamports.
    pub entry_notional: u128,
    /// Collateral, lamports.
    pub collateral: u128,
}

/// Notional at `price`: rounded down for longs (worth less), up for shorts (costs more).
pub fn notional_at(p: &Position, price_wad: u128) -> Result<u128> {
    match p.side {
        Side::Long => mul_div_floor(p.size, price_wad, WAD),
        Side::Short => mul_div_ceil(p.size, price_wad, WAD),
    }
}

/// Unrealised PnL marked at `price`.
pub fn pnl_at(p: &Position, price_wad: u128) -> Result<i128> {
    let n = to_i128(notional_at(p, price_wad)?)?;
    let e = to_i128(p.entry_notional)?;
    Ok(match p.side {
        Side::Long => n - e,
        Side::Short => e - n,
    })
}

/// Equity = collateral + PnL - funding owed (signed; negative funding is owed *to* the position).
pub fn equity_at(p: &Position, price_wad: u128, funding_owed: i128) -> Result<i128> {
    to_i128(p.collateral)?
        .checked_add(pnl_at(p, price_wad)?)
        .and_then(|v| v.checked_sub(funding_owed))
        .ok_or(MathError::Overflow)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarginParams {
    pub mm_bps: u128,       // 500 = 5%
    pub backstop_bps: u128, // 100 = 1%
    pub max_leverage: u128, // 3
}

/// Liquidation trigger: equity at the 60 s TWAP below mm * N, or equity at the instant mark below backstop * N.
pub fn is_liquidatable(p: &Position, twap_wad: u128, mark_wad: u128, funding_owed: i128, mp: &MarginParams) -> Result<bool> {
    let req = |price| -> Result<i128> { to_i128(mul_div_ceil(notional_at(p, price)?, mp.mm_bps, BPS)?) };
    let back = to_i128(mul_div_ceil(notional_at(p, mark_wad)?, mp.backstop_bps, BPS)?)?;
    Ok(equity_at(p, twap_wad, funding_owed)? < req(twap_wad)? || equity_at(p, mark_wad, funding_owed)? < back)
}

/// Opening / increasing check: notional <= max_leverage * (collateral - fee) and equity stays above mm.
pub fn open_allowed(p: &Position, mark_wad: u128, funding_owed: i128, fee: u128, mp: &MarginParams) -> Result<bool> {
    let usable = p.collateral.checked_sub(fee).ok_or(MathError::Invalid)?;
    if p.entry_notional > usable.checked_mul(mp.max_leverage).ok_or(MathError::Overflow)? {
        return Ok(false);
    }
    let after_fee = Position { collateral: usable, ..*p };
    let req = to_i128(mul_div_ceil(notional_at(&after_fee, mark_wad)?, mp.mm_bps, BPS)?)?;
    Ok(equity_at(&after_fee, mark_wad, funding_owed)? >= req)
}

/// Fee on a notional, rounded up.
pub fn fee(notional: u128, bps: u128) -> Result<u128> {
    mul_div_ceil(notional, bps, BPS)
}

/// Portion of entry notional attributable to closing `part` of `size` tokens (rounded so the remaining
/// position keeps at least its proportional share: long remaining cost basis is not understated).
pub fn entry_part(entry_notional: u128, part: u128, size: u128) -> Result<u128> {
    if part > size || size == 0 {
        return Err(MathError::Invalid);
    }
    mul_div_floor(entry_notional, part, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOL: u128 = 1_000_000_000;
    const MP: MarginParams = MarginParams { mm_bps: 500, backstop_bps: 100, max_leverage: 3 };

    #[test]
    fn liquidation_distance_3x() {
        // 3x long, entry 3 SOL notional at price P, 1 SOL collateral: liquidates near -31.6%? handover says ~28% at 3x
        let p0 = WAD; // 1 lamport per unit
        let p = Position { side: Side::Long, size: 3 * SOL, entry_notional: 3 * SOL, collateral: SOL };
        // find the price drop where it first becomes liquidatable
        let mut lo = 0u128;
        let mut hi = 10_000u128;
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            let price = p0 * (10_000 - mid) / 10_000;
            if is_liquidatable(&p, price, price, 0, &MP).unwrap() { hi = mid } else { lo = mid }
        }
        // equity 1 - 3d = 0.05 * 3 (1-d)  => d = 0.85 / 2.85 = 29.8%
        assert!((hi as i64 - 2983).abs() <= 2, "{hi}");
    }

    #[test]
    fn open_checks() {
        let p = Position { side: Side::Short, size: 3 * SOL, entry_notional: 3 * SOL, collateral: SOL + fee(3 * SOL, 50).unwrap() };
        assert!(open_allowed(&p, WAD, 0, fee(3 * SOL, 50).unwrap(), &MP).unwrap());
        let p4 = Position { entry_notional: 4 * SOL, size: 4 * SOL, ..p };
        assert!(!open_allowed(&p4, WAD, 0, fee(3 * SOL, 50).unwrap(), &MP).unwrap());
    }

    #[test]
    fn short_rounding_is_against_trader() {
        let p = Position { side: Side::Short, size: 3, entry_notional: 1, collateral: 0 };
        // notional 3 * 0.5 = 1.5 => short pays 2
        assert_eq!(notional_at(&p, WAD / 2).unwrap(), 2);
        let l = Position { side: Side::Long, ..p };
        assert_eq!(notional_at(&l, WAD / 2).unwrap(), 1);
    }
}
