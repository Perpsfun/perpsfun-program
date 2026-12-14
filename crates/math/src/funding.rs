//! Funding (CLAUDE.md 3.5). Hourly rate r = clamp(p / 24, ±r_max), p = (TWAP_1h(M_v) - I_ema) / I_ema.
//! The paying side pays r * I_ema per token in full (rounded up); the receiving side gets at most the
//! same per token, scaled down pro rata if its OI is larger (rounded down). The difference goes to
//! insurance. Each side keeps one signed cumulative index (WAD lamports per token base unit):
//! it rises when the side pays and falls when it receives. Positions settle lazily against it.

use crate::fp::*;

/// Signed hourly funding rate, WAD. Positive => longs pay shorts.
pub fn funding_rate(twap_mark_wad: u128, ema_wad: u128, r_max_wad: u128) -> Result<i128> {
    if ema_wad == 0 {
        return Err(MathError::Invalid);
    }
    let (diff, neg) = if twap_mark_wad >= ema_wad { (twap_mark_wad - ema_wad, false) } else { (ema_wad - twap_mark_wad, true) };
    let r = (mul_div_floor(diff, WAD, ema_wad)? / 24).min(r_max_wad);
    let r = to_i128(r)?;
    Ok(if neg { -r } else { r })
}

/// Funding rate cap: 1%/h normally, rising linearly to 4%/h as the perp/spot ratio (either way) goes from 1.5x to 2x,
/// so the perp can catch up after a crash or squeeze instead of drifting for days.
pub const R_MAX_BASE_WAD: u128 = WAD / 100;
pub const R_MAX_GAP_WAD: u128 = 4 * WAD / 100;

pub fn rate_cap(mark_wad: u128, ema_wad: u128) -> Result<u128> {
    if ema_wad == 0 || mark_wad == 0 {
        return Err(MathError::Invalid);
    }
    let (hi, lo) = if mark_wad >= ema_wad { (mark_wad, ema_wad) } else { (ema_wad, mark_wad) };
    let q = mul_div_floor(hi, WAD, lo)?; // ratio >= 1, WAD
    let (start, full) = (WAD + WAD / 2, 2 * WAD);
    if q <= start {
        return Ok(R_MAX_BASE_WAD);
    }
    if q >= full {
        return Ok(R_MAX_GAP_WAD);
    }
    Ok(R_MAX_BASE_WAD + mul_div_floor(R_MAX_GAP_WAD - R_MAX_BASE_WAD, q - start, full - start)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingStep {
    /// Added to the paying side's index.
    pub payer_delta_wad: u128,
    /// Subtracted from the receiving side's index.
    pub receiver_delta_wad: u128,
    /// Lower bound of lamports left over for insurance this step.
    pub surplus: u128,
}

/// One funding period. OI in token base units. `rate_abs_wad` = |r|.
pub fn funding_step(rate_abs_wad: u128, ema_wad: u128, payer_oi: u128, receiver_oi: u128) -> Result<FundingStep> {
    let payer_delta = mul_div_ceil(rate_abs_wad, ema_wad, WAD)?;
    if payer_oi == 0 {
        // nobody pays; nobody receives
        return Ok(FundingStep { payer_delta_wad: payer_delta, receiver_delta_wad: 0, surplus: 0 });
    }
    let receiver_delta = if receiver_oi == 0 { 0 } else { payer_delta.min(mul_div_floor(payer_delta, payer_oi, receiver_oi)?) };
    let paid = mul_div_floor(payer_delta, payer_oi, WAD)?;
    let received = mul_div_ceil(receiver_delta, receiver_oi, WAD)?;
    Ok(FundingStep { payer_delta_wad: payer_delta, receiver_delta_wad: receiver_delta, surplus: paid.saturating_sub(received) })
}

/// Funding a position owes (positive) or is owed (negative) since its snapshot, rounded against the trader
/// (ceil of the signed amount).
pub fn position_funding(size: u128, index_now: i128, index_snapshot: i128) -> Result<i128> {
    let d = index_now.checked_sub(index_snapshot).ok_or(MathError::Overflow)?;
    if d >= 0 {
        to_i128(mul_div_ceil(size, d as u128, WAD)?)
    } else {
        Ok(-to_i128(mul_div_floor(size, d.unsigned_abs(), WAD)?)?)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rate_cap_ramps_from_1_to_4_pct_between_1_5x_and_2x_either_way() {
        let p = 1_000_000_000_000_000_000u128;
        let pct = |x: u128| x * WAD / 100;
        assert_eq!(rate_cap(p, p).unwrap(), pct(1));
        assert_eq!(rate_cap(3 * p / 2, p).unwrap(), pct(1));
        assert_eq!(rate_cap(7 * p / 4, p).unwrap(), WAD / 40); // halfway: 2.5%
        assert_eq!(rate_cap(2 * p, p).unwrap(), pct(4));
        assert_eq!(rate_cap(27 * p, p).unwrap(), pct(4));
        assert_eq!(rate_cap(p, 2 * p).unwrap(), pct(4)); // perp at half of spot
        assert_eq!(rate_cap(p, 3 * p / 2).unwrap(), pct(1));
        assert!(rate_cap(0, p).is_err() && rate_cap(p, 0).is_err());
    }

    use super::*;
    use proptest::prelude::*;

    #[test]
    fn rate_clamped() {
        let r_max = WAD / 100;
        assert_eq!(funding_rate(WAD, WAD, r_max).unwrap(), 0);
        // +12% premium => 0.5%/h
        assert_eq!(funding_rate(112 * WAD / 100, WAD, r_max).unwrap(), (WAD / 200) as i128);
        assert_eq!(funding_rate(2 * WAD, WAD, r_max).unwrap(), r_max as i128);
        assert_eq!(funding_rate(WAD / 2, WAD, r_max).unwrap(), -(r_max as i128));
    }

    proptest! {
        /// Conservation: what receivers can ever be credited <= what payers are charged, position by position.
        #[test]
        fn receivers_never_exceed_payers(
            rate in 1u128..WAD / 100, ema in 1u128..WAD,
            payers in prop::collection::vec(1u128..1u128 << 60, 1..20),
            receivers in prop::collection::vec(1u128..1u128 << 60, 0..20),
        ) {
            let p_oi: u128 = payers.iter().sum();
            let r_oi: u128 = receivers.iter().sum();
            let s = funding_step(rate, ema, p_oi, r_oi).unwrap();
            let charged: i128 = payers.iter().map(|&z| position_funding(z, s.payer_delta_wad as i128, 0).unwrap()).sum();
            let credited: i128 = receivers.iter().map(|&z| -position_funding(z, -(s.receiver_delta_wad as i128), 0).unwrap()).sum();
            prop_assert!(credited >= 0 && charged >= 0);
            prop_assert!(credited + s.surplus as i128 <= charged, "credited {} surplus {} charged {}", credited, s.surplus, charged);
            prop_assert!(s.receiver_delta_wad <= s.payer_delta_wad);
        }
    }
}
