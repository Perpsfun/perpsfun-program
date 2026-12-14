//! Per-market virtual AMM (CLAUDE.md 3.3). x = virtual SOL (lamports), y = virtual tokens (base units),
//! k = x0 * y0 fixed at activation (changed only by a rescale). Mark = x / y.
//!
//! Rounding: the reserve that is *derived* from k is always rounded up (`ceil(k / other)`), so a trader
//! gets fewer tokens on open, less SOL on close, owes more tokens on a short and pays more SOL to cover.
//! Token amounts are tracked exactly and x only ever moves by the cash traders pay in or take out, so
//! x - x0 == net trader deposits. Closing every position returns y to y0 and leaves x >= x0
//! (x = max(x, ceil(k / y)) on short closes): total payouts never exceed total deposits.

use crate::fp::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vamm {
    pub x: u128,
    pub y: u128,
    pub k: U256,
}

impl Vamm {
    pub fn new(x: u128, y: u128) -> Result<Self> {
        if x == 0 || y == 0 {
            return Err(MathError::Invalid);
        }
        Ok(Self { x, y, k: U256::from(x) * U256::from(y) })
    }

    /// x = depth_mult * q_ref, y = x / price (CLAUDE.md 3.3 activation).
    pub fn at_activation(q_ref: u128, depth_mult: u32, price_wad: u128) -> Result<Self> {
        let x = q_ref.checked_mul(depth_mult as u128).ok_or(MathError::Overflow)?;
        let y = mul_div_floor(x, WAD, price_wad)?;
        Self::new(x, y)
    }

    /// Mark price, lamports per token base unit, WAD.
    pub fn mark_wad(&self) -> Result<u128> {
        mul_div_floor(self.x, WAD, self.y)
    }

    fn y_for_x(&self, x: u128) -> Result<u128> {
        div_ceil_u256(self.k, x)
    }

    fn x_for_y(&self, y: u128) -> Result<u128> {
        div_ceil_u256(self.k, y)
    }

    /// Long pays `n` lamports, receives `dy` tokens.
    pub fn open_long(&self, n: u128) -> Result<(u128, Vamm)> {
        let x = checked_add(self.x, n)?;
        let y = self.y_for_x(x)?;
        let dy = checked_sub(self.y, y)?;
        if n == 0 || dy == 0 {
            return Err(MathError::Invalid);
        }
        Ok((dy, Vamm { x, y, k: self.k }))
    }

    /// Long returns `dy` tokens, receives `out` lamports.
    pub fn close_long(&self, dy: u128) -> Result<(u128, Vamm)> {
        let y = checked_add(self.y, dy)?;
        let x = self.x_for_y(y)?;
        let out = checked_sub(self.x, x)?;
        Ok((out, Vamm { x, y, k: self.k }))
    }

    /// Short opens `n` lamports of notional, owes `dy` tokens.
    pub fn open_short(&self, n: u128) -> Result<(u128, Vamm)> {
        if n == 0 || n >= self.x {
            return Err(MathError::Invalid);
        }
        let x = self.x - n;
        let y = self.y_for_x(x)?;
        let dy = checked_sub(y, self.y)?;
        if dy == 0 {
            return Err(MathError::Invalid);
        }
        Ok((dy, Vamm { x, y, k: self.k }))
    }

    /// Short buys back `dy` tokens, paying `cost` lamports.
    pub fn close_short(&self, dy: u128) -> Result<(u128, Vamm)> {
        if dy >= self.y {
            return Err(MathError::Invalid);
        }
        let y = self.y - dy;
        // Rounding slack from earlier ceils can make ceil(k / y) < x for a dust buyback (worth < 1 lamport).
        // Closes must never fail: charge 0 and keep x. x * y stays >= k since x >= k / y.
        let x = self.x_for_y(y)?.max(self.x);
        let cost = x - self.x;
        Ok((cost, Vamm { x, y, k: self.k }))
    }

    /// True if the mark moved by at most `delta_bps` (either direction) from `self` to `after`.
    /// P'/P = (x' y) / (x y').
    pub fn move_within(&self, after: &Vamm, delta_bps: u128) -> bool {
        let lhs = U256::from(after.x) * U256::from(self.y) * U256::from(BPS);
        let base = U256::from(self.x) * U256::from(after.y);
        lhs <= base * U256::from(BPS + delta_bps) && lhs >= base * U256::from(BPS.saturating_sub(delta_bps))
    }

    /// Largest long notional that moves the mark up by at most delta: x (sqrt(1+d) - 1), rounded down, minus 1.
    pub fn n_max_long(&self, delta_bps: u128) -> Result<u128> {
        let s = isqrt(U256::from(BPS + delta_bps) * U256::from(WAD) * U256::from(WAD) / U256::from(BPS));
        let s = to_u128(s)?;
        Ok(mul_div_floor(self.x, s - WAD, WAD)?.saturating_sub(1))
    }

    /// Largest short notional that moves the mark down by at most delta: x (1 - sqrt(1-d)), rounded down, minus 1.
    pub fn n_max_short(&self, delta_bps: u128) -> Result<u128> {
        if delta_bps >= BPS {
            return Err(MathError::Invalid);
        }
        let sq = U256::from(BPS - delta_bps) * U256::from(WAD) * U256::from(WAD) / U256::from(BPS);
        let mut s = isqrt(sq);
        if s * s < sq {
            s = s + U256::one(); // round sqrt up => smaller n
        }
        let s = to_u128(s)?;
        Ok(mul_div_floor(self.x, WAD - s, WAD)?.saturating_sub(1))
    }

    /// Lamports the vAMM would pay (positive) or charge (negative) to close a net position of
    /// `net_tokens` (positive = net long). Used for the rescale cost (CLAUDE.md 3.9).
    pub fn close_net_value(&self, net_tokens: i128) -> Result<i128> {
        if net_tokens >= 0 {
            to_i128(self.close_long(net_tokens as u128)?.0)
        } else {
            Ok(-to_i128(self.close_short(net_tokens.unsigned_abs())?.0)?)
        }
    }

    /// Rescale both reserves by `scale_wad` at the current mark (CLAUDE.md 3.9).
    pub fn rescaled(&self, scale_wad: u128) -> Result<Vamm> {
        let x = mul_div_floor(self.x, scale_wad, WAD)?;
        let y = mul_div_floor(self.y, scale_wad, WAD)?;
        Vamm::new(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SOL: u128 = 1_000_000_000;

    /// ~$100k coin, lambda_d = 5: x ~ 785 SOL, price ~ 1.39 SOL per 1M tokens.
    fn sample() -> Vamm {
        Vamm::at_activation(157 * SOL, 5, 1_394 * WAD / 1_000_000).unwrap()
    }

    #[test]
    fn open_close_round_trip_is_not_profitable() {
        let v = sample();
        let (dy, v1) = v.open_long(10 * SOL).unwrap();
        let (out, v2) = v1.close_long(dy).unwrap();
        assert!(out <= 10 * SOL);
        assert_eq!(v2.x, v.x);
        assert_eq!(v2.y, v.y);
        let (dy, v1) = v.open_short(10 * SOL).unwrap();
        let (cost, v2) = v1.close_short(dy).unwrap();
        assert!(cost >= 10 * SOL);
        assert_eq!((v2.x, v2.y), (v.x, v.y));
    }

    #[test]
    fn n_max_respects_delta() {
        let v = sample();
        for d in [50u128, 200, 400, 1000] {
            let n = v.n_max_long(d).unwrap();
            let (_, a) = v.open_long(n).unwrap();
            assert!(v.move_within(&a, d), "long d={d}");
            let (_, a) = v.open_long(n + n / 1000 + 10).unwrap();
            assert!(!v.move_within(&a, d), "long n_max not tight d={d}");
            let n = v.n_max_short(d).unwrap();
            let (_, a) = v.open_short(n).unwrap();
            assert!(v.move_within(&a, d), "short d={d}");
            let (_, a) = v.open_short(n + n / 1000 + 10).unwrap();
            assert!(!v.move_within(&a, d), "short n_max not tight d={d}");
        }
        // 2% => ~0.99% of x
        let r = v.n_max_long(200).unwrap() as f64 / v.x as f64;
        assert!((r - 0.00995).abs() < 1e-4, "{r}");
    }

    /// Capacity threshold evidence (run with --ignored --nocapture): for cap fractions c, search adversarially
    /// biased sequences (shorts fill first, longs buy the dip, profitable long closes, re-entry) for the largest
    /// long token holding as a fraction of y0 (20,000 sequences per c, fixed seed). Closing all shorts is executable iff long tokens < y0
    /// (token conservation: y - short_tokens = y0 - long_tokens). Prints the max ratio found per c.
    #[test]
    #[ignore]
    fn capacity_threshold_search() {
        for c_bps in [2500u128, 3000, 3500, 3800, 4000, 4500, 5000] {
            let worst = std::cell::Cell::new(0f64);
            // fixed seed: anyone re-running gets identical numbers
            let mut runner = proptest::test_runner::TestRunner::new_with_rng(
                ProptestConfig::with_cases(20_000),
                proptest::test_runner::TestRng::deterministic_rng(proptest::test_runner::RngAlgorithm::ChaCha),
            );
            let strat = prop::collection::vec((0u8..4, 1u128..10_000), 1..120);
            let _ = runner.run(&strat, |ops| {
                let v0 = Vamm::new(1_000 * SOL, 1_000_000 * SOL).unwrap();
                let cap = v0.x * c_bps / 10_000;
                let mut v = v0;
                let (mut lt, mut ln, mut st, mut sn) = (0u128, 0u128, 0u128, 0u128);
                for (kind, frac) in ops {
                    match kind {
                        0 => { let n = cap.saturating_sub(sn) * frac / 10_000; if let Ok((dy, nv)) = v.open_short(n) { v = nv; st += dy; sn += n; } }
                        1 => { let n = cap.saturating_sub(ln) * frac / 10_000; if let Ok((dy, nv)) = v.open_long(n) { v = nv; lt += dy; ln += n; } }
                        2 => if lt > 0 { let part = (lt * frac / 10_000).max(1).min(lt); let np = crate::margin::entry_part(ln, part, lt).unwrap(); if let Ok((_, nv)) = v.close_long(part) { v = nv; lt -= part; ln -= np; } },
                        _ => if st > 0 { let part = (st * frac / 10_000).max(1).min(st); let np = crate::margin::entry_part(sn, part, st).unwrap(); if let Ok((_, nv)) = v.close_short(part) { v = nv; st -= part; sn -= np; } },
                    }
                    worst.set(worst.get().max(lt as f64 / v0.y as f64));
                }
                Ok(())
            });
            eprintln!("c = {:>4.1}%: max long tokens / y0 found = {:.3}   (shorts-first closed form c/(1-c) = {:.3}, conservative c/(1-c)^2 = {:.3})",
                c_bps as f64 / 100.0, worst.get(), c_bps as f64 / (10_000.0 - c_bps as f64), (c_bps as f64 / 10_000.0) / (1.0 - c_bps as f64 / 10_000.0).powi(2));
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        OpenLong(u128),
        OpenShort(u128),
        Close(usize, u8), // position index, percent to close (1..=100)
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (1u128..50 * SOL).prop_map(Op::OpenLong),
            (1u128..50 * SOL).prop_map(Op::OpenShort),
            (0usize..64, 1u8..=100).prop_map(|(i, p)| Op::Close(i, p)),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(2000)))]

        /// Solvency invariant (CLAUDE.md 3.3 / 6), under the per-side OI cap (entry notional <= 25% of x0):
        /// any sequence of opens and partial closes succeeds, every close always succeeds (closes are never
        /// blocked), and after closing everything in random order the vAMM is back at y0 with x >= x0, so
        /// total trader PnL <= 0 (only rounding dust).
        /// Without the cap this fails: longs can hold more tokens than y0 and shorts can't close first.
        #[test]
        fn solvency(q in 80u128..5_000, mult in 1u32..=10, price_e12 in 1u128..10_000_000, ops in prop::collection::vec(op(), 1..80), order in prop::collection::vec(0usize..1000, 80)) {
            let v0 = match Vamm::at_activation(q * SOL, mult, price_e12 * 1_000_000) { Ok(v) => v, Err(_) => return Ok(()) };
            let cap = v0.x / 4;
            let mut v = v0;
            let mut pos: Vec<(bool, u128, u128)> = vec![]; // (is_long, tokens, entry notional)
            let (mut oi_long, mut oi_short) = (0u128, 0u128);
            let mut cash: i128 = 0; // lamports traders put in minus lamports taken out
            for o in ops {
                match o {
                    Op::OpenLong(n) => if oi_long + n <= cap { if let Ok((dy, nv)) = v.open_long(n) { v = nv; pos.push((true, dy, n)); oi_long += n; cash += n as i128; } },
                    Op::OpenShort(n) => if oi_short + n <= cap { if let Ok((dy, nv)) = v.open_short(n) { v = nv; pos.push((false, dy, n)); oi_short += n; cash -= n as i128; } },
                    Op::Close(i, pct) => {
                        if pos.is_empty() { continue; }
                        let i = i % pos.len();
                        let (long, size, n) = pos[i];
                        let part = (size * pct as u128 / 100).max(1).min(size);
                        let n_part = if part == size { n } else { crate::margin::entry_part(n, part, size).unwrap() };
                        if long { let (out, nv) = v.close_long(part).unwrap(); v = nv; cash -= out as i128; oi_long -= n_part; }
                        else { let (c, nv) = v.close_short(part).unwrap(); v = nv; cash += c as i128; oi_short -= n_part; }
                        pos[i] = (long, size - part, n - n_part);
                        if pos[i].1 == 0 { pos.swap_remove(i); }
                    }
                }
                prop_assert!(U256::from(v.x) * U256::from(v.y) >= v.k);
                prop_assert_eq!(v.x as i128 - v0.x as i128, cash);
            }
            let mut k = 0;
            while !pos.is_empty() {
                let i = order[k % order.len()] % pos.len();
                k += 1;
                let (long, size, _) = pos.swap_remove(i);
                if long { let (out, nv) = v.close_long(size).unwrap(); v = nv; cash -= out as i128; }
                else { let (c, nv) = v.close_short(size).unwrap(); v = nv; cash += c as i128; }
            }
            prop_assert_eq!(v.y, v0.y);
            prop_assert!(v.x >= v0.x);
            prop_assert!(cash >= 0, "traders extracted {}", -cash);
            prop_assert!(cash <= 4, "dust {}", cash);
        }

        /// Each trade is no better for the trader than exact real arithmetic.
        #[test]
        fn rounding_against_trader(q in 80u128..5_000, n in 1u128..100 * SOL) {
            let v = Vamm::at_activation(q * SOL, 5, 1_000_000_000_000).unwrap();
            // exact: tokens received dy <= y - k/(x+n)  <=>  (y - dy)(x + n) >= k
            if let Ok((dy, a)) = v.open_long(n) {
                prop_assert!(U256::from(v.y - dy) * U256::from(v.x + n) >= v.k);
                // close right away: out <= x' - k/(y'+dy)  <=>  (x' - out)(y' + dy) >= k, and out <= n
                let (out, _) = a.close_long(dy).unwrap();
                prop_assert!(U256::from(a.x - out) * U256::from(a.y + dy) >= v.k);
                prop_assert!(out <= n);
            }
            // tokens owed dy >= k/(x-n) - y  <=>  (y + dy)(x - n) >= k
            if let Ok((dy, a)) = v.open_short(n) {
                prop_assert!(U256::from(v.y + dy) * U256::from(v.x - n) >= v.k);
                let (cost, _) = a.close_short(dy).unwrap();
                prop_assert!(cost >= n);
            }
        }
    }
}
