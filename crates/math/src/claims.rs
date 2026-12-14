//! Pro-rata claim book for settled PnL (fifth review, item 6: claim priority).
//!
//! Under settled PnL a winner's gain that losers have not paid in yet waits as an owed claim. The fourth-review
//! ledger paid those claims first-come from the PnL pool, so whoever collected first was paid in full and a
//! later default fell on the rest. This book removes collection order from the outcome:
//!
//! * Every lamport that reaches the PnL pool while claims are outstanding is distributed at once, pro rata to
//!   every outstanding claim (`distribute`). Collecting (`touch`) only moves money already allocated to the
//!   claimant; it never takes money from another claimant, so the order of collection cannot matter.
//! * A gain realised while no claim is outstanding is paid from the pool at once (the caller's job); a gain
//!   realised while claims are outstanding joins the book and shares later money pro rata with them.
//! * O(1) per operation (a cumulative product index, as in Liquity's stability pool), so the on-chain program
//!   can run it: no iteration over claimants except at final settlement, which is batched anyway.
//!
//! Index: `r` is the fraction of a claim still outstanding since the start of the epoch (WAD). A claim of `amt`
//! snapshotted at index `r0` has `amt * r / r0` left. A distribution of `pay` against `total` multiplies `r` by
//! `(total - pay) / total`. When `r` falls below 1e9 it is multiplied by 1e9 and `scale` increments (keeps
//! precision). A distribution that pays everything in full starts a new epoch (every older claim is paid).
//!
//! Rounding is against the claimant (remaining rounded up, so paid rounded down). The dust stays in
//! `claimable`, which is real money in the vault: the book can never pay out more than was distributed.

use crate::fp::*;

const SCALE: u128 = 1_000_000_000;

/// One claimant's claim, snapshotted at the book's index. On chain it lives in the claimant's own account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Snap {
    pub amt: u128,
    pub epoch: u64,
    pub scale: u32,
    pub r: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimBook {
    pub epoch: u64,
    pub scale: u32,
    pub r: u128,
    /// Outstanding (unpaid) claims in total, exact.
    pub total: u128,
    /// Money already distributed to claimants and not yet collected (part of the vault).
    pub claimable: u128,
    snap: Vec<Snap>,
}

impl ClaimBook {
    pub fn new(slots: usize) -> Self {
        ClaimBook { epoch: 0, scale: 0, r: WAD, total: 0, claimable: 0, snap: vec![Snap::default(); slots] }
    }

    /// The aggregate book alone (no slots): the on-chain form, where each claimant's `Snap` lives in its own
    /// account and is passed to the `*_snap` methods.
    pub fn from_parts(epoch: u64, scale: u32, r: u128, total: u128, claimable: u128) -> Self {
        ClaimBook { epoch, scale, r, total, claimable, snap: Vec::new() }
    }

    /// What is still owed on an external snapshot (rounded up).
    pub fn remaining_snap(&self, s: &Snap) -> Result<u128> {
        if s.amt == 0 || s.epoch < self.epoch {
            return Ok(0);
        }
        let mut x = mul_div_ceil(s.amt, self.r, s.r)?;
        for _ in s.scale..self.scale {
            x = x.div_ceil(SCALE);
        }
        Ok(x.min(s.amt))
    }

    /// Collect an external snapshot: returns the money distributed to it so far and re-snapshots it.
    pub fn touch_snap(&mut self, s: &mut Snap) -> Result<u128> {
        let rem = self.remaining_snap(s)?;
        let paid = (s.amt - rem).min(self.claimable);
        self.claimable -= paid;
        *s = Snap { amt: rem, epoch: self.epoch, scale: self.scale, r: self.r };
        Ok(paid)
    }

    /// Add a claim to an external snapshot (collects it first; returns what was collected).
    pub fn add_snap(&mut self, s: &mut Snap, amt: u128) -> Result<u128> {
        let paid = self.touch_snap(s)?;
        s.amt = checked_add(s.amt, amt)?;
        self.total = checked_add(self.total, amt)?;
        Ok(paid)
    }

    pub fn slots(&self) -> usize {
        self.snap.len()
    }

    /// What is still owed to slot k (not yet covered by any distribution), rounded up.
    pub fn remaining(&self, k: usize) -> Result<u128> {
        self.remaining_snap(&self.snap[k])
    }

    /// The claim recorded for slot k: collected-or-not distributions plus what is still owed.
    /// (Distributed-but-uncollected money for k is `entitled(k) - remaining(k)`.)
    pub fn entitled(&self, k: usize) -> u128 {
        self.snap[k].amt
    }

    /// Slot k's snapshot (read-only; used by the differential tests of the Solidity port).
    pub fn snap(&self, k: usize) -> Snap {
        self.snap[k]
    }

    /// Collect slot k: returns the money distributed to it so far (moved out of `claimable`), and re-snapshots
    /// the remaining claim at the current index. Order-independent: it only takes k's own allocation.
    pub fn touch(&mut self, k: usize) -> Result<u128> {
        let mut s = self.snap[k];
        let paid = self.touch_snap(&mut s)?;
        self.snap[k] = s;
        Ok(paid)
    }

    /// Add a new claim of `amt` to slot k (collects k first; returns what was collected).
    pub fn add(&mut self, k: usize, amt: u128) -> Result<u128> {
        let mut s = self.snap[k];
        let paid = self.add_snap(&mut s, amt)?;
        self.snap[k] = s;
        Ok(paid)
    }

    /// Distribute up to `pool` lamports pro rata to every outstanding claim. Returns the amount used.
    pub fn distribute(&mut self, pool: u128) -> Result<u128> {
        if self.total == 0 || pool == 0 {
            return Ok(0);
        }
        if pool >= self.total {
            let used = self.total;
            self.claimable = checked_add(self.claimable, used)?;
            self.total = 0;
            self.epoch += 1;
            self.scale = 0;
            self.r = WAD;
            return Ok(used);
        }
        // remaining fraction rounded up (against claimants); never reaches 0 because total - pool >= 1
        self.r = mul_div_ceil(self.r, self.total - pool, self.total)?;
        self.total -= pool;
        self.claimable = checked_add(self.claimable, pool)?;
        while self.r < SCALE {
            self.r *= SCALE;
            self.scale += 1;
        }
        Ok(pool)
    }

    /// Final loss allocation (settlement only; iterates every slot): write off up to `amount` pro rata against
    /// every outstanding claim. Slots must have been collected (`touch`) first by the caller, so the write-off
    /// is applied to current amounts. Returns the amount written off.
    pub fn write_off(&mut self, amount: u128) -> Result<u128> {
        let outstanding: u128 = (0..self.snap.len()).map(|k| self.remaining(k).unwrap_or(0)).sum();
        if amount == 0 || outstanding == 0 {
            return Ok(0);
        }
        let take = amount.min(outstanding);
        let mut done = 0u128;
        for k in 0..self.snap.len() {
            let rem = self.remaining(k)?;
            let h = mul_div_ceil(rem, take, outstanding)?.min(rem).min(take - done);
            self.snap[k] = Snap { amt: rem - h, epoch: self.epoch, scale: self.scale, r: self.r };
            done += h;
        }
        // resynchronise the exact total with the (rounded) per-slot amounts
        self.total = (0..self.snap.len()).map(|k| self.snap[k].amt).sum();
        Ok(done)
    }

    /// Sum of what is still owed, slot by slot (rounded up per slot; >= `total` by at most rounding dust).
    pub fn outstanding_sum(&self) -> Result<u128> {
        let mut s = 0u128;
        for k in 0..self.snap.len() {
            s += self.remaining(k)?;
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn two_claims_half_paid_each_regardless_of_order() {
        // the fifth review's example: two 5 SOL claims, 5 SOL collected, then nothing more ever arrives
        for first in [0usize, 1] {
            let mut b = ClaimBook::new(2);
            b.add(0, 5_000_000_000).unwrap();
            b.add(1, 5_000_000_000).unwrap();
            assert_eq!(b.distribute(5_000_000_000).unwrap(), 5_000_000_000);
            let a = b.touch(first).unwrap();
            let c = b.touch(1 - first).unwrap();
            assert_eq!((a, c), (2_500_000_000, 2_500_000_000), "each gets half, whoever collects first");
            assert_eq!(b.remaining(0).unwrap(), 2_500_000_000);
            assert_eq!(b.remaining(1).unwrap(), 2_500_000_000);
        }
    }

    #[test]
    fn full_payment_starts_new_epoch() {
        let mut b = ClaimBook::new(3);
        b.add(0, 100).unwrap();
        b.distribute(40).unwrap();
        b.add(1, 50).unwrap(); // joins after the first distribution
        assert_eq!(b.distribute(1_000).unwrap(), 110); // 60 + 50 outstanding
        assert_eq!(b.touch(0).unwrap(), 100);
        assert_eq!(b.touch(1).unwrap(), 50);
        assert_eq!(b.total, 0);
        b.add(2, 7).unwrap();
        assert_eq!(b.remaining(2).unwrap(), 7);
        assert_eq!(b.remaining(0).unwrap(), 0);
    }

    #[derive(Debug, Clone)]
    enum Op {
        Add(usize, u64),
        Dist(u64),
        Touch(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0usize..6, 1u64..50_000_000_000).prop_map(|(k, a)| Op::Add(k, a)),
            (0u64..60_000_000_000).prop_map(Op::Dist),
            (0usize..6).prop_map(Op::Touch),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(
            std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(2_000)))]

        /// Order independence and backing: (1) money collected never exceeds money distributed; (2) after any
        /// sequence, collecting every slot in two different orders gives each slot the same amount; (3) each
        /// slot's (collected + remaining) equals what it was owed, up to 1 lamport of rounding per operation,
        /// rounded against the claimant; (4) a distribution shares money pro rata: every slot outstanding at
        /// that time receives the same fraction of its claim.
        #[test]
        fn pro_rata_and_order_independent(ops in prop::collection::vec(op(), 1..80), perm in Just(()).prop_perturb(|_, mut rng| {
            let mut v: Vec<usize> = (0..6).collect();
            for i in (1..6).rev() { let j = (rng.next_u32() as usize) % (i + 1); v.swap(i, j); } v })) {
            let mut b = ClaimBook::new(6);
            let mut owed = [0u128; 6]; // exact claims added
            let mut got = [0u128; 6]; // collected
            let mut distributed = 0u128;
            let mut nops = 0u128;
            for o in &ops {
                nops += 1;
                match *o {
                    Op::Add(k, a) => { got[k] += b.add(k, a as u128).unwrap(); owed[k] += a as u128; }
                    Op::Dist(p) => {
                        // fraction check: every outstanding slot's remaining shrinks by the same factor
                        let before: Vec<u128> = (0..6).map(|k| b.remaining(k).unwrap()).collect();
                        let t = b.total;
                        let used = b.distribute(p as u128).unwrap();
                        distributed += used;
                        if t > 0 && used < t {
                            for k in 0..6 {
                                if before[k] > 1_000_000 {
                                    let after = b.remaining(k).unwrap();
                                    let want = before[k] as f64 * (t - used) as f64 / t as f64;
                                    prop_assert!((after as f64 - want).abs() <= 2.0 + want * 1e-9, "slot {} {} want {}", k, after, want);
                                }
                            }
                        }
                    }
                    Op::Touch(k) => { got[k] += b.touch(k).unwrap(); }
                }
                prop_assert!(got.iter().sum::<u128>() <= distributed, "collected more than distributed");
            }
            let mut b2 = b.clone();
            let (mut g1, mut g2) = (got, got);
            for k in 0..6 { g1[k] += b.touch(k).unwrap(); }
            for &k in &perm { g2[k] += b2.touch(k).unwrap(); }
            prop_assert_eq!(g1, g2, "collection order changed the outcome");
            for k in 0..6 {
                let acc = g1[k] + b.remaining(k).unwrap();
                prop_assert!(acc <= owed[k] + 0 && owed[k] - acc <= 2 * nops, "slot {} owed {} accounted {}", k, owed[k], acc);
            }
        }
    }
}
