//! Spot oracle pipeline (CLAUDE.md 3.2). Pure functions; the program/backtest own the state.
//!
//! Spot price must come from effective PumpSwap reserves:
//! price = (quote_vault + virtual_quote_reserves) / base_vault  (see CLAUDE.md "Validator results").

use crate::fp::*;

/// exp(-1/480) in WAD: per-minute decay of the tau = 8 h EMA.
pub const EMA_DECAY_PER_MIN_8H: u128 = 997_918_835_299_299_250;

/// Effective spot price (WAD lamports per token base unit) and effective quote reserve Q (lamports).
/// `virtual_quote` is signed (pool field is i128).
pub fn spot_from_reserves(base: u64, quote_vault: u64, virtual_quote: i128) -> Result<(u128, u128)> {
    let q = (quote_vault as i128).checked_add(virtual_quote).ok_or(MathError::Overflow)?;
    if q <= 0 || base == 0 {
        return Err(MathError::Invalid);
    }
    let q = q as u128;
    Ok((mul_div_floor(q, WAD, base as u128)?, q))
}

/// Step 2: clip a sample to within `c_bps` of the current fast mark.
pub fn clamp_sample(sample: u128, fast_mark: u128, c_bps: u128) -> Result<u128> {
    if fast_mark == 0 {
        return Ok(sample); // first sample seeds the mark
    }
    let lo = mul_div_ceil(fast_mark, BPS - c_bps, BPS)?;
    let hi = mul_div_floor(fast_mark, BPS + c_bps, BPS)?;
    Ok(sample.clamp(lo, hi))
}

/// Step 3: median of the samples (mean of the two middle values, floored, for even counts).
/// Sorts in place; callers pass a scratch copy of the ring buffer.
pub fn median(samples: &mut [u128]) -> Result<u128> {
    if samples.is_empty() {
        return Err(MathError::Invalid);
    }
    samples.sort_unstable();
    let n = samples.len();
    Ok(if n % 2 == 1 {
        samples[n / 2]
    } else {
        let (a, b) = (samples[n / 2 - 1], samples[n / 2]);
        a / 2 + b / 2 + (a % 2 + b % 2) / 2
    })
}

/// Step 4: EMA update after `minutes` whole minutes toward `fast_mark`:
/// I <- I + (1 - decay^minutes) (M - I). Moves toward M by a floored step (never overshoots).
pub fn ema_update(ema: u128, fast_mark: u128, minutes: u64, decay_per_min_wad: u128) -> Result<u128> {
    if minutes == 0 || ema == fast_mark {
        return Ok(ema);
    }
    let w = WAD - wpow_floor(decay_per_min_wad, minutes)?; // weight on the new value, rounded up via floor of decay
    if fast_mark > ema {
        Ok(ema + mul_div_floor(fast_mark - ema, w, WAD)?)
    } else {
        Ok(ema - mul_div_floor(ema - fast_mark, w, WAD)?)
    }
}

/// Step 5: Q_ref drops instantly and rises at most `g_bps_per_hour` (linear in elapsed seconds).
pub fn q_ref_update(q_ref: u128, q_now: u128, elapsed_secs: u64, g_bps_per_hour: u128) -> Result<u128> {
    if q_ref == 0 {
        return Ok(q_now);
    }
    let cap = checked_add(q_ref, mul_div_floor(q_ref, g_bps_per_hour * elapsed_secs as u128, BPS * 3600)?)?;
    Ok(q_now.min(cap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn decay_constant() {
        let f = EMA_DECAY_PER_MIN_8H as f64 / WAD as f64;
        assert!((f - (-1.0f64 / 480.0).exp()).abs() < 1e-15);
    }

    #[test]
    fn spot_matches_migration() {
        // observed on the validator right after migration
        let (p, q) = spot_from_reserves(206_900_000_000_000, 67_405_853_768, 17_584_505_288).unwrap();
        assert_eq!(q, 84_990_359_056);
        let mcap_sol = p as f64 / WAD as f64 * 1e15 / 1e9;
        assert!((mcap_sol - 410.78).abs() < 0.1, "{mcap_sol}");
        assert!(spot_from_reserves(1, 5, -10).is_err());
    }

    #[test]
    fn clamp_and_median() {
        assert_eq!(clamp_sample(200, 100, 1000).unwrap(), 110);
        assert_eq!(clamp_sample(50, 100, 1000).unwrap(), 90);
        assert_eq!(clamp_sample(105, 100, 1000).unwrap(), 105);
        assert_eq!(median(&mut [5, 1, 3]).unwrap(), 3);
        assert_eq!(median(&mut [4, 1, 3, 2]).unwrap(), 2);
        assert_eq!(median(&mut [u128::MAX, u128::MAX]).unwrap(), u128::MAX);
    }

    #[test]
    fn ema_half_life() {
        // after 8h the EMA has covered 1 - 1/e of a step
        let e = ema_update(1_000 * WAD, 2_000 * WAD, 480, EMA_DECAY_PER_MIN_8H).unwrap();
        let frac = (e - 1_000 * WAD) as f64 / (1_000 * WAD) as f64;
        assert!((frac - (1.0 - (-1.0f64).exp())).abs() < 1e-9, "{frac}");
        // minute-by-minute equals one 480-minute jump (within rounding)
        let mut m = 1_000 * WAD;
        for _ in 0..480 {
            m = ema_update(m, 2_000 * WAD, 1, EMA_DECAY_PER_MIN_8H).unwrap();
        }
        assert!((m as f64 / e as f64 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn q_ref_rate_limit() {
        assert_eq!(q_ref_update(100, 1_000, 3600, 2000).unwrap(), 120);
        assert_eq!(q_ref_update(100, 110, 3600, 2000).unwrap(), 110);
        assert_eq!(q_ref_update(100, 50, 1, 2000).unwrap(), 50);
    }

    /// Seconds until the fast mark (2 s samples, clamp, 30-sample median) is within 1% of a new level
    /// after an instant jump. Answers "does the 10% clamp freeze the oracle in a real crash?"
    fn catch_up_secs(start: u128, target: u128) -> u64 {
        let mut ring: Vec<u128> = vec![start; 30];
        let mut fast = start;
        for tick in 1..=10_000u64 {
            let s = clamp_sample(target, fast, 1000).unwrap();
            ring.remove(0);
            ring.push(s);
            fast = median(&mut ring.clone()).unwrap();
            let diff = if fast > target { fast - target } else { target - fast };
            if diff * 100 <= target {
                return tick * 2;
            }
        }
        u64::MAX
    }

    #[test]
    fn clamp_does_not_freeze_on_real_moves() {
        let p = 1_000 * WAD;
        for (label, target) in [("-40%", p * 6 / 10), ("-90%", p / 10), ("-99%", p / 100), ("+100%", p * 2), ("+400%", p * 5)] {
            let secs = catch_up_secs(p, target);
            eprintln!("fast mark catches a {label} jump in {secs} s");
            assert!(secs < 30 * 60, "{label}: {secs}");
        }
    }

    proptest! {
        #[test]
        fn ema_stays_between(ema in 1u128..u64::MAX as u128, m in 1u128..u64::MAX as u128, mins in 0u64..100_000) {
            let e = ema_update(ema, m, mins, EMA_DECAY_PER_MIN_8H).unwrap();
            prop_assert!(e >= ema.min(m) && e <= ema.max(m));
        }

        #[test]
        fn clamp_bounds(s in 0u128..u64::MAX as u128, m in 1u128..u64::MAX as u128, c in 0u128..5000) {
            let v = clamp_sample(s, m, c).unwrap();
            prop_assert!(v * BPS <= m * (BPS + c));
            prop_assert!(v * BPS >= m * (BPS - c));
        }
    }
}
