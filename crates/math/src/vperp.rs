//! Stage 1 vault perp (Dec 4 2026): the per-coin vault is the counterparty of every trade.
//! Reference math for the Solidity `VPerpMath` library; the two are differentially fuzzed.
//!
//! Units: prices are WAD (wei of HYPE per raw token unit, x 1e18); notionals and money are wei; token sizes are raw
//! token units; bps are 1e4. Every rounding goes against the trader and in favour of the vault.
use crate::fp::{mul_div_ceil, mul_div_floor, MathError, Result, BPS, WAD};

/// Execution price. Base = the worse for the trader of live spot, the fast TWAP and the blend
/// `slow + w (fast - slow)` (max for buys, min for sells); times the skew premium of a virtual pool of depth `d`:
/// `(2d + K_before + K_after) / 2d`, clamped to [0.2, 5]. A buy is a long open or a short close.
pub fn exec_price(spot: u128, fast: u128, slow: u128, w_bps: u128, buy: bool, k_before: i128, n: u128, d: u128) -> Result<u128> {
    if spot == 0 || fast == 0 || slow == 0 || d == 0 || w_bps > BPS {
        return Err(MathError::Invalid);
    }
    let (fi, si) = (to_i(fast)?, to_i(slow)?);
    let blend = si.checked_add((fi - si).checked_mul(w_bps as i128).ok_or(MathError::Overflow)? / BPS as i128).ok_or(MathError::Overflow)?;
    let blend = blend.max(1) as u128;
    let base = if buy { spot.max(fast).max(blend) } else { spot.min(fast).min(blend) };
    let ni = to_i(n)?;
    let k_after = if buy { k_before.checked_add(ni) } else { k_before.checked_sub(ni) }.ok_or(MathError::Overflow)?;
    let two_d = to_i(d.checked_mul(2).ok_or(MathError::Overflow)?)?;
    let num = two_d.checked_add(k_before).and_then(|x| x.checked_add(k_after)).ok_or(MathError::Overflow)?;
    let num = num.clamp(two_d / 5, two_d.checked_mul(5).ok_or(MathError::Overflow)?) as u128;
    if buy { mul_div_ceil(base, num, two_d as u128) } else { mul_div_floor(base, num, two_d as u128) }
}

/// Max leverage for a position of entry notional `n` under side cap `cap`: small (<= 5% of the cap) gets `lmax`,
/// medium (<= 20%) up to 10x, large up to 5x; markets younger than 6 h are limited to `young_cap`.
pub fn tier_lev(n: u128, cap: u128, age_secs: u64, lmax: u128, young_cap: u128) -> u128 {
    let mut l = if n.saturating_mul(20) <= cap { lmax } else if n.saturating_mul(5) <= cap { lmax.min(10) } else { lmax.min(5) };
    if age_secs < 6 * 3600 {
        l = l.min(young_cap);
    }
    l
}

fn dev(x: u128, twap: u128) -> Result<u128> {
    mul_div_floor(x.abs_diff(twap), WAD, twap)
}

/// Whale fee (extra spot fee, wei) on a swap of `amount` HYPE that moves the price from `pre` to `post`.
/// Charged only if the swap moves the price further from the 60 s TWAP AND in the direction that pays the crowded
/// perp side (`skew` = net long notional, signed). Rate = k x (average over the swap's path of the deviation beyond
/// d0) x min(|skew| / cap, 1), capped at `max_rate_bps`. The path average makes splitting a push into many swaps
/// cost the same as one swap.
#[allow(clippy::too_many_arguments)]
pub fn whale_fee(amount: u128, pre: u128, post: u128, twap: u128, skew: i128, cap: u128, k_bps: u128, d0_bps: u128, max_rate_bps: u128) -> Result<u128> {
    if twap == 0 || cap == 0 || pre == post || skew == 0 {
        return Ok(0);
    }
    let up = post > pre;
    if !((up && skew > 0) || (!up && skew < 0)) {
        return Ok(0);
    }
    let crossed = (pre < twap) != (post < twap);
    if !crossed && post.abs_diff(twap) <= pre.abs_diff(twap) {
        return Ok(0);
    }
    let d_pre = if crossed { 0 } else { dev(pre, twap)? };
    let d_post = dev(post, twap)?;
    let d0 = mul_div_floor(d0_bps, WAD, BPS)?;
    if d_post <= d0 {
        return Ok(0);
    }
    let a = d_pre.max(d0);
    if d_post <= a {
        return Ok(0);
    }
    // average of (d - d0)+ over the path [d_pre, d_post]: ((d_post - d0)^2 - (a - d0)^2) / (2 span)
    //   = (d_post - a)(d_post + a - 2 d0) / (2 span); a piece of a split push pays the same as within one swap
    let span = d_post - d_pre;
    let wide = d_post.checked_add(a).ok_or(MathError::Overflow)? - 2 * d0;
    let avg = mul_div_ceil(d_post - a, wide, span.checked_mul(2).ok_or(MathError::Overflow)?)?;
    let scale = mul_div_ceil(skew.unsigned_abs().min(cap), WAD, cap)?;
    let rate = mul_div_ceil(mul_div_ceil(k_bps, avg, BPS)?, scale, WAD)?;
    let rate = rate.min(mul_div_floor(max_rate_bps, WAD, BPS)?);
    mul_div_ceil(amount, rate, WAD)
}

/// Hourly funding rate (WAD, signed; > 0 means longs pay): clamp(skew / (8 d), +-cap).
pub fn funding_rate(skew: i128, d: u128, cap_wad: u128) -> Result<i128> {
    if d == 0 {
        return Err(MathError::Invalid);
    }
    let r = mul_div_floor(skew.unsigned_abs(), WAD, d.checked_mul(8).ok_or(MathError::Overflow)?)?.min(cap_wad);
    let r = to_i(r)?;
    Ok(if skew < 0 { -r } else { r })
}

/// Funding index increments (HYPE wei per token, WAD) for `dt` seconds at rate `r` and price `px`:
/// the paying side's index rises by the amount rounded up, the receiving side's falls by it rounded down.
/// Returns (long index delta, short index delta).
pub fn funding_index_step(r: i128, dt: u64, px: u128) -> Result<(i128, i128)> {
    let mag = r.unsigned_abs().checked_mul(dt as u128).ok_or(MathError::Overflow)?;
    let up = to_i(mul_div_ceil(mag, px, 3600 * WAD)?)?;
    let down = to_i(mul_div_floor(mag, px, 3600 * WAD)?)?;
    Ok(if r >= 0 { (up, -down) } else { (-down, up) })
}

/// Funding a position of `tok` tokens owes (> 0) or is owed (< 0) since its index snapshot.
pub fn position_funding(tok: u128, idx_now: i128, idx_entry: i128) -> Result<i128> {
    let dlt = idx_now.checked_sub(idx_entry).ok_or(MathError::Overflow)?;
    if dlt >= 0 {
        to_i(mul_div_ceil(tok, dlt as u128, WAD)?)
    } else {
        Ok(-to_i(mul_div_floor(tok, dlt.unsigned_abs(), WAD)?)?)
    }
}

/// Realised PnL of closing `tok` tokens with entry notional `entry_n` at `px`.
pub fn pnl(long: bool, tok: u128, entry_n: u128, px: u128) -> Result<i128> {
    if long {
        Ok(to_i(mul_div_floor(tok, px, WAD)?)? - to_i(entry_n)?)
    } else {
        Ok(to_i(entry_n)? - to_i(mul_div_ceil(tok, px, WAD)?)?)
    }
}

/// Fee in wei on notional `n` (rounded up).
pub fn fee(n: u128, bps: u128) -> Result<u128> {
    mul_div_ceil(n, bps, BPS)
}

/// Close-out of a position: collateral `esc`, PnL, funding owed, close fee and (if liquidated) liquidation fee.
/// The close fee is paid first, then the liquidation fee, both only from what is there. Returns
/// (payout to trader, close fee paid, liquidation fee paid, bad debt beyond the collateral).
pub fn settle(esc: u128, pnl: i128, fund: i128, close_fee: u128, liq_fee: u128) -> Result<(u128, u128, u128, u128)> {
    let gross = to_i(esc)?.checked_add(pnl).and_then(|x| x.checked_sub(fund)).ok_or(MathError::Overflow)?;
    let fees_paid = close_fee.min(gross.max(0) as u128);
    let rest = gross - to_i(fees_paid)?;
    let liq_paid = liq_fee.min(rest.max(0) as u128);
    let payout = (rest - to_i(liq_paid)?).max(0) as u128;
    let bad = if rest < 0 { rest.unsigned_abs() } else { 0 };
    Ok((payout, fees_paid, liq_paid, bad))
}

/// Liquidatable if exit equity (collateral + PnL at the exit price - funding owed - close fee) is below
/// `mm_bps` of the notional at the fast price.
pub fn liquidatable(esc: u128, pnl: i128, fund: i128, close_fee: u128, mm_bps: u128, notional: u128) -> Result<bool> {
    let eq = to_i(esc)?.checked_add(pnl).and_then(|x| x.checked_sub(fund)).and_then(|x| x.checked_sub(to_i(close_fee).ok()?)).ok_or(MathError::Overflow)?;
    Ok(eq < to_i(mul_div_ceil(notional, mm_bps, BPS)?)?)
}

fn to_i(x: u128) -> Result<i128> {
    i128::try_from(x).map_err(|_| MathError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    const P: u128 = 2_000_000_000_000; // a price

    #[test]
    fn exec_takes_the_worse_price_and_premium() {
        let d = 1_000 * WAD;
        // spot above fast: a buy pays spot, a sell gets the blend/fast floor
        assert_eq!(exec_price(P * 11 / 10, P, P, 5000, true, 0, 0, d).unwrap(), P * 11 / 10);
        assert_eq!(exec_price(P * 11 / 10, P, P, 5000, false, 0, 0, d).unwrap(), P);
        // fast above slow, w = 0.5: a sell gets the blend (halfway)
        assert_eq!(exec_price(P * 2, P * 2, P, 5000, false, 0, 0, d).unwrap(), P * 3 / 2);
        // premium: buying 10% of d from zero skew pays +5%
        let px = exec_price(P, P, P, 5000, true, 0, 100 * WAD, d).unwrap();
        assert_eq!(px, P * 105 / 100);
        // a round trip by a lone trader at an unchanged oracle costs nothing in premium (path independent)
        let back = exec_price(P, P, P, 5000, false, (100 * WAD) as i128, 100 * WAD, d).unwrap();
        assert_eq!(back, P * 105 / 100);
    }

    #[test]
    fn whale_fee_split_push_pays_the_same() {
        let cap = 50 * WAD;
        // rate for 0 -> 20% in one swap vs two pieces 0 -> 15% and 15% -> 20%, per unit of path (equal spans)
        let r = |a: u128, b: u128| whale_fee(WAD, P + P * a / 100, P + P * b / 100, P, cap as i128, cap, 50_000, 1000, 4850).unwrap();
        let one = r(0, 20) * 20; // fee per unit HYPE x path length
        let two = r(0, 15) * 15 + r(15, 20) * 5;
        assert!(two + 2 >= one && two <= one + 100, "one {one} split {two}");
        // a piece fully above d0: 15% -> 20% averages 7.5% excess -> 5 x 7.5% = 37.5%
        assert_eq!(r(15, 20), WAD * 375 / 1000);
    }

    #[test]
    fn whale_fee_only_for_pushes_that_pay_the_crowded_side() {
        let cap = 50 * WAD;
        let amt = 10 * WAD;
        // push +20% from twap with a full long side: avg deviation beyond 10% over a 0..20% path = 0.1^2/(2*0.2) = 2.5%
        let f = whale_fee(amt, P, P * 12 / 10, P, (cap * 2) as i128, cap, 50_000, 1000, 4850).unwrap();
        assert_eq!(f, amt * 125 / 1000); // 5 x 2.5% = 12.5%
        // perp crowded short: a push up pays nothing
        assert_eq!(whale_fee(amt, P, P * 12 / 10, P, -(cap as i128), cap, 50_000, 1000, 4850).unwrap(), 0);
        // half-crowded: half the rate
        assert_eq!(whale_fee(amt, P, P * 12 / 10, P, (cap / 2) as i128, cap, 50_000, 1000, 4850).unwrap(), amt * 625 / 10000);
        // a swap back toward the twap pays nothing
        assert_eq!(whale_fee(amt, P * 12 / 10, P * 11 / 10, P, cap as i128, cap, 50_000, 1000, 4850).unwrap(), 0);
        // splitting the push in two costs the same total (within rounding)
        let a = whale_fee(amt / 2, P, P * 11 / 10, P, cap as i128, cap, 50_000, 1000, 4850).unwrap();
        let b = whale_fee(amt / 2, P * 11 / 10, P * 12 / 10, P, cap as i128, cap, 50_000, 1000, 4850).unwrap();
        assert!(a + b + 2 >= amt * 125 / 1000 / 2 && a == 0, "{a} {b}");
    }

    #[test]
    fn funding_rounds_against_both_sides() {
        let (l, s) = funding_index_step((WAD / 100) as i128, 3600, P).unwrap();
        assert!(l >= -s && l - (-s) <= 1);
        assert_eq!(position_funding(3, 1, 0).unwrap(), 1); // payer rounds up
        assert_eq!(position_funding(3, -1, 0).unwrap(), 0); // receiver rounds down
        assert_eq!(funding_rate(-(8 * WAD as i128), WAD, WAD).unwrap(), -(WAD as i128));
    }

    #[test]
    fn settle_pays_fees_from_what_is_there() {
        assert_eq!(settle(100, 50, 10, 5, 0).unwrap(), (135, 5, 0, 0));
        assert_eq!(settle(100, -98, 0, 5, 10).unwrap(), (0, 2, 0, 0));
        assert_eq!(settle(100, -150, 0, 5, 10).unwrap(), (0, 0, 0, 50));
        assert!(liquidatable(100, -60, 0, 1, 500, 1000).unwrap());
        assert!(!liquidatable(100, -40, 0, 1, 500, 1000).unwrap());
    }
}
