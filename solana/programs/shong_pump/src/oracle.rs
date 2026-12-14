//! Our price/depth oracle for a graduated coin (PumpSwap has no TWAP).
//!
//! Every crank and every trading instruction reads the canonical PumpSwap pool and records it, Uniswap-style:
//! each interval between two updates is charged one price, and a cumulative sum of price x seconds gives
//! time-weighted averages over any window inside the stored history.
//!
//! The price charged for an interval is the MEDIAN of (the pool at the interval's start, the pool now, the price
//! charged for the previous interval). A price pushed and unwound inside one transaction or bundle is only ever one
//! of the three, so it never counts (audit Dec 9 2026; the Elysium hook gets the same property by observing before
//! the first swap of a block). To move the average an attacker has to show the pushed pool at two updates in different
//! seconds, i.e. hold it across slots against arbitrage, or repeat a paid push every second.
//!
//! On Solana that is not enough on its own: two atomic bundles (push, crank, unwind; later push, crank, unwind) show
//! the pushed pool at two updates with no arbitrage risk (review Dec 9 2026). So the charged price and depth may
//! also only move a bounded amount per second of elapsed time (at most `CLAMP_SECS` seconds counted per update): price
//! 1%/s up and down, depth up 0.2%/s and down 10%/s. A pushed value only nudges the averages; moving them far means
//! repeating a paid push before every update for as long as it should count. Price is symmetric because a lower
//! price is not conservative (long opens, short closes and long liquidations use it; internal audit Dec 10 2026);
//! depth may fall fast because lower depth only shrinks caps and steepens the skew charge.
//!
//! A new oracle starts unconfirmed: its history restarts at the first two agreeing readings in different seconds.
//!
//! Spot: price = (quote_vault + virtual_quote_reserves) / base (PumpSwap prices with the virtual reserve migration
//! leaves; reading the vaults alone undershoots by ~20% at graduation). Depth = the same effective SOL reserve.
use crate::engine::{Feed, Px, EErr, R, FAST_WINDOW};
use anchor_lang::prelude::*;
use sollaunch_math::fp::{mul_div_floor, WAD};

/// 240 observations at least 16 s apart: >= 64 minutes of history (the slow window is 60 minutes); fits the
/// 10 KB limit on accounts created inside an instruction.
pub const SLOTS: usize = 240;
pub const SPACING: u64 = 16;

#[zero_copy]
#[derive(Default)]
pub struct Obs {
    pub ts: u64,
    pub cum_px: [u8; 16],
    pub cum_depth: [u8; 16],
}

#[account(zero_copy)]
pub struct Oracle {
    pub mint: Pubkey,
    /// time of the last update, and what the pool showed then (it applies until the next update)
    pub last_ts: u64,
    pub last_px: [u8; 16],
    pub last_depth: [u8; 16],
    /// running sums up to last_ts
    pub cum_px: [u8; 16],
    pub cum_depth: [u8; 16],
    pub first_ts: u64,
    pub head: u32,
    pub count: u32,
    pub obs: [Obs; SLOTS],
    /// the price/depth charged for the previous interval (median input; appended so earlier offsets stay put)
    pub prev_px: [u8; 16],
    pub prev_depth: [u8; 16],
    /// 0 until every reading for `CONFIRM_SECS` agrees (within `CONFIRM_BPS`) with the first one of the streak; the
    /// history then restarts there, at the LOWEST depth seen since `init_market`. `init` takes one unfiltered reading, which
    /// a single bundle can fake (Neon reviews Dec 10 2026), so nothing before confirmation counts and a market can't
    /// activate on an unconfirmed oracle. Faking needs every crank for `CONFIRM_SECS`, honest keepers' included;
    /// blocking needs a push past `CONFIRM_BPS` at least once per `CONFIRM_SECS`, paid every time.
    pub confirmed: u64,
    /// the streak's first reading, and the lowest depth since init_market
    pub anchor_px: [u8; 16],
    pub anchor_depth: [u8; 16],
    pub min_depth: [u8; 16],
}

/// every reading in a confirmation streak must be within this of the streak's first reading
pub const CONFIRM_BPS: u128 = 500;
/// how long a confirmation streak must last
pub const CONFIRM_SECS: u64 = 15;
fn near(a: u128, b: u128) -> R<bool> {
    let tol = mul_div_floor(a.max(b), CONFIRM_BPS, 10_000)?;
    Ok(a.abs_diff(b) <= tol)
}

fn median3(a: u128, b: u128, c: u128) -> u128 {
    a.max(b).min(a.min(b).max(c))
}

/// seconds of elapsed time counted per update for the per-second limits (a long gap can't be spent in one jump)
pub const CLAMP_SECS: u64 = 10;
/// per-second limits, in basis points: price up / down, depth up / down.
/// Price is symmetric: a lower charged price is NOT conservative (long opens and short closes fill at it, and long
/// liquidations trigger on it), so a fast down limit was a cheap ratchet (internal audit Dec 10 2026). Depth may
/// fall fast: lower depth only shrinks caps and steepens the skew charge.
pub const PX_UP_BPS: u128 = 100;
pub const PX_DN_BPS: u128 = 100;
pub const DEPTH_UP_BPS: u128 = 20;
pub const DEPTH_DN_BPS: u128 = 1000;

/// `x` limited to [prev / (1 + dn*t), prev * (1 + up*t)] (t = elapsed seconds, at most CLAMP_SECS)
fn step(prev: u128, x: u128, dt: u64, up_bps: u128, dn_bps: u128) -> R<u128> {
    if prev == 0 {
        return Ok(x);
    }
    let t = dt.min(CLAMP_SECS) as u128;
    let hi = prev.checked_add(mul_div_floor(prev, up_bps * t, 10_000)?).ok_or(EErr::Math)?;
    let lo = mul_div_floor(prev, 10_000, 10_000 + dn_bps * t)?;
    Ok(x.clamp(lo, hi))
}

fn get(b: &[u8; 16]) -> u128 {
    u128::from_le_bytes(*b)
}
fn put(b: &mut [u8; 16], v: u128) {
    *b = v.to_le_bytes();
}

impl Oracle {
    pub const SIZE: usize = 8 + std::mem::size_of::<Oracle>();

    pub fn init(&mut self, mint: Pubkey, now: u64, px: u128, depth: u128) {
        self.mint = mint;
        self.last_ts = now;
        self.first_ts = now;
        put(&mut self.last_px, px);
        put(&mut self.last_depth, depth);
        put(&mut self.prev_px, px);
        put(&mut self.prev_depth, depth);
        self.head = 0;
        self.count = 1;
        self.obs[0] = Obs { ts: now, cum_px: [0; 16], cum_depth: [0; 16] };
        put(&mut self.cum_px, 0);
        put(&mut self.cum_depth, 0);
        self.confirmed = 0;
        put(&mut self.anchor_px, px);
        put(&mut self.anchor_depth, depth);
        put(&mut self.min_depth, depth);
    }

    /// the depth last charged
    pub fn depth_now(&self) -> u128 {
        get(&self.prev_depth)
    }

    pub fn is_confirmed(&self) -> bool {
        self.confirmed != 0
    }

    /// Record the pool as seen now.
    pub fn update(&mut self, now: u64, px: u128, depth: u128) -> R<()> {
        if self.confirmed == 0 {
            let mint = self.mint;
            // any reading (same second included) off the streak's first one starts a new streak at this reading
            // the lowest depth since init_market carries across streaks: a depth that only appears in a later streak
            // (a push held for CONFIRM_SECS, or real growth) still has to rise slowly after confirmation
            let lo_all = depth.min(get(&self.min_depth));
            if !near(px, get(&self.anchor_px))? || !near(depth, get(&self.anchor_depth))? {
                self.init(mint, now, px, depth);
                put(&mut self.min_depth, lo_all);
                return Ok(());
            }
            let lo = depth.min(get(&self.min_depth));
            put(&mut self.min_depth, lo);
            if now >= self.first_ts.saturating_add(CONFIRM_SECS) {
                // confirmed: the history restarts here, discarding everything before it, at the streak's lowest depth
                self.init(mint, now, px, lo);
                self.confirmed = 1;
            }
            return Ok(());
        }
        if now > self.last_ts {
            let dt = (now - self.last_ts) as u128;
            let dts = now - self.last_ts;
            let px_c = step(get(&self.prev_px), median3(get(&self.last_px), px, get(&self.prev_px)), dts, PX_UP_BPS, PX_DN_BPS)?;
            let dp_c = step(get(&self.prev_depth), median3(get(&self.last_depth), depth, get(&self.prev_depth)), dts, DEPTH_UP_BPS, DEPTH_DN_BPS)?;
            put(&mut self.prev_px, px_c);
            put(&mut self.prev_depth, dp_c);
            let cp = get(&self.cum_px).checked_add(px_c.checked_mul(dt).ok_or(EErr::Math)?).ok_or(EErr::Math)?;
            let cd = get(&self.cum_depth).checked_add(dp_c.checked_mul(dt).ok_or(EErr::Math)?).ok_or(EErr::Math)?;
            put(&mut self.cum_px, cp);
            put(&mut self.cum_depth, cd);
            self.last_ts = now;
            let h = self.head as usize;
            if now >= self.obs[h].ts + SPACING {
                let n = (h + 1) % SLOTS;
                self.obs[n] = Obs { ts: now, cum_px: self.cum_px, cum_depth: self.cum_depth };
                self.head = n as u32;
                if (self.count as usize) < SLOTS {
                    self.count += 1;
                }
            }
        }
        put(&mut self.last_px, px);
        put(&mut self.last_depth, depth);
        Ok(())
    }

    /// cumulative sums at `now`: the last CHARGED values extend flat to now (never the raw last reading, which may be
    /// a push unwound in the same bundle)
    fn cum_now(&self, now: u64) -> R<(u128, u128)> {
        let dt = now.saturating_sub(self.last_ts) as u128;
        Ok((
            get(&self.cum_px).checked_add(get(&self.prev_px).checked_mul(dt).ok_or(EErr::Math)?).ok_or(EErr::Math)?,
            get(&self.cum_depth).checked_add(get(&self.prev_depth).checked_mul(dt).ok_or(EErr::Math)?).ok_or(EErr::Math)?,
        ))
    }

    /// the price last charged (the oracle's filtered view of the pool)
    pub fn charged_px(&self) -> u128 {
        get(&self.prev_px)
    }

    /// cumulative sums at time `t` (inside the stored history), interpolated between observations
    fn cum_at(&self, t: u64, now: u64) -> R<(u128, u128)> {
        let oldest = (self.head as usize + SLOTS + 1 - self.count as usize) % SLOTS;
        if t < self.obs[oldest].ts {
            return Err(EErr::OracleStale); // not enough history
        }
        // newest first: the first observation at or before t, and the point after it
        let mut after = (self.last_ts, get(&self.cum_px), get(&self.cum_depth));
        if t >= self.last_ts {
            let (p, d) = self.cum_now(now)?;
            let dt = (now - self.last_ts) as u128;
            // inside the flat tail: linear in time
            let back = (now - t) as u128;
            let lp = get(&self.prev_px);
            let ld = get(&self.prev_depth);
            let _ = dt;
            return Ok((p - lp * back, d - ld * back));
        }
        for k in 0..self.count as usize {
            let i = (self.head as usize + SLOTS - k) % SLOTS;
            let o = &self.obs[i];
            if o.ts <= t {
                let (cp0, cd0) = (get(&o.cum_px), get(&o.cum_depth));
                if o.ts == t || after.0 == o.ts {
                    return Ok((cp0, cd0));
                }
                let span = (after.0 - o.ts) as u128;
                let part = (t - o.ts) as u128;
                let cp = cp0 + mul_div_floor(after.1 - cp0, part, span)?;
                let cd = cd0 + mul_div_floor(after.2 - cd0, part, span)?;
                return Ok((cp, cd));
            }
            after = (o.ts, get(&o.cum_px), get(&o.cum_depth));
        }
        Err(EErr::OracleStale)
    }

    /// (average price, average depth) over the last `w` seconds
    pub fn twap(&self, w: u32, now: u64) -> R<(u128, u128)> {
        if w == 0 {
            return Err(EErr::BadParams);
        }
        let (p1, d1) = self.cum_now(now)?;
        let (p0, d0) = self.cum_at(now - w as u64, now)?;
        Ok(((p1 - p0) / w as u128, (d1 - d0) / w as u128))
    }

    pub fn history(&self, now: u64) -> u64 {
        let oldest = (self.head as usize + SLOTS + 1 - self.count as usize) % SLOTS;
        now.saturating_sub(self.obs[oldest].ts)
    }
}

/// price (WAD lamports per raw token unit) and depth (lamports) from PumpSwap reserves
pub fn spot_from_reserves(base: u64, quote_vault: u64, virtual_quote: i128) -> R<(u128, u128)> {
    let q = (quote_vault as i128).checked_add(virtual_quote).ok_or(EErr::Math)?;
    if base == 0 || q <= 0 {
        return Err(EErr::OracleStale);
    }
    let q = q as u128;
    Ok((mul_div_floor(q, WAD, base as u128)?, q))
}

/// The engine's view of one market at one moment: the oracle (already updated with `spot`/`depth`) and the live pool.
pub struct View<'a> {
    pub o: &'a Oracle,
    pub now: u64,
    pub spot: u128,
}

impl<'a> View<'a> {
    fn px_over(&self, w: u32) -> R<u128> {
        Ok(self.o.twap(w, self.now)?.0)
    }
    /// longest available window up to `w`, halving (VaultPerp._slowPrice)
    fn longest(&self, mut w: u32) -> R<u128> {
        while w >= FAST_WINDOW {
            if let Ok(p) = self.px_over(w) {
                return Ok(p);
            }
            w /= 2;
        }
        self.px_over(FAST_WINDOW)
    }
}

impl<'a> Feed for View<'a> {
    fn prices(&self, slow_window: u32) -> R<Px> {
        let fast = self.px_over(FAST_WINDOW)?;
        let slow = self.longest(slow_window)?;
        Ok(Px { spot: self.spot, fast, slow })
    }
    fn period_price(&self, dt: u64, slow_window: u32) -> R<u128> {
        let w = dt.clamp(FAST_WINDOW as u64, u32::MAX as u64) as u32;
        self.px_over(w).or_else(|_| self.longest(slow_window))
    }
    fn fast(&self) -> R<u128> {
        self.px_over(FAST_WINDOW)
    }
    fn depth(&self) -> R<u128> {
        Ok(self.o.twap(FAST_WINDOW, self.now)?.1)
    }
    fn close_only_depth(&self) -> R<u128> {
        let short = self.o.twap(FAST_WINDOW, self.now)?.1;
        let mut w = 3600u32;
        let long = loop {
            if let Ok((_, d)) = self.o.twap(w, self.now) {
                break d;
            }
            if w <= FAST_WINDOW {
                break short;
            }
            w /= 2;
        };
        // thin on BOTH averages (as ShongHook.closeOnlyDepth): the larger must be below the threshold (review Dec 9 2026)
        Ok(short.max(long))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// an oracle already confirmed at (now, px, depth): the tests below are about behaviour after confirmation
    fn start(o: &mut Oracle, now: u64, px: u128, depth: u128) {
        o.init(Pubkey::default(), now, px, depth);
        o.confirmed = 1;
    }

    /// Neon review Dec 10 2026: one bundle at graduation (push 20x, init_market, unwind) used to anchor the charged
    /// price at 20x for minutes. Now nothing before two agreeing readings counts.
    #[test]
    fn a_poisoned_first_reading_is_discarded() {
        let mut o = fresh();
        let (p, d) = (1_000u128 * WAD, 85u128 * 1_000_000_000);
        o.init(Pubkey::default(), 0, 20 * p, 380 * d / 85); // the bundle's pushed pool at init_market
        o.update(1, 20 * p, 380 * d / 85).unwrap(); // the attacker's second bundle agrees
        assert!(!o.is_confirmed());
        o.update(5, p, d).unwrap(); // honest crank: disagrees, new streak at the honest reading
        assert!(!o.is_confirmed());
        let mut t = 5;
        while !o.is_confirmed() {
            t += 5;
            o.update(t, p, d).unwrap();
        }
        assert_eq!(t, 5 + CONFIRM_SECS);
        assert_eq!(o.charged_px(), p);
        assert_eq!(o.depth_now(), d);
        assert_eq!(o.history(t), 0);
        let start = t;
        while t < start + 65 {
            t += 5;
            o.update(t, p, d).unwrap();
        }
        assert_eq!(o.twap(60, t).unwrap(), (p, d));
    }

    /// Neon review Dec 10 2026 (B): pushed bundles at init and a second later can't confirm while an honest keeper
    /// cranks inside the streak; a streak confirms at its lowest depth
    #[test]
    fn confirmation_cannot_fake_depth() {
        let mut o = fresh();
        let sol = 1_000_000_000u128;
        o.init(Pubkey::default(), 0, 5 * WAD, 190 * sol); // bundle 1: init_market at a 5x push
        o.update(1, 5 * WAD, 190 * sol).unwrap(); // bundle 2 agrees
        o.update(5, WAD, 85 * sol).unwrap(); // honest crank breaks the streak
        for t in [6u64, 10, 15, 20] {
            o.update(t, WAD, 85 * sol).unwrap();
        }
        assert!(o.is_confirmed());
        assert_eq!(o.charged_px(), WAD);
        assert_eq!(o.depth_now(), 85 * sol);
        // a streak whose readings drift up within the tolerance confirms at its LOWEST depth
        let mut o = fresh();
        o.init(Pubkey::default(), 0, WAD, 85 * sol);
        o.update(8, WAD, 89 * sol).unwrap();
        o.update(15, WAD, 89 * sol).unwrap();
        assert!(o.is_confirmed());
        assert_eq!(o.depth_now(), 85 * sol);
    }

    /// Neon review Dec 10 2026 (A): a 1% push right after each honest crank no longer resets the streak (5% tolerance);
    /// blocking needs a push past 5% inside every 15 s
    #[test]
    fn small_pushes_do_not_block_confirmation() {
        let mut o = fresh();
        o.init(Pubkey::default(), 0, WAD, 100);
        let mut t = 0;
        while t < CONFIRM_SECS {
            t += 5;
            o.update(t, WAD, 100).unwrap();
            o.update(t, WAD * 102 / 100, 101).unwrap(); // same-second 2% backrun
        }
        assert!(o.is_confirmed());
        // a 6% push resets the streak (any reading, same second included)
        let mut o = fresh();
        o.init(Pubkey::default(), 0, WAD, 100);
        o.update(5, WAD, 100).unwrap();
        o.update(5, WAD * 106 / 100, 100).unwrap();
        o.update(15, WAD, 100).unwrap();
        assert!(!o.is_confirmed());
    }

    /// the program e2e's case: depth jumps and holds during the first streak; it still starts at the init depth
    /// and has to rise at 0.2%/s after confirmation (so a push held for CONFIRM_SECS can't fake activation)
    #[test]
    fn a_held_depth_jump_before_confirmation_still_rises_slowly() {
        let mut o = fresh();
        let sol = 1_000_000_000u128;
        o.init(Pubkey::default(), 0, WAD, 85 * sol);
        let mut t = 0;
        while !o.is_confirmed() {
            t += 2;
            o.update(t, WAD, 160 * sol).unwrap();
        }
        assert_eq!(o.depth_now(), 85 * sol);
    }

    #[test]
    fn readings_in_the_same_second_never_confirm() {
        let mut o = fresh();
        o.init(Pubkey::default(), 0, WAD, 100);
        o.update(0, WAD, 100).unwrap();
        o.update(CONFIRM_SECS - 1, WAD, 100).unwrap();
        assert!(!o.is_confirmed());
        o.update(CONFIRM_SECS, WAD, 100).unwrap();
        assert!(o.is_confirmed());
    }

    fn fresh() -> Box<Oracle> {
        // zero-initialised like a new account
        let o: Box<Oracle> = unsafe { Box::new(std::mem::zeroed()) };
        o
    }

    #[test]
    fn twap_is_time_weighted_and_resists_a_one_moment_spike() {
        let mut o = fresh();
        let p = 1_000u128 * WAD;
        start(&mut o, 0, p, 100);
        for t in (5..=600).step_by(5) {
            o.update(t, p, 100).unwrap();
        }
        assert_eq!(o.twap(60, 600).unwrap().0, p);
        // a 10x spike recorded at t=601 and reverted at t=602 doesn't move the average at all (median of three)
        o.update(601, p * 10, 100).unwrap();
        o.update(602, p, 100).unwrap();
        let (a, _) = o.twap(60, 602).unwrap();
        assert_eq!(a, p);
        // the slow average barely moves
        let (s, _) = o.twap(600, 602).unwrap();
        assert!(s < p + p * 2 / 100);
    }

    #[test]
    fn a_push_unwound_inside_one_bundle_never_counts() {
        let mut o = fresh();
        let p = 1_000u128 * WAD;
        start(&mut o, 0, p, 100);
        for t in (5..=600).step_by(5) {
            o.update(t, p, 100).unwrap();
        }
        // attacker: push 10x, observe, unwind (same second), then the next honest update 5 s later
        o.update(601, p * 10, 1_000).unwrap();
        o.update(601, p, 100).unwrap(); // a second observation in the same bundle after the unwind
        o.update(606, p, 100).unwrap();
        assert_eq!(o.twap(60, 606).unwrap(), (p, 100));
        // without the unwind observation: the pushed price is one of three inputs, so the median ignores it
        o.update(611, p * 10, 1_000).unwrap();
        o.update(616, p, 100).unwrap();
        assert_eq!(o.twap(60, 616).unwrap(), (p, 100));
        // a real move counts, at the per-second limit: a doubling is fully charged after ~100 s of updates
        let mut t = 616;
        for _ in 0..30 {
            t += 5;
            o.update(t, 2 * p, 100).unwrap();
        }
        assert_eq!(get(&o.prev_px), 2 * p);
        assert_eq!(o.twap(30, t).unwrap().0, 2 * p);
    }

    /// Review Dec 9 2026: two atomic bundles (push, crank, unwind at t; push, op, unwind at t + 2 s) show the pushed
    /// pool at two updates. With the per-second limit that moves the 60 s average by well under 1%.
    #[test]
    fn two_atomic_bundles_barely_move_the_averages() {
        let mut o = fresh();
        let (p, d) = (1_000u128 * WAD, 150u128);
        start(&mut o, 0, p, d);
        let mut t = 0;
        while t < 900 {
            t += 5;
            o.update(t, p, d).unwrap();
        }
        // 50x price and 2x depth, pushed and unwound in two bundles 2 s apart, honest cranks every 5 s around them
        o.update(t + 1, 50 * p, 2 * d).unwrap();
        o.update(t + 3, 50 * p, 2 * d).unwrap();
        let (fp, fd) = o.twap(60, t + 3).unwrap();
        assert!(fp <= p + p / 100, "fast price after the 2nd bundle {fp}");
        assert!(fd <= d + 1, "fast depth after the 2nd bundle {fd}");
        for k in 1..=12 {
            o.update(t + 3 + 5 * k, p, d).unwrap();
        }
        // worst case over the minute that follows: < 1%
        let (fp, _) = o.twap(60, t + 63).unwrap();
        assert!(fp <= p + p / 100, "fast price a minute later {fp}");
        // and the same attacker repeating the push before every honest crank for a full minute moves it < 50%,
        // at ~12 round trips of a 50x push (thousands of SOL in fees on a 150 SOL pool)
        let t0 = t + 63;
        for k in 0..12 {
            o.update(t0 + 5 * k + 1, 50 * p, 2 * d).unwrap();
            o.update(t0 + 5 * k + 5, p, d).unwrap();
        }
        let (fp, fd) = o.twap(60, t0 + 60).unwrap();
        assert!(fp < p + p / 2, "sustained attack {fp}");
        assert!(fd < d + d / 10, "sustained depth attack {fd}");
    }

    /// internal audit Dec 10 2026: with a 10%/s down limit, two bundles after each honest crank ratcheted the charged
    /// price to ~1/3 in ~15 s (cheap long opens / short closes, forced long liquidations). Down is now as slow as up.
    #[test]
    fn down_pushes_cannot_ratchet_the_price() {
        let mut o = fresh();
        let (p, d) = (1_000u128 * WAD, 150u128 * 1_000_000_000);
        start(&mut o, 0, p, d);
        let mut t = 0;
        while t < 900 {
            t += 5;
            o.update(t, p, d).unwrap();
        }
        // a full minute of the attack: honest crank, then two bundles pushing spot to 1/10 (2 s and 4 s later)
        for _ in 0..12 {
            o.update(t + 1, p / 10, d).unwrap();
            o.update(t + 3, p / 10, d).unwrap();
            t += 5;
            o.update(t, p, d).unwrap();
        }
        let (fp, _) = o.twap(60, t).unwrap();
        assert!(fp > p * 85 / 100, "fast price after a minute of down pushes {fp}");
        // ~2% per 5 s cycle, the same rate as up, for ~24 round trips of a -90% push (~60 SOL of fees at 150 SOL depth)
        assert!(o.charged_px() > p * 75 / 100, "charged price {}", o.charged_px());
    }

    #[test]
    fn depth_can_only_rise_slowly() {
        let mut o = fresh();
        let sol = 1_000_000_000u128;
        start(&mut o, 0, WAD, 85 * sol);
        // a genuine jump from 85 to 151 SOL of depth takes minutes to show in the 60 s average
        let mut t = 0;
        while t < 120 {
            t += 5;
            o.update(t, WAD, 151 * sol).unwrap();
        }
        assert!(o.twap(60, t).unwrap().1 < 150 * sol);
        while t < 600 {
            t += 5;
            o.update(t, WAD, 151 * sol).unwrap();
        }
        assert_eq!(o.twap(60, t).unwrap().1, 151 * sol);
    }

    #[test]
    fn needs_history_and_extrapolates_flat_when_quiet() {
        let mut o = fresh();
        start(&mut o, 1_000, 7 * WAD, 5);
        assert!(o.twap(60, 1_030).is_err());
        assert_eq!(o.twap(60, 1_100).unwrap(), (7 * WAD, 5));
        // long quiet stretch: the last charged price holds; one new reading after the gap isn't trusted on its own
        // (median), and a confirmed one moves the charge by at most CLAMP_SECS seconds' worth (+10%)
        o.update(5_000, 9 * WAD, 5).unwrap();
        assert_eq!(o.twap(60, 9_000).unwrap().0, 7 * WAD);
        o.update(9_000, 9 * WAD, 5).unwrap();
        assert_eq!(o.charged_px(), 7 * WAD + 7 * WAD / 10);
    }

    #[test]
    fn interpolates_between_observations_and_wraps_the_ring() {
        let mut o = fresh();
        start(&mut o, 0, WAD, 1);
        let mut t = 0;
        for k in 0..2_000u64 {
            t += 7 + (k % 11);
            o.update(t, WAD * (1 + (k % 5) as u128), 1).unwrap();
        }
        // history covers more than the slow window and averages stay inside the price range
        assert!(o.history(t) >= 3_600);
        let (a, _) = o.twap(3_600, t).unwrap();
        assert!(a >= WAD && a <= 5 * WAD);
        assert!(o.twap(4_200, t + 5_000).is_err() || o.history(t + 5_000) >= 4_200);
    }

    #[test]
    fn reserves_include_the_virtual_quote() {
        // graduation: 67.4 SOL in the vault + 17.6 SOL virtual over 206.9M tokens
        let (px, q) = spot_from_reserves(206_900_000_000_000, 67_405_854_000, 17_580_000_000).unwrap();
        assert_eq!(q, 84_985_854_000);
        assert_eq!(px, mul_div_floor(q, WAD, 206_900_000_000_000).unwrap());
    }
}
