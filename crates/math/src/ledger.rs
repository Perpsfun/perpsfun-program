//! Market ledger: real-lamport accounting for one perp market, so continuous solvency can be stated and
//! property-tested at every state (review item 3.2), not just "after everything closes".
//!
//! Real money (the vault) is split into named buckets. Conservation (exact, every state):
//!
//!   vault = Σ free balances + Σ position collateral + insurance + fees + funding_pool + pnl_pool
//!
//! * `pnl_pool` = -(Σ realised trading PnL) - uncovered bad debt. It goes negative when winners realise
//!   before losers do; that is fine *if* the open losers' unrealised losses cover it (checked below).
//! * `funding_pool` = funding collected from payers - funding credited to receivers (lazy settlement).
//!
//! Settle-now claims: if the market were settled right now, every open position is valued at the
//! **net-unwind price** P* = (value of unwinding the net open position on the vAMM) / (net tokens).
//! Valuing every position at P* makes open PnL sum to exactly the curve unwind value, i.e. zero-sum.
//! (A single external or TWAP price is NOT zero-sum when longs != shorts.)
//!
//!   claims    = Σ free + Σ max(0, equity_i) + fees,  equity_i = collateral_i + pnl_i(P*) - funding_owed_i
//!   bad debt  = Σ max(0, -equity_i)
//!
//! Solvency theorem checked by the tests: **claims <= vault + max(0, bad debt - insurance) + uncovered**,
//! i.e. any shortfall is fully explained by bad debt the insurance fund could not absorb (which is what
//! ADL must then allocate). With keepers liquidating on time and no uncovered bad debt: claims <= vault.
//!
//! Liquidation is chunked as in the design: each step closes at most what moves the mark by delta, and
//! keepers re-check between steps. (An earlier version closed whole positions in one step; the property
//! tests found that this cascades into bad debt, which is exactly why the design chunks.)
//! Emergency settlement (`settle_all`) closes everything at P* with explicit loss allocation.
//! Insurance takeover (`Params::insurance_takeover`): liquidatable positions move to the fund instead of the curve when
//! the fund can absorb them; the fund unwinds only in steps that liquidate nobody. ADL during trading: while
//! uncovered bad debt exists, realised gains are haircut pro rata; new insurance money repays it first.
//! Simplifications (documented, not hidden): one position per (owner, side)
//! is not enforced; the trigger uses instantaneous exit equity (the program also smooths it over 60 s).

use crate::claims::ClaimBook;
use crate::fp::*;
use crate::funding;
use crate::margin::{self, MarginParams, Position as MPos, Side};
use crate::vamm::Vamm;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    pub fee_bps: u128,
    pub margin: MarginParams,
    /// Per-side cap on outstanding entry notional (lamports).
    pub cap: u128,
    pub delta_bps: u128,
    pub keeper_fee_bps: u128,
    pub insurance_fee_bps: u128,
    /// Direct executability invariant (review item 2): long token exposure must stay below
    /// y0 * (1 - buffer). All shorts can close iff long tokens < y0 (token conservation). Enforced on every
    /// long open in addition to the entry-notional cap; never binds in normal operation at c = 25%
    /// (worst found 0.347 y0, seeded search), it is defence in depth for depth changes, takeovers and parameter mistakes.
    pub exposure_buffer_bps: u128,
    /// Insurance takeover (CLAUDE.md 3.6): a liquidatable position is transferred to the insurance fund
    /// instead of being sold into the curve, when the fund has the capacity (see `takeover_capacity`).
    /// The fund later unwinds it only in steps that liquidate nobody else.
    pub insurance_takeover: bool,
    /// Caps follow the fund: if > 0, each side's entry-notional cap is also limited to
    /// insurance * BPS / insurance_cap_ratio_bps (e.g. 1000 = insurance must be >= 10% of a side's open
    /// notional, the design target). A market never grows bigger than its insurance can back. 0 = off.
    pub insurance_cap_ratio_bps: u128,
    /// Share of every trading fee routed to the market's depth-rescale budget instead of `fees` (CLAUDE.md 3.9).
    pub rescale_fee_share_bps: u128,
    /// Largest single rescale step, e.g. 2000 = +20% depth per step. 0 = rescale disabled.
    pub rescale_max_step_bps: u128,
    /// Per-slot move budget for position-INCREASING trades (design: 4% per slot). Closes and liquidations are
    /// exempt (only the per-tx delta applies to them), which gives them priority inside a congested slot. 0 = off.
    pub slot_delta_bps: u128,
    /// Convergence cap (fifth review, price-tracking research): a larger per-side cap for opens that move the
    /// perp TOWARD the slow index (`Market::index_wad`, the 8 h spot EMA): longs while the mark is more than
    /// `conv_tol_bps` below the index, shorts while it is that far above. Opens away from the index keep `cap`.
    /// Must not exceed the proven-safe 25% of virtual depth: every state it allows is reachable with a flat cap
    /// of that size, which the solvency property tests cover. 0 = off.
    pub conv_cap: u128,
    pub conv_tol_bps: u128,
    /// Eighth review item 8 (funding / keeper circuit breaker): maximum age (seconds) of the last confirmed
    /// clean liquidation sweep before the contract automatically blocks funding and rejects new opens
    /// (close-only). 0 = disabled (for legacy unit tests without a clock).
    pub funding_stale_secs: u64,
    /// Eighth review item 8: when true, `apply_funding` rejects if any open non-insurance position is
    /// currently liquidatable, and refreshes `last_liq_sweep = now` when it succeeds.
    pub enforce_liq_before_funding: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pos {
    pub owner: usize,
    pub side: Side,
    pub size: u128,
    pub entry_n: u128,
    /// PnL basis (lamports): equal to `entry_n` until variation margin settles part of an open loss
    /// (`settle_open_loss`), which moves the loss from collateral into the pool and shifts the basis by the same
    /// amount (long: down, short: up), so equity is unchanged. `entry_n` stays the cap / open-interest measure.
    pub basis: u128,
    /// Lamports; can go negative after a realised loss (bad debt until resolved).
    pub collateral: i128,
    pub funding_snap: i128,
    /// Liquidation fees accrued on chunks so far; paid only out of positive collateral when the position
    /// finishes (subordinated: fees never push a position toward bad debt).
    pub liq_fee_keeper: u128,
    pub liq_fee_insurance: u128,
    pub liquidator: usize,
    /// Held by the insurance fund after a takeover: the original owner has forfeited it.
    pub by_insurance: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Market {
    pub p: Params,
    pub v: Vamm,
    /// Initial virtual token reserve (y0) the exposure invariant is measured against.
    pub y0: u128,
    pub vault: u128,
    pub free: Vec<u128>,
    pub pos: Vec<Pos>,
    pub insurance: u128,
    pub fees: u128,
    /// Always 0 since the settled-PnL change (fourth review): funding flows through `pnl_pool`. Kept so the
    /// conservation sum and old logs stay comparable.
    pub funding_pool: i128,
    /// Money losers (and funding payers) have actually paid in, not yet paid out to winners. Never negative:
    /// a winner is paid only from this pool, and any gain it cannot cover yet becomes an `owed` claim.
    pub pnl_pool: i128,
    /// Settled-PnL claims (fifth review item 6): realised gains and funding credits the pool could not pay yet
    /// because the matching losers have not paid. One slot per account plus one for the insurance fund (slot
    /// `accounts`). Money reaching the pool while claims are outstanding is distributed pro rata at once
    /// (`ClaimBook::distribute`); collecting (`claim`) only moves a slot's own allocation, so collection order
    /// cannot change who gets what. Invariant: claims outstanding => pnl_pool == 0.
    pub book: ClaimBook,
    /// Bad debt the insurance fund could not cover (needs ADL).
    pub uncovered: u128,
    /// Peak `uncovered` observed at any financial state transition (eighth review item 6), including transient
    /// spikes before variation margin, healing, or terminal settlement write-off.
    pub max_uncovered: u128,
    /// All bad debt realised so far (covered by insurance or not).
    pub realised_bad_debt: u128,
    /// Total taken from winners' realised gains by ADL during trading (strictly disjoint from `settle_haircut`).
    pub adl_haircut: u128,
    /// Total taken from winners during emergency settlement (both P* gain haircuts and final claim write-offs;
    /// strictly disjoint from `adl_haircut`, eighth review item 5).
    pub settle_haircut: u128,
    /// Number of insurance takeovers.
    pub takeovers: u64,
    /// Cumulative funding index per side [long, short], WAD lamports per token; rises when the side pays.
    pub idx: [i128; 2],
    pub oi_n: [u128; 2],
    pub oi_tok: [u128; 2],
    /// Depth-rescale budget (lamports): funded by `rescale_fee_share_bps` of trading fees, spent only on the
    /// cost a rescale transfers to the open net position. Market money owed to nobody (not a claim).
    pub rescale_budget: u128,
    /// Funding payers owed beyond what receivers were credited (receivers are scaled down when the paying side
    /// is larger). Market money that is nobody's claim; it appears as the surplus term of the exact
    /// reconciliation identity (`reconciliation_slack`).
    pub funding_surplus: u128,
    /// Total open losses settled early by variation margin (`settle_open_loss`).
    pub vm_settled: u128,
    /// Rescales applied and total budget spent on them.
    pub rescales: u64,
    pub rescale_spent: u128,
    /// Current slot and the mark at its start (per-slot budget for opens; see `begin_slot`).
    pub slot: u64,
    pub slot_start: Vamm,
    /// Slow index the convergence cap is measured against (set by the caller from the oracle; 0 = unknown).
    pub index_wad: u128,
    /// Emergency settlement in progress (seventh review P0): gains only register as claims and pool money is not
    /// distributed until every position is settled, so registration order cannot change who gets what.
    pub batch: bool,
    /// Market clock (seconds, mirrors on-chain `block.timestamp`), last confirmed clean liquidation sweep
    /// timestamp, and explicit close-only flag (eighth review item 8).
    pub now: u64,
    pub last_liq_sweep: u64,
    pub close_only: bool,
}

fn si(s: Side) -> usize {
    match s {
        Side::Long => 0,
        Side::Short => 1,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub claims: u128,
    pub bad_debt: u128,
    pub vault: u128,
}

impl Market {
    pub fn new(p: Params, v: Vamm, accounts: usize, insurance_seed: u128) -> Self {
        Market {
            p, v, y0: v.y, vault: insurance_seed, free: vec![0; accounts], pos: vec![], insurance: insurance_seed, fees: 0,
            funding_pool: 0, pnl_pool: 0, book: ClaimBook::new(accounts + 1), uncovered: 0, max_uncovered: 0, realised_bad_debt: 0, adl_haircut: 0, settle_haircut: 0, takeovers: 0, idx: [0, 0], oi_n: [0, 0], oi_tok: [0, 0],
            rescale_budget: 0, funding_surplus: 0, vm_settled: 0, rescales: 0, rescale_spent: 0, slot: 0, slot_start: v, index_wad: 0, batch: false, now: 0, last_liq_sweep: 0, close_only: false,
        }
    }

    /// Advance the market clock (on-chain: `block.timestamp`).
    pub fn set_time(&mut self, ts: u64) {
        self.now = ts;
    }

    /// True when the funding/liquidation keeper circuit breaker is tripped (eighth review item 8):
    /// no confirmed clean liquidation sweep within `funding_stale_secs`.
    pub fn keeper_stale(&self) -> bool {
        self.p.funding_stale_secs > 0 && self.now.saturating_sub(self.last_liq_sweep) > self.p.funding_stale_secs
    }

    /// True when new opens are blocked (either explicit close-only or stale liquidation keeper).
    /// Closes, liquidations, withdrawals, claims and settlement remain allowed.
    pub fn is_close_only(&self) -> bool {
        self.close_only || self.keeper_stale()
    }

    /// True if any open non-insurance position is currently liquidatable.
    pub fn has_liquidatable(&self) -> Result<bool> {
        for j in 0..self.pos.len() {
            if self.is_liquidatable(j)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Confirm a clean liquidation sweep at `self.now`: rejects if any open non-insurance position is still
    /// liquidatable (leaving state unchanged), otherwise refreshes `last_liq_sweep = self.now`.
    pub fn confirm_liq_sweep(&mut self) -> Result<()> {
        if self.has_liquidatable()? {
            return Err(MathError::Invalid);
        }
        self.last_liq_sweep = self.now;
        Ok(())
    }

    /// Start of a new slot: the per-slot open budget is measured from the mark now.
    pub fn begin_slot(&mut self, slot: u64) {
        if slot != self.slot {
            self.slot = slot;
            self.slot_start = self.v;
        }
    }

    pub fn deposit(&mut self, who: usize, amt: u128) -> Result<()> {
        let (f, v) = (checked_add(self.free[who], amt)?, checked_add(self.vault, amt)?);
        self.free[who] = f;
        self.vault = v;
        Ok(())
    }

    pub fn withdraw(&mut self, who: usize, amt: u128) -> Result<()> {
        if amt > self.free[who] {
            return Err(MathError::Invalid);
        }
        // free balances are always backed (pnl_pool >= 0, collateral >= 0: see `backing_ok`), so the vault check
        // can only fail if that invariant is broken; it returns an error instead of underflowing.
        let v = self.vault.checked_sub(amt).ok_or(MathError::Invalid)?;
        self.free[who] -= amt;
        self.vault = v;
        Ok(())
    }

    /// Slot of the insurance fund in the claim book.
    pub fn ins_slot(&self) -> usize {
        self.free.len()
    }

    /// `who`'s pending profit: owed and not yet covered by money losers have paid in.
    pub fn owed(&self, who: usize) -> u128 {
        self.book.remaining(who).unwrap_or(0)
    }

    /// The insurance fund's pending claim (from positions it took over).
    pub fn insurance_owed(&self) -> u128 {
        self.book.remaining(self.ins_slot()).unwrap_or(0)
    }

    /// All pending profit, every slot.
    pub fn total_owed(&self) -> u128 {
        self.book.outstanding_sum().unwrap_or(0)
    }

    /// Collect `who`'s share of everything distributed to claims so far into its free (withdrawable) balance.
    pub fn claim(&mut self, who: usize) -> Result<u128> {
        let pay = self.book.touch(who)?;
        self.free[who] += pay;
        Ok(pay)
    }

    /// The insurance fund collects its share; new insurance money first repays uncovered debt.
    pub fn claim_insurance(&mut self) -> Result<u128> {
        let k = self.ins_slot();
        let pay = self.book.touch(k)?;
        self.insurance += pay;
        self.heal()?;
        Ok(pay)
    }

    /// Money in the pool goes pro rata to outstanding claims at once (none outstanding: it stays in the pool to
    /// pay future gains).
    fn distribute(&mut self) -> Result<()> {
        if self.pnl_pool > 0 && !self.batch {
            let used = self.book.distribute(self.pnl_pool as u128)?;
            self.pnl_pool -= to_i128(used)?;
        }
        Ok(())
    }

    /// Credit collected claim money to the slot's owner.
    fn pay_slot(&mut self, k: usize, amt: u128) {
        if k == self.ins_slot() { self.insurance += amt } else { self.free[k] += amt }
    }

    /// Backing invariants (fourth review items 4-6), each stated separately:
    /// pool never negative, no negative collateral, and every withdrawable lamport (free balances, fees) plus
    /// the insurance fund and rescale budget is real money in the vault.
    pub fn backing_ok(&self) -> bool {
        let withdrawable_and_reserves = self.free.iter().sum::<u128>() + self.fees + self.insurance + self.rescale_budget + self.book.claimable;
        self.pnl_pool >= 0 && self.funding_pool == 0 && self.pos.iter().all(|p| p.collateral >= 0) && withdrawable_and_reserves <= self.vault
            // pro rata: money never sits in the pool while claims wait for it
            && (self.book.total == 0 || self.pnl_pool == 0)
    }

    /// A loss nobody can pay (collateral exhausted): the insurance fund pays it into the pool; the rest is
    /// uncovered (the pool will be short of it, so future gains are haircut by ADL until it is repaid).
    fn bad_debt(&mut self, amt: u128) -> Result<()> {
        if amt == 0 {
            return Ok(());
        }
        self.realised_bad_debt += amt;
        let take = amt.min(self.insurance);
        self.insurance -= take;
        self.pnl_pool += to_i128(take)?;
        self.uncovered += amt - take;
        if self.uncovered > self.max_uncovered {
            self.max_uncovered = self.uncovered;
        }
        self.distribute()
    }

    /// Credit a gain to position i. With no claim outstanding it is paid from the pool as far as it can be;
    /// whatever the pool cannot pay (or all of it, when other claims are already waiting, or when `immediate` is
    /// false) joins the claim book and shares later money pro rata with every other claim.
    fn credit(&mut self, i: usize, gain: u128, immediate: bool) -> Result<()> {
        let pay = if immediate && !self.batch && self.book.total == 0 { gain.min(self.pnl_pool.max(0) as u128) } else { 0 };
        self.pnl_pool -= to_i128(pay)?;
        self.pos[i].collateral += to_i128(pay)?;
        let rest = gain - pay;
        if rest > 0 {
            let k = if self.pos[i].by_insurance { self.ins_slot() } else { self.pos[i].owner };
            let got = self.book.add(k, rest)?;
            self.pay_slot(k, got);
            self.distribute()?;
        }
        Ok(())
    }

    /// Debit a loss from position i: only collateral that exists is taken (into the pool); the shortfall is bad debt.
    fn debit(&mut self, i: usize, loss: u128) -> Result<()> {
        let have = self.pos[i].collateral.max(0) as u128;
        let take = loss.min(have);
        self.pos[i].collateral -= to_i128(take)?;
        self.pnl_pool += to_i128(take)?;
        self.bad_debt(loss - take)?;
        self.distribute()
    }

    /// Open a position: `collateral` moves from free balance; the fee is taken from it.
    pub fn open(&mut self, who: usize, side: Side, n: u128, collateral: u128) -> Result<usize> {
        if self.is_close_only() {
            return Err(MathError::Invalid);
        }
        let s = si(side);
        if collateral > self.free[who] || self.oi_n[s] + n > self.cap_for(side)? {
            return Err(MathError::Invalid);
        }
        let f = margin::fee(n, self.p.fee_bps)?;
        let usable = collateral.checked_sub(f).ok_or(MathError::Invalid)?;
        if n == 0 || n > usable.saturating_mul(self.p.margin.max_leverage) {
            return Err(MathError::Invalid);
        }
        let (dy, nv) = match side {
            Side::Long => self.v.open_long(n)?,
            Side::Short => self.v.open_short(n)?,
        };
        if !self.v.move_within(&nv, self.p.delta_bps) {
            return Err(MathError::Invalid);
        }
        if self.p.slot_delta_bps > 0 && !self.slot_start.move_within(&nv, self.p.slot_delta_bps) {
            return Err(MathError::Invalid);
        }
        if side == Side::Long && self.oi_tok[0] + dy >= self.exposure_limit()? {
            return Err(MathError::Invalid);
        }
        self.v = nv;
        self.free[who] -= collateral;
        self.take_fee(f)?;
        self.oi_n[s] += n;
        self.oi_tok[s] += dy;
        self.pos.push(Pos { owner: who, side, size: dy, entry_n: n, basis: n, collateral: to_i128(usable)?, funding_snap: self.idx[s], liq_fee_keeper: 0, liq_fee_insurance: 0, liquidator: 0, by_insurance: false });
        Ok(self.pos.len() - 1)
    }

    fn settle_funding(&mut self, i: usize) -> Result<()> {
        let p = self.pos[i];
        let owed = funding::position_funding(p.size, self.idx[si(p.side)], p.funding_snap)?;
        self.pos[i].funding_snap = self.idx[si(p.side)];
        // payers pay from real collateral (shortfall = bad debt); receivers are paid only from what payers paid
        if owed > 0 { self.debit(i, owed as u128) } else { self.credit(i, owed.unsigned_abs(), true) }
    }

    /// Close `part` tokens of position i. Closes are never blocked by caps, the band or the per-slot open budget,
    /// but the per-tx move limit IS enforced here (fourth review 9): a close that would move the mark by more than
    /// delta is rejected and must be split (`max_close_within_delta`). A 1-token close is always allowed so that
    /// dust can never get stuck.
    pub fn close(&mut self, i: usize, part: u128) -> Result<()> {
        // eighth review item 4: every validation runs BEFORE any state changes, so a rejected close leaves the market
        // exactly as it was (as a reverted EVM transaction does). Settling funding changes only collateral and the
        // claim book, never size, basis or the curve, so the plan computed first stays valid after it.
        let (n_part, b_part, pnl, notional, nv) = self.close_plan(i, part)?;
        self.settle_funding(i)?;
        let p = self.pos[i];
        // ADL during trading: while there is uncovered bad debt, every realised gain is haircut pro rata to
        // its share of all open gains (valued at P*, this position included), rounded up. The haircut stays
        // in pnl_pool and fills the hole. Insurance-held positions are not haircut (their gains repay it
        // through the fund anyway).
        let mut pnl = pnl;
        if self.uncovered > 0 && pnl > 0 && !p.by_insurance {
            let open_gains: u128 = self.pstar_pnls()?.iter().filter(|x| x.1 > 0).map(|x| x.1 as u128).sum();
            let g = open_gains.max(pnl as u128);
            let h = mul_div_ceil(pnl as u128, self.uncovered, g)?.min(pnl as u128).min(self.uncovered);
            pnl -= to_i128(h)?;
            self.uncovered -= h;
            self.adl_haircut += h;
        }
        self.v = nv;
        let s = si(p.side);
        self.oi_n[s] -= n_part;
        self.oi_tok[s] -= part;
        // settled PnL: a gain is paid only from what losers have paid in (else owed), a loss only from real collateral
        if pnl >= 0 { self.credit(i, pnl as u128, true)? } else { self.debit(i, pnl.unsigned_abs())? }
        let mut c = self.pos[i].collateral;
        // close fee, only out of positive collateral (an unpaid fee is not bad debt)
        let f = to_i128(margin::fee(notional, self.p.fee_bps)?)?.min(c.max(0));
        c -= f;
        self.take_fee(f as u128)?;
        self.pos[i].size -= part;
        self.pos[i].entry_n -= n_part;
        self.pos[i].basis -= b_part;
        self.pos[i].collateral = c;
        if self.pos[i].size == 0 {
            self.finish(i)?;
        }
        Ok(())
    }

    /// Validation and amounts of closing `part` tokens of position i (no state change): entry-notional and basis
    /// parts, curve PnL before any ADL haircut, notional for the fee, and the new curve.
    fn close_plan(&self, i: usize, part: u128) -> Result<(u128, u128, i128, u128, Vamm)> {
        let p = self.pos[i];
        if part == 0 || part > p.size {
            return Err(MathError::Invalid);
        }
        let n_part = if part == p.size { p.entry_n } else { margin::entry_part(p.entry_n, part, p.size)? };
        let b_part = if part == p.size { p.basis } else { margin::entry_part(p.basis, part, p.size)? };
        let (pnl, notional, nv) = match p.side {
            Side::Long => {
                let (out, nv) = self.v.close_long(part)?;
                (to_i128(out)? - to_i128(b_part)?, out, nv)
            }
            Side::Short => {
                let (cost, nv) = self.v.close_short(part)?;
                (to_i128(b_part)? - to_i128(cost)?, cost, nv)
            }
        };
        if part > 1 && !self.v.move_within(&nv, self.p.delta_bps) {
            return Err(MathError::Invalid);
        }
        Ok((n_part, b_part, pnl, notional, nv))
    }

    /// A trading fee: `rescale_fee_share_bps` of it (rounded down) to the rescale budget, the rest to fees.
    fn take_fee(&mut self, f: u128) -> Result<()> {
        let b = mul_div_floor(f, self.p.rescale_fee_share_bps, BPS)?;
        self.rescale_budget += b;
        self.fees += f - b;
        Ok(())
    }

    /// Signed net open position in tokens (positive = net long).
    fn net_tokens(&self) -> Result<i128> {
        Ok(to_i128(self.oi_tok[0])? - to_i128(self.oi_tok[1])?)
    }

    /// What a rescale of the curve by `scale_wad` would cost the market: the change in the curve value of
    /// unwinding the net open position (deeper curve = less slippage = more paid to the net position), plus
    /// one lamport per open position for the per-position rounding of the P* valuation. Positive = cost.
    pub fn rescale_cost(&self, scale_wad: u128) -> Result<i128> {
        let net = self.net_tokens()?;
        let nv = self.v.rescaled(scale_wad)?;
        let before = if net != 0 { self.v.close_net_value(net)? } else { 0 };
        let after = if net != 0 { nv.close_net_value(net)? } else { 0 };
        let open = self.pos.iter().filter(|p| p.size > 0).count() as i128;
        Ok(after - before + open)
    }

    /// Depth rescale (CLAUDE.md 3.9): multiply both virtual reserves by up to `target_wad` (> WAD; never
    /// shrinks) at the current mark, limited to `rescale_max_step_bps` per call and to what the budget can
    /// pay. The cost (`rescale_cost`) moves from the budget into the pnl pool, which backs the extra the net
    /// open position is now owed, so settle-now claims stay backed. y0 and the side cap follow the new depth.
    /// Refused while uncovered bad debt exists (ADL first). Returns the scale applied (WAD = none).
    /// Rate limiting in time (e.g. once an hour) is the caller's job.
    pub fn rescale(&mut self, target_wad: u128) -> Result<u128> {
        if self.p.rescale_max_step_bps == 0 || self.uncovered > 0 || target_wad <= WAD {
            return Ok(WAD);
        }
        let s_max = target_wad.min(WAD + mul_div_floor(WAD, self.p.rescale_max_step_bps, BPS)?);
        let budget = to_i128(self.rescale_budget)?;
        let fits = |m: &Market, s: u128| -> Result<bool> { Ok(m.rescale_cost(s)? <= budget) };
        let s = if fits(self, s_max)? {
            s_max
        } else {
            // cost is non-decreasing in the scale: largest affordable scale by bisection (1e-6 resolution)
            let (mut lo, mut hi) = (WAD, s_max);
            while hi - lo > WAD / 1_000_000 {
                let mid = lo + (hi - lo) / 2;
                if fits(self, mid)? { lo = mid } else { hi = mid }
            }
            lo
        };
        if s <= WAD {
            return Ok(WAD);
        }
        let cost = self.rescale_cost(s)?;
        let net = self.net_tokens()?;
        let nv = self.v.rescaled(s)?;
        // y0 = the virtual token reserve when every position is closed: y + long tokens - short tokens
        let ny0 = u128::try_from(to_i128(nv.y)? + net).map_err(|_| MathError::Invalid)?;
        let (ncap, nconv) = (mul_div_floor(self.p.cap, s, WAD)?, mul_div_floor(self.p.conv_cap, s, WAD)?);
        self.v = nv;
        if cost >= 0 {
            self.rescale_budget -= cost as u128;
            self.rescale_spent += cost as u128;
        } else {
            self.rescale_budget += cost.unsigned_abs();
        }
        self.pnl_pool += cost;
        self.distribute()?;
        self.y0 = ny0;
        self.p.cap = ncap;
        self.p.conv_cap = nconv;
        self.rescales += 1;
        Ok(s)
    }

    /// Fully closed position: liquidation fees (subordinated) then the owner from positive collateral;
    /// negative collateral is bad debt.
    fn finish(&mut self, i: usize) -> Result<()> {
        let c = self.pos[i].collateral;
        if c >= 0 {
            let mut rest = c as u128;
            let k = self.pos[i].liq_fee_keeper.min(rest);
            rest -= k;
            self.free[self.pos[i].liquidator] += k;
            let n = self.pos[i].liq_fee_insurance.min(rest);
            rest -= n;
            self.insurance += n;
            if self.pos[i].by_insurance {
                self.insurance += rest;
            } else {
                self.free[self.pos[i].owner] += rest;
            }
            self.pos[i].collateral = 0;
            self.heal()?;
            return Ok(());
        } else {
            // unreachable with settled PnL (collateral never goes negative); kept as a defensive path
            self.pos[i].collateral = 0;
            self.pnl_pool += c; // c < 0: the pool is short of it (conservation), then insurance pays it in
            self.bad_debt(c.unsigned_abs())?;
        }
        self.pos[i].collateral = 0;
        Ok(())
    }

    /// New insurance money first repays uncovered bad debt (moves it into the pnl pool hole).
    fn heal(&mut self) -> Result<()> {
        let x = self.insurance.min(self.uncovered);
        if x > 0 {
            self.insurance -= x;
            self.uncovered -= x;
            self.pnl_pool += to_i128(x)?;
        }
        self.distribute()
    }

    /// Insurance capacity left for takeovers: fund balance minus the exit losses of positions it already
    /// holds (a held position with negative exit equity is a loss the fund will have to absorb).
    pub fn takeover_capacity(&self) -> Result<i128> {
        let mut held_loss: i128 = 0;
        for j in 0..self.pos.len() {
            if self.is_open(j) && self.pos[j].by_insurance {
                held_loss += (-self.exit_equity(j)?).max(0);
            }
        }
        Ok(to_i128(self.insurance)? - held_loss)
    }

    /// Transfer liquidatable position i to the insurance fund at the bankruptcy price: the owner forfeits
    /// it (and its remaining collateral); nothing trades on the curve. Allowed only if the fund can absorb
    /// the position's current exit loss plus a maintenance buffer. The keeper is paid its fee from the fund.
    fn takeover(&mut self, i: usize, keeper: usize) -> Result<bool> {
        let need = (-self.exit_equity(i)?).max(0) + self.maintenance(i)?;
        if self.takeover_capacity()? < need {
            return Ok(false);
        }
        let p = self.pos[i];
        let mp = MPos { side: p.side, size: p.size, entry_notional: 0, collateral: 0 };
        let kf = margin::fee(margin::notional_at(&mp, self.v.mark_wad()?)?, self.p.keeper_fee_bps)?.min(self.insurance);
        self.insurance -= kf;
        self.free[keeper] += kf;
        self.pos[i].by_insurance = true;
        self.takeovers += 1;
        Ok(true)
    }

    /// Insurance unwind step for held position i: close one delta-limited chunk, but only if afterwards no
    /// trader position is liquidatable (so the fund never starts a cascade). Returns true if it traded.
    pub fn unwind_insurance(&mut self, i: usize) -> Result<bool> {
        if !self.is_open(i) || !self.pos[i].by_insurance {
            return Ok(false);
        }
        let chunk = self.max_close_within_delta(i)?;
        let mut trial = self.clone();
        trial.close(i, chunk)?;
        for j in 0..trial.pos.len() {
            if trial.is_liquidatable(j)? {
                return Ok(false);
            }
        }
        *self = trial;
        Ok(true)
    }

    /// Per-side entry-notional cap in force now: the configured cap, limited by the insurance balance when
    /// `insurance_cap_ratio_bps` is set.
    pub fn effective_cap(&self) -> Result<u128> {
        if self.p.insurance_cap_ratio_bps == 0 {
            return Ok(self.p.cap);
        }
        Ok(self.p.cap.min(mul_div_floor(self.insurance, BPS, self.p.insurance_cap_ratio_bps)?))
    }

    /// Per-side cap for a new open on `side`: the convergence cap if the open moves the mark toward the index
    /// (judged at the mark before the trade), else the normal cap. Both follow the insurance fund if enabled.
    pub fn cap_for(&self, side: Side) -> Result<u128> {
        let base = self.effective_cap()?;
        if self.p.conv_cap == 0 || self.index_wad == 0 {
            return Ok(base);
        }
        let (mark, ix, tol) = (self.v.mark_wad()?, self.index_wad, self.p.conv_tol_bps);
        let toward = match side {
            Side::Long => mul_div_floor(mark, BPS, 1)? < mul_div_floor(ix, BPS - tol.min(BPS - 1), 1)?,
            Side::Short => mul_div_floor(mark, BPS, 1)? > mul_div_floor(ix, BPS + tol, 1)?,
        };
        if !toward {
            return Ok(base);
        }
        let mut c = self.p.conv_cap;
        if self.p.insurance_cap_ratio_bps > 0 {
            c = c.min(mul_div_floor(self.insurance, BPS, self.p.insurance_cap_ratio_bps)?);
        }
        Ok(base.max(c))
    }

    /// Room left for opens on `side` (what the UI shows before order entry).
    pub fn room(&self, side: Side) -> Result<u128> {
        Ok(self.cap_for(side)?.saturating_sub(self.oi_n[si(side)]))
    }

    /// Long token exposure limit: y0 * (1 - buffer).
    pub fn exposure_limit(&self) -> Result<u128> {
        mul_div_floor(self.y0, BPS - self.p.exposure_buffer_bps, BPS)
    }

    /// The executability invariant itself: all shorts can still close against the curve.
    pub fn shorts_can_close(&self) -> bool {
        self.oi_tok[0] < self.y0
    }

    pub fn is_open(&self, i: usize) -> bool {
        self.pos[i].size > 0
    }

    fn funding_owed(&self, i: usize) -> Result<i128> {
        let p = &self.pos[i];
        funding::position_funding(p.size, self.idx[si(p.side)], p.funding_snap)
    }

    /// Largest number of tokens of position i that can be closed in one step moving the mark by <= delta.
    pub fn max_close_within_delta(&self, i: usize) -> Result<u128> {
        let p = self.pos[i];
        let mut chunk = p.size;
        loop {
            let nv = match p.side {
                Side::Long => self.v.close_long(chunk).map(|r| r.1),
                Side::Short => self.v.close_short(chunk).map(|r| r.1),
            };
            if nv.map(|nv| self.v.move_within(&nv, self.p.delta_bps)).unwrap_or(false) || chunk <= 1 {
                return Ok(chunk.max(1).min(p.size));
            }
            chunk /= 2;
        }
    }

    /// Variation margin (fifth review, experiment): while winners' claims are waiting, settle part of an open
    /// position's loss now instead of at close. The loss at P* (the net-unwind price, as in
    /// emergency settlement) moves from its collateral into the PnL pool, where it is distributed pro rata to the
    /// waiting claims, and the PnL basis shifts by the same amount. Equity, margin, liquidation price and what the
    /// owner gets on closing are all unchanged; if the price recovers, the recovery is credited like any gain.
    /// Only collateral that exists is moved (this never creates bad debt). Insurance-held positions are skipped.
    /// Returns the amount settled (0 if no claim is waiting or the position is not losing at the mark).
    pub fn settle_open_loss(&mut self, i: usize) -> Result<u128> {
        if !self.is_open(i) || self.pos[i].by_insurance {
            return Ok(0);
        }
        // funding first (it may pay or create claims), then decide: variation margin runs only while a claim waits
        self.settle_funding(i)?;
        if self.book.total == 0 {
            return Ok(0);
        }
        let p = self.pos[i];
        // valued at P*, the net-unwind price used by emergency settlement: the zero-sum split of what the curve
        // would pay if every open position closed now (mark valuation misses the price-impact part)
        let loss = self.pstar_pnl(i)?.min(0).unsigned_abs();
        let l = loss.min(p.collateral.max(0) as u128);
        if l == 0 {
            return Ok(0);
        }
        self.pos[i].collateral -= to_i128(l)?;
        match p.side {
            Side::Long => self.pos[i].basis -= l,
            Side::Short => self.pos[i].basis += l,
        }
        self.pnl_pool += to_i128(l)?;
        self.vm_settled += l;
        self.distribute()?;
        Ok(l)
    }

    /// Exit equity: what the owner would get by closing the WHOLE position on the curve right now
    /// (collateral + curve-exit PnL - close fee - funding owed - accrued liquidation fees). Unlike equity at
    /// the mark, it includes the position's own price impact, which for a vAMM can be large.
    pub fn exit_equity(&self, i: usize) -> Result<i128> {
        let p = self.pos[i];
        let (pnl, notional) = match p.side {
            Side::Long => { let out = self.v.close_long(p.size)?.0; (to_i128(out)? - to_i128(p.basis)?, out) }
            Side::Short => { let cost = self.v.close_short(p.size)?.0; (to_i128(p.basis)? - to_i128(cost)?, cost) }
        };
        let fee = to_i128(margin::fee(notional, self.p.fee_bps)?)?;
        Ok(p.collateral + pnl - fee - self.funding_owed(i)? - to_i128(p.liq_fee_keeper + p.liq_fee_insurance)?)
    }

    /// Maintenance requirement: mm x notional at the mark (rounded up).
    fn maintenance(&self, i: usize) -> Result<i128> {
        let p = self.pos[i];
        let mp = MPos { side: p.side, size: p.size, entry_notional: p.entry_n, collateral: 0 };
        to_i128(mul_div_ceil(margin::notional_at(&mp, self.v.mark_wad()?)?, self.p.margin.mm_bps, BPS)?)
    }

    /// Liquidatable when exit equity is below the maintenance requirement.
    pub fn is_liquidatable(&self, i: usize) -> Result<bool> {
        Ok(self.is_open(i) && !self.pos[i].by_insurance && self.exit_equity(i)? < self.maintenance(i)?)
    }

    /// Margin headroom ratio (exit equity / maintenance), for keeper priority: lowest first.
    pub fn health(&self, i: usize) -> Result<f64> {
        Ok(self.exit_equity(i)? as f64 / self.maintenance(i)?.max(1) as f64)
    }

    /// One keeper liquidation step (chunked): if position i is liquidatable, close one delta-limited chunk and
    /// accrue keeper + insurance fees on the chunk's notional (paid at finish, subordinated). Returns true if
    /// a step was taken; keepers call it repeatedly, most-underwater position first.
    pub fn liquidate(&mut self, i: usize, keeper: usize) -> Result<bool> {
        if !self.is_liquidatable(i)? {
            return Ok(false);
        }
        if self.p.insurance_takeover && self.takeover(i, keeper)? {
            return Ok(true);
        }
        let p = self.pos[i];
        let mark = self.v.mark_wad()?;
        let chunk = self.max_close_within_delta(i)?;
        self.close_plan(i, chunk)?; // a chunk that cannot close is rejected before fees accrue
        let notional = margin::notional_at(&MPos { side: p.side, size: chunk, entry_notional: 0, collateral: 0 }, mark)?;
        let (kf, inf) = (margin::fee(notional, self.p.keeper_fee_bps)?, margin::fee(notional, self.p.insurance_fee_bps)?);
        self.pos[i].liq_fee_keeper += kf;
        self.pos[i].liq_fee_insurance += inf;
        self.pos[i].liquidator = keeper;
        self.close(i, chunk)?;
        Ok(true)
    }

    /// One funding period at signed hourly rate `r` (WAD; > 0 => longs pay). `ema_wad` is the price per token the
    /// payment is charged on; production passes the hourly perp mark TWAP (so a spot crash cannot shrink funding).
    /// Eighth review item 8: contract-enforced circuit breaker rejects funding when keepers are stale or
    /// (when `enforce_liq_before_funding` is enabled) while any open non-insurance position is liquidatable.
    pub fn apply_funding(&mut self, r: i128, ema_wad: u128) -> Result<()> {
        if self.keeper_stale() {
            return Err(MathError::Invalid);
        }
        if self.p.enforce_liq_before_funding && self.has_liquidatable()? {
            return Err(MathError::Invalid);
        }
        if r == 0 {
            if self.p.enforce_liq_before_funding {
                self.last_liq_sweep = self.now;
            }
            return Ok(());
        }
        let (payer, recv) = if r > 0 { (0, 1) } else { (1, 0) };
        let st = funding::funding_step(r.unsigned_abs(), ema_wad, self.oi_tok[payer], self.oi_tok[recv])?;
        let (pd, rd) = (to_i128(st.payer_delta_wad)?, to_i128(st.receiver_delta_wad)?);
        // what payers owe beyond what receivers are credited: market money that is nobody's claim (rounded down,
        // so the reconciliation identity's remaining term is pure rounding in the market's favour)
        let paid = mul_div_floor(self.oi_tok[payer], st.payer_delta_wad, WAD)?;
        let credited = mul_div_ceil(self.oi_tok[recv], st.receiver_delta_wad, WAD)?;
        self.idx[payer] += pd;
        self.idx[recv] -= rd;
        self.funding_surplus += paid.saturating_sub(credited);
        if self.p.enforce_liq_before_funding {
            self.last_liq_sweep = self.now;
        }
        Ok(())
    }

    /// One position's PnL at P* (O(1): needs only the net open position and the curve).
    fn pstar_pnl(&self, i: usize) -> Result<i128> {
        let p = self.pos[i];
        let net: i128 = to_i128(self.oi_tok[0])? - to_i128(self.oi_tok[1])?;
        let (up, dn) = if net == 0 {
            let mark = self.v.mark_wad()?;
            (mul_div_ceil(p.size, mark, WAD)?, mul_div_floor(p.size, mark, WAD)?)
        } else {
            let unwind = self.v.close_net_value(net)?.unsigned_abs();
            (mul_div_ceil(p.size, unwind, net.unsigned_abs())?, mul_div_floor(p.size, unwind, net.unsigned_abs())?)
        };
        Ok(match p.side {
            Side::Long => to_i128(dn)? - to_i128(p.basis)?,
            Side::Short => to_i128(p.basis)? - to_i128(up)?,
        })
    }

    /// Per-position PnL if every open position were settled at the net-unwind price P* (see module doc).
    /// Longs' value rounds down and shorts' cost rounds up (against the trader).
    fn pstar_pnls(&self) -> Result<Vec<(usize, i128)>> {
        let net: i128 = to_i128(self.oi_tok[0])? - to_i128(self.oi_tok[1])?;
        let unwind = if net != 0 { self.v.close_net_value(net)?.unsigned_abs() } else { 0 };
        let mark = self.v.mark_wad()?;
        let mut out = Vec::new();
        for (i, p) in self.pos.iter().enumerate() {
            if p.size == 0 {
                continue;
            }
            let val = |up: bool| -> Result<u128> {
                if net == 0 {
                    if up { mul_div_ceil(p.size, mark, WAD) } else { mul_div_floor(p.size, mark, WAD) }
                } else if up {
                    mul_div_ceil(p.size, unwind, net.unsigned_abs())
                } else {
                    mul_div_floor(p.size, unwind, net.unsigned_abs())
                }
            };
            let pnl = match p.side {
                Side::Long => to_i128(val(false)?)? - to_i128(p.basis)?,
                Side::Short => to_i128(p.basis)? - to_i128(val(true)?)?,
            };
            out.push((i, pnl));
        }
        Ok(out)
    }

    /// Exact total PnL the curve pays if the whole net open position is unwound (path-independent for a
    /// constant-product curve: the end state depends only on the net tokens returned).
    pub fn curve_unwind_total(&self) -> Result<i128> {
        let net: i128 = to_i128(self.oi_tok[0])? - to_i128(self.oi_tok[1])?;
        // PnL basis per side (equals entry notional unless variation margin already settled part of a loss)
        let mut basis = [0i128; 2];
        for p in self.pos.iter().filter(|p| p.size > 0) { basis[si(p.side)] += to_i128(p.basis)?; }
        Ok(self.v.close_net_value(net)? - basis[0] + basis[1])
    }

    /// Emergency settlement (wind-down): close EVERY open position at once at the net-unwind price P*.
    ///
    /// * Every position gets P* = (curve value of unwinding the net open position) / |net tokens|, so total
    ///   PnL = the curve unwind total (minus rounding dust in the market's favour): the same total as closing
    ///   every position one by one on the curve, in any order. A single common price (TWAP, mark) is NOT
    ///   used: with net exposure != 0 it creates PnL nobody funds (review counterexample, tested).
    /// * Funding is settled first. No trading fee is charged on forced settlement. Accrued liquidation fees
    ///   remain subordinated (paid only from positive collateral).
    /// * Loss allocation: bad debt (negative final collateral) is covered by insurance first; the remainder
    ///   is taken pro rata from winners' settlement gains (auto-deleveraging, rounded up), so afterwards
    ///   every claim is backed. If winners' gains are too small, the residual is reported in uncovered.
    /// Returns the total haircut taken from winners.
    pub fn settle_all(&mut self) -> Result<u128> {
        let open: Vec<usize> = (0..self.pos.len()).filter(|&i| self.is_open(i)).collect();
        // batch: from here until every position is settled, gains (funding credits included) only register as
        // claims and nothing is distributed; then the pool (existing money plus every loss collected) is shared
        // pro rata in one step, and any default is written off pro rata (seventh review P0)
        self.batch = true;
        for &i in &open {
            self.settle_funding(i)?;
        }
        let mut pnls = self.pstar_pnls()?;
        let bad: u128 = pnls.iter().map(|&(i, pnl)| (self.pos[i].collateral + pnl).min(0).unsigned_abs()).sum();
        let short = bad.saturating_sub(self.insurance);
        let gains: u128 = pnls.iter().filter(|x| x.1 > 0).map(|x| x.1 as u128).sum();
        let mut haircut = 0u128;
        if short > 0 && gains > 0 {
            let take = short.min(gains);
            for x in pnls.iter_mut().filter(|x| x.1 > 0) {
                let h = mul_div_ceil(x.1 as u128, take, gains)?.min(x.1 as u128);
                x.1 -= h as i128;
                haircut += h;
            }
            // haircut money stays in pnl_pool (winners are paid less); it offsets the bad debt below
        }
        let net: i128 = to_i128(self.oi_tok[0])? - to_i128(self.oi_tok[1])?;
        if net > 0 {
            self.v = self.v.close_long(net as u128)?.1;
        } else if net < 0 {
            self.v = self.v.close_short(net.unsigned_abs())?.1;
        }
        // every settlement gain joins the claim book first (no settlement winner is paid ahead of another, or
        // ahead of claims already waiting); losers then pay in; distribution happens once, after the batch
        for &(i, pnl) in &pnls {
            if pnl > 0 { self.credit(i, pnl as u128, false)?; }
        }
        for &(i, pnl) in &pnls {
            if pnl < 0 { self.debit(i, pnl.unsigned_abs())?; }
        }
        for (i, _) in pnls {
            let sd = si(self.pos[i].side);
            self.oi_n[sd] -= self.pos[i].entry_n;
            self.oi_tok[sd] -= self.pos[i].size;
            self.pos[i].size = 0;
            self.pos[i].entry_n = 0;
            self.pos[i].basis = 0;
            self.finish(i)?;
        }
        // finish() counted bad debt beyond insurance as uncovered; the haircut lamports (kept in pnl_pool
        // because winners were credited less) already cover that much of it, so only the counter changes.
        let release = haircut.min(self.uncovered);
        self.uncovered -= release;
        self.batch = false;
        self.distribute()?;
        // final loss allocation: any uncovered remainder is written off pro rata against outstanding claims
        // (every slot collects its distributions first, so the write-off applies to what is still unpaid)
        if self.uncovered > 0 && self.book.total > 0 {
            for k in 0..self.book.slots() {
                let got = self.book.touch(k)?;
                self.pay_slot(k, got);
            }
            let done = self.book.write_off(self.uncovered)?;
            self.uncovered -= done;
            haircut += done;
            self.distribute()?;
        }
        self.settle_haircut += haircut;
        Ok(haircut)
    }

    /// Settle-now report using the net-unwind price P*.
    pub fn report(&self) -> Result<Report> {
        let net: i128 = to_i128(self.oi_tok[0])? - to_i128(self.oi_tok[1])?;
        let unwind = if net != 0 { self.v.close_net_value(net)?.unsigned_abs() } else { 0 };
        let mark = self.v.mark_wad()?;
        // traders' settled claims: collected-or-not distributions plus what is still owed (insurance's slot is the
        // fund's own money, a reserve, not a trader claim: see `reconciliation_gap`)
        let entitled: u128 = (0..self.free.len()).map(|k| self.book.entitled(k)).sum();
        let mut claims: u128 = self.free.iter().sum::<u128>() + self.fees + entitled;
        let mut bad: u128 = 0;
        for (i, p) in self.pos.iter().enumerate() {
            if p.size == 0 {
                continue;
            }
            // value at P* = unwind / |net|: longs rounded down, shorts' cost rounded up
            let val = |up: bool| -> Result<u128> {
                if net == 0 {
                    if up { mul_div_ceil(p.size, mark, WAD) } else { mul_div_floor(p.size, mark, WAD) }
                } else if up {
                    mul_div_ceil(p.size, unwind, net.unsigned_abs())
                } else {
                    mul_div_floor(p.size, unwind, net.unsigned_abs())
                }
            };
            let pnl = match p.side {
                Side::Long => to_i128(val(false)?)? - to_i128(p.basis)?,
                Side::Short => to_i128(p.basis)? - to_i128(val(true)?)?,
            };
            let eq = p.collateral + pnl - self.funding_owed(i)?;
            if eq >= 0 { claims += eq as u128 } else { bad += eq.unsigned_abs() }
        }
        Ok(Report { claims, bad_debt: bad, vault: self.vault })
    }

    /// Exact liability reconciliation (fifth review item 4). Returns the rounding dust in
    ///   vault + bad_debt + uncovered = claims + rescale_budget + insurance + insurance's claim + funding_surplus + dust
    /// where `claims` are traders' settle-now claims (`report`: free balances, fees, every account's settled
    /// claim, and the positive equity of open positions at P*), `bad_debt` the negative equity of open positions
    /// at P*, and insurance's claim the fund's own slot in the claim book (from positions it took over: the fund's
    /// money, so on the reserve side, not a trader liability). Dust is never negative: every rounding is in the
    /// market's favour. Property-tested after every operation.
    pub fn reconciliation_dust(&self) -> Result<i128> {
        let r = self.report()?;
        let ins_claim = self.book.entitled(self.ins_slot());
        Ok(to_i128(r.vault + r.bad_debt + self.uncovered)?
            - to_i128(r.claims + self.rescale_budget + self.insurance + ins_claim + self.funding_surplus)?)
    }

    /// Exact lamport conservation across buckets.
    pub fn conserved(&self) -> bool {
        let coll: i128 = self.pos.iter().map(|p| p.collateral).sum();
        let total = self.free.iter().sum::<u128>() as i128 + coll + self.insurance as i128 + self.fees as i128 + self.rescale_budget as i128 + self.funding_pool + self.pnl_pool + self.book.claimable as i128;
        total == self.vault as i128
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SOL: u128 = 1_000_000_000;
    const N: usize = 7; // accounts; 0 = whale, N-1 = keeper

    fn market(q: u128, ins: u128) -> Market {
        let v = Vamm::at_activation(q * SOL, 5, 1_394 * WAD / 1_000_000).unwrap();
        let p = Params {
            fee_bps: 50,
            margin: MarginParams { mm_bps: 500, backstop_bps: 100, max_leverage: 3 },
            cap: v.x / 4,
            delta_bps: 200,
            keeper_fee_bps: 100,
            insurance_fee_bps: 100,
            exposure_buffer_bps: 1000,
            insurance_takeover: false,
            insurance_cap_ratio_bps: 0,
            rescale_fee_share_bps: 0,
            rescale_max_step_bps: 0,
            slot_delta_bps: 0,
            conv_cap: 0,
            conv_tol_bps: 0,
            funding_stale_secs: 0,
            enforce_liq_before_funding: false,
        };
        let mut m = Market::new(p, v, N, ins * SOL);
        for a in 1..N - 1 {
            m.deposit(a, 400 * SOL).unwrap();
        }
        m.deposit(0, 100_000 * SOL).unwrap(); // whale: moves the price hard, up to the side cap
        m
    }

    #[derive(Debug, Clone)]
    enum Op {
        Open(usize, bool, u16, u16), // who, long?, notional permille of n_max, leverage tenths (10..=30)
        Close(usize, u8),            // position, percent
        Withdraw(usize, u16),        // who, permille of free
        Deposit(usize, u16),
        Funding(i16, u16),           // rate in 1/100 bp (clamped to +-1%), ema as % of mark (50..200)
        Push(bool, u8),              // whale opens n_max k times in one direction (keepers act between trades)
        Unwind,                      // time passes: the insurance fund unwinds held positions where safe
        Rescale(u16),                // depth rescale toward +permille (no-op unless enabled in Params)
        Vm(usize),                   // variation margin: settle an open position's loss now (no-op unless claims wait)
        /// Eighth review item 4: an operation that is rejected must leave the whole market unchanged.
        Reject(u8, usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => (1..N - 1, any::<bool>(), 1u16..=1000, 10u16..=30).prop_map(|(a, l, f, lev)| Op::Open(a, l, f, lev)),
            3 => (0usize..64, 1u8..=100).prop_map(|(i, p)| Op::Close(i, p)),
            1 => (1..N - 1, 1u16..=1000).prop_map(|(a, f)| Op::Withdraw(a, f)),
            1 => (1..N - 1, 1u16..=1000).prop_map(|(a, f)| Op::Deposit(a, f)),
            1 => (-10_000i16..=10_000, 50u16..=200).prop_map(|(r, e)| Op::Funding(r, e)),
            2 => (any::<bool>(), 1u8..=60).prop_map(|(l, k)| Op::Push(l, k)),
            1 => Just(Op::Unwind),
            1 => (1u16..=300).prop_map(Op::Rescale),
            2 => (0usize..64).prop_map(Op::Vm),
            2 => (0u8..6, 0usize..64).prop_map(|(k, i)| Op::Reject(k, i)),
        ]
    }

    /// Pay out every owed claim the pool can cover (winners collecting what losers have paid in).
    fn claim_all(m: &mut Market) {
        for w in 0..m.free.len() { m.claim(w).unwrap(); }
        m.claim_insurance().unwrap();
    }

    /// Keepers: liquidate one chunk of the most underwater liquidatable position, re-evaluate, repeat.
    fn keep(m: &mut Market) -> u32 {
        let mut steps = 0;
        for _ in 0..100_000 {
            let worst = (0..m.pos.len())
                .filter(|&j| m.is_liquidatable(j).unwrap())
                .min_by(|&a, &b| m.health(a).unwrap().partial_cmp(&m.health(b).unwrap()).unwrap());
            match worst { Some(j) => { m.liquidate(j, N - 1).unwrap(); steps += 1; } None => break }
        }
        steps
    }

    /// Close `part` tokens the way the client must: chunks that each move the mark <= delta, keepers in between.
    fn close_chunked(m: &mut Market, j: usize, mut part: u128, keepers: bool) {
        while part > 0 && m.is_open(j) {
            let mut chunk = part.min(m.pos[j].size);
            loop {
                let nv = match m.pos[j].side { Side::Long => m.v.close_long(chunk).map(|r| r.1), Side::Short => m.v.close_short(chunk).map(|r| r.1) };
                if nv.map(|nv| m.v.move_within(&nv, m.p.delta_bps)).unwrap_or(false) || chunk == 1 { break; }
                chunk = (chunk / 2).max(1);
            }
            m.close(j, chunk).unwrap();
            part -= chunk;
            if keepers { keep(m); }
        }
    }

    fn run(m: &mut Market, ops: Vec<Op>, keepers: bool) -> std::result::Result<(), TestCaseError> {
        for o in ops {
            match o {
                Op::Open(a, long, f, lev) => {
                    let side = if long { Side::Long } else { Side::Short };
                    let nmax = if long { m.v.n_max_long(m.p.delta_bps).unwrap() } else { m.v.n_max_short(m.p.delta_bps).unwrap() };
                    let n = nmax * f as u128 / 1000;
                    let coll = (n * 10 / lev as u128) + margin::fee(n, m.p.fee_bps).unwrap() + 1;
                    let before = m.clone();
                    if m.open(a, side, n, coll).is_err() {
                        prop_assert!(*m == before, "rejected open changed the market");
                    }
                }
                Op::Close(i, pct) => {
                    let open: Vec<usize> = (0..m.pos.len()).filter(|&j| m.is_open(j)).collect();
                    if !open.is_empty() {
                        let j = open[i % open.len()];
                        let part = (m.pos[j].size * pct as u128 / 100).clamp(1, m.pos[j].size);
                        close_chunked(m, j, part, keepers); // closes must never fail
                    }
                }
                Op::Withdraw(a, f) => { let amt = m.free[a] * f as u128 / 1000; m.withdraw(a, amt).unwrap(); }
                Op::Deposit(a, f) => { m.deposit(a, SOL * f as u128 / 10).unwrap(); }
                Op::Push(long, k) => {
                    let side = if long { Side::Long } else { Side::Short };
                    for _ in 0..k {
                        let nmax = if long { m.v.n_max_long(m.p.delta_bps).unwrap() } else { m.v.n_max_short(m.p.delta_bps).unwrap() };
                        let s = if long { 0 } else { 1 };
                        let n = nmax.min(m.p.cap.saturating_sub(m.oi_n[s]));
                        if n == 0 { break; }
                        let coll = n + margin::fee(n, m.p.fee_bps).unwrap() + 1; // 1x
                        if m.open(0, side, n, coll).is_err() { break; }
                        if keepers { keep(m); }
                    }
                }
                Op::Funding(r, e) => {
                    let r = (r as i128) * (WAD as i128) / 1_000_000; // up to +-1%
                    let ema = m.v.mark_wad().unwrap() * e as u128 / 100;
                    m.apply_funding(r, ema).unwrap();
                }
                Op::Unwind => {
                    for j in 0..m.pos.len() {
                        while m.unwind_insurance(j).unwrap() {}
                    }
                }
                Op::Vm(i) => {
                    let open: Vec<usize> = (0..m.pos.len()).filter(|&j| m.is_open(j)).collect();
                    if !open.is_empty() {
                        let j = open[i % open.len()];
                        // Seventh review item 3: variation margin is called WITHOUT settling funding first (it settles
                        // funding itself, which may pay an uncollected credit into the claim book or hit a payer that
                        // cannot cover it). A copy that only settles funding isolates the funding effect; the variation-
                        // margin transfer itself must then change nothing a trader can see: same equity, same liquidation
                        // status, same bad debt, same total owed to claims; and the books still balance.
                        let mut f = m.clone();
                        // positions held by the insurance fund are skipped by variation margin entirely
                        if !f.pos[j].by_insurance { f.settle_funding(j).unwrap(); }
                        let moved = m.settle_open_loss(j).unwrap();
                        prop_assert_eq!(m.exit_equity(j).unwrap(), f.exit_equity(j).unwrap(), "variation margin changed equity; moved {}", moved);
                        prop_assert_eq!(m.is_liquidatable(j).unwrap(), f.is_liquidatable(j).unwrap(), "liq status; moved {} coll {} vs {}", moved, m.pos[j].collateral, f.pos[j].collateral);
                        prop_assert_eq!(m.realised_bad_debt, f.realised_bad_debt, "variation margin created bad debt");
                        prop_assert_eq!(m.uncovered, f.uncovered, "uncovered; moved {}", moved);
                        // eighth review §4: directly compare against the funding-only copy (no .max(owed_before));
                        // VM only moves collateral into pnl_pool and distributes, so claims can never rise above f
                        prop_assert!(m.total_owed() <= f.total_owed(), "variation margin increased what is owed vs funding-only: {} > {}", m.total_owed(), f.total_owed());
                        if moved > 0 { prop_assert!(f.book.total > 0, "variation margin ran with no claim waiting"); }
                    }
                }
                Op::Reject(k, i) => {
                    let open: Vec<usize> = (0..m.pos.len()).filter(|&j| m.is_open(j)).collect();
                    let before = m.clone();
                    let j = if open.is_empty() { None } else { Some(open[i % open.len()]) };
                    let r = match (k, j) {
                        (0, Some(j)) => m.close(j, 0),
                        (1, Some(j)) => { let s = m.pos[j].size; m.close(j, s + 1) }
                        (2, Some(j)) => { let s = m.pos[j].size; m.close(j, s) } // whole position at once: rejected if it moves the mark > delta
                        (3, _) => { let a = 1 + i % (N - 2); let amt = m.free[a] + 1; m.withdraw(a, amt) }
                        (4, _) => { let n = m.p.cap + 1; m.open(1, Side::Long, n, n).map(|_| ()) }
                        _ => m.open(1, Side::Short, 1, 0).map(|_| ()),
                    };
                    if r.is_err() {
                        prop_assert!(*m == before, "rejected operation {} changed the market", k);
                    }
                }
                Op::Rescale(pm) => {
                    let liq_before: Vec<bool> = (0..m.pos.len()).map(|j| m.is_liquidatable(j).unwrap()).collect();
                    let mark0 = m.v.mark_wad().unwrap();
                    let (unc0, budget0) = (m.uncovered, m.rescale_budget);
                    let s = m.rescale(WAD + WAD * pm as u128 / 1000).unwrap();
                    if s > WAD {
                        prop_assert_eq!(unc0, 0);
                        prop_assert!(m.rescale_budget <= budget0 + 1_000, "budget grew");
                        // deeper curve at the same mark: exit values only improve, so nobody becomes liquidatable
                        for j in 0..m.pos.len() {
                            prop_assert!(liq_before[j] || !m.is_liquidatable(j).unwrap(), "rescale made position {} liquidatable", j);
                        }
                        let mark1 = m.v.mark_wad().unwrap();
                        prop_assert!(mark1.abs_diff(mark0) * 1_000_000 <= mark0, "rescale moved the mark: {} -> {}", mark0, mark1);
                    }
                }
            }
            if keepers { keep(m); }
            // 1. conservation (exact)
            prop_assert!(m.conserved(), "conservation broken");
            // 2. backing: pool and collateral never negative; free balances, fees, insurance and rescale budget are
            //    real money in the vault (so a withdrawal can never take money someone else is owed)
            prop_assert!(m.backing_ok(), "backing broken: pnl_pool {} vault {} free {} fees {} ins {} budget {} min collateral {:?}",
                m.pnl_pool, m.vault, m.free.iter().sum::<u128>(), m.fees, m.insurance, m.rescale_budget, m.pos.iter().map(|p| p.collateral).min());
            // 3. executability
            prop_assert!(m.shorts_can_close(), "executability broken: long tokens {} >= y0 {}", m.oi_tok[0], m.y0);
            // 4. liability reconciliation: any shortfall of claims (incl. owed) over money is exactly recognised
            //    bad debt (insurance first, then uncovered awaiting ADL); it never sits in withdrawable balances (2.)
            let r = m.report().unwrap();
            let allowed_short = r.bad_debt.saturating_sub(m.insurance) + m.uncovered;
            // the rescale budget is market money owed to nobody: it must be backed on top of the claims
            prop_assert!(r.claims + m.rescale_budget <= r.vault + allowed_short,
                "claims {} + rescale budget {} > vault {} + unexplained (bad {} ins {} uncovered {})", r.claims, m.rescale_budget, r.vault, r.bad_debt, m.insurance, m.uncovered);
            // 5. exact reconciliation (fifth review item 4): every lamport of the gap between liabilities and money
            //    is named. claims + rescale budget + insurance + the fund's own claim + funding surplus + dust
            //    = vault + recognised bad debt + uncovered debt, with dust >= 0 (rounding in the market's favour)
            //    and at most ~3 lamports per position per rescale.
            let dust = m.reconciliation_dust().unwrap();
            let npos = m.pos.len() as i128;
            prop_assert!(dust >= 0 && dust <= 3 * npos * (1 + m.rescales as i128) + 16,
                "exact reconciliation broken: dust {} (positions {}, rescales {}, funding surplus {})", dust, npos, m.rescales, m.funding_surplus);
        }
        Ok(())
    }

    fn cases() -> u32 {
        std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(1000)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(cases()))]

        /// Continuous solvency at EVERY state (keepers liquidating after each op): lamports conserved, and
        /// settle-now claims never exceed the vault except by bad debt beyond insurance.
        #[test]
        fn continuous_solvency_with_keepers(q in 150u128..2_000, ins in 0u128..50, tk in any::<bool>(), ops in prop::collection::vec(op(), 1..150)) {
            let mut m = market(q, ins);
            m.p.insurance_takeover = tk;
            run(&mut m, ops, true)?;
        }

        /// The direct exposure invariant on its own keeps every short closable: entry-notional cap removed
        /// (set to the whole curve), so only the long-token limit stands between the market and the
        /// "shorts cannot close" state the original cap test found. run() asserts shorts_can_close() after
        /// every op.
        #[test]
        fn exposure_invariant_alone_keeps_shorts_closable(q in 150u128..2_000, ins in 0u128..50, ops in prop::collection::vec(op(), 1..150)) {
            let mut m = market(q, ins);
            m.p.cap = m.v.x; // no notional cap
            run(&mut m, ops, true)?;
        }

        /// Depth rescale mixed into random trading (CLAUDE.md 3.9): up to +20% per step, paid from a budget fed by
        /// 20% of trading fees plus a seed. After every op: conservation, executability (long tokens < the new
        /// y0), and claims + budget backed. Rescales never make a position liquidatable and never move the mark.
        /// At the end every position must still close (chunked) and the books stay backed.
        #[test]
        fn continuous_solvency_with_rescale(q in 150u128..2_000, ins in 0u128..50, seed in 0u128..30, tk in any::<bool>(), ops in prop::collection::vec(op(), 1..150)) {
            let mut m = market(q, ins);
            m.p.insurance_takeover = tk;
            m.p.rescale_fee_share_bps = 2000;
            m.p.rescale_max_step_bps = 2000;
            m.rescale_budget += seed * SOL;
            m.vault += seed * SOL;
            run(&mut m, ops, true)?;
            for j in 0..m.pos.len() {
                if m.is_open(j) && !m.pos[j].by_insurance { let sz = m.pos[j].size; close_chunked(&mut m, j, sz, true); }
            }
            for j in 0..m.pos.len() { if m.is_open(j) { let sz = m.pos[j].size; close_chunked(&mut m, j, sz, false); } }
            prop_assert!(m.conserved());
            prop_assert_eq!(m.oi_tok, [0, 0]);
            let r = m.report().unwrap();
            prop_assert!(r.claims + m.rescale_budget <= r.vault + m.uncovered, "after closing all: claims {} budget {} vault {} uncovered {}", r.claims, m.rescale_budget, r.vault, m.uncovered);
            claim_all(&mut m);
            prop_assert!(m.backing_ok());
            if m.uncovered == 0 { prop_assert_eq!(m.total_owed(), 0, "all positions closed, no uncovered debt, but owed claims unpaid"); }
        }

        /// The rescale cost formula matches brute force (CLAUDE.md 6): close every position one by one on the
        /// original curve and, separately, after the rescale. The extra the traders realise is covered by the
        /// cost charged, and the charge exceeds it by at most rounding (a few lamports per position).
        #[test]
        fn rescale_cost_matches_brute_force(q in 150u128..2_000, ops in prop::collection::vec(op(), 1..80), pm in 1u16..=200) {
            let mut m = market(q, 0);
            m.insurance += 1_000_000 * SOL; // no uncovered debt can distort the pnl pool
            m.vault += 1_000_000 * SOL;
            let ops: Vec<Op> = ops.into_iter().filter(|o| !matches!(o, Op::Rescale(..))).collect();
            run(&mut m, ops, true)?;
            prop_assume!(m.uncovered == 0);
            m.p.rescale_max_step_bps = 2000;
            m.rescale_budget = 1_000_000 * SOL;
            m.vault += 1_000_000 * SOL;
            let realised = |mut mm: Market| -> i128 {
                mm.p.delta_bps = 9_999; // whole-position closes in one step (this test measures totals, not chunking)
                // realised trader PnL = paid from the pool at once + claims added (distributions only move
                // money from the pool to claimable, which is not new PnL)
                let owed = |m: &Market| (0..m.book.slots()).map(|k| m.book.entitled(k)).sum::<u128>() as i128 - m.book.claimable as i128;
                let (p0, o0) = (mm.pnl_pool, owed(&mm));
                for j in 0..mm.pos.len() { if mm.is_open(j) { let sz = mm.pos[j].size; mm.close(j, sz).unwrap(); } }
                p0 - mm.pnl_pool + owed(&mm) - o0 // total PnL realised by traders (paid from the pool or owed)
            };
            let base = realised(m.clone());
            let s = WAD + WAD * pm as u128 / 1000;
            let cost = m.rescale_cost(s.min(WAD + WAD / 5)).unwrap();
            let mut r = m.clone();
            prop_assert!(r.rescale(s).unwrap() > WAD);
            let after = realised(r);
            let open = m.pos.iter().filter(|p| p.size > 0).count() as i128;
            prop_assert!(after - base <= cost, "traders realised {} more, but only {} was charged", after - base, cost);
            prop_assert!(cost - (after - base) <= 2 * open + 4, "charged {} for {} extra ({} positions)", cost, after - base, open);
        }

        /// Same invariant with NO keepers: positions can go underwater; the decomposition must still hold.
        #[test]
        fn continuous_solvency_without_keepers(q in 150u128..2_000, ins in 0u128..50, ops in prop::collection::vec(op(), 1..150)) {
            let mut m = market(q, ins);
            run(&mut m, ops, false)?;
        }

        /// Ordinary trading (no whale squeezing a whole side), keepers acting after every trade, exit-value
        /// margin, delta-chunked liquidation, subordinated liquidation fees: no position is ever closed with
        /// negative equity, i.e. zero REALISED bad debt. Excluded and covered elsewhere:
        ///  * side-wide squeezes (see side_wide_squeeze_creates_bad_debt): unwinding a side near its cap moves
        ///    the curve ~+80-100% by itself; liquidation-on-curve cascades then bankrupt low-leverage positions.
        ///    With insurance takeover on, the cascade is contained (takeover_contains_the_squeeze_cascade).
        ///  * funding steps between keeper runs.
        ///
        /// Note: this does NOT imply the settle-now report shows zero bad debt. Valuing every position at the
        /// net-unwind price P* includes the price impact of unwinding the whole net position at once, which can
        /// put positions that are healthy at the mark underwater (found by this suite: a whale's large net short
        /// makes P* far above the mark). Forced settlement of an unbalanced market therefore needs insurance or
        /// an explicit allocation rule.
        #[test]
        fn no_bad_debt_without_side_wide_squeeze(q in 150u128..2_000, ops in prop::collection::vec(op(), 1..150)) {
            let mut m = market(q, 0);
            let ops: Vec<Op> = ops.into_iter().filter(|o| !matches!(o, Op::Funding(..) | Op::Push(..))).collect();
            run(&mut m, ops, true)?;
            prop_assert_eq!(m.realised_bad_debt, 0);
            prop_assert_eq!(m.uncovered, 0);
        }
    }

    /// Fourth review, items 4-5: a winner realises a gain while a loser on the other side is past bankruptcy and
    /// no keeper has acted. The winner's free balance must be backed by money actually in the vault, so that an
    /// early withdrawal cannot leave later claimants short.
    #[test]
    fn early_winner_cannot_withdraw_unbacked_money() {
        let mut m = market(300, 0);
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let ns = m.v.n_max_short(200).unwrap();
        let s = m.open(1, Side::Short, ns, col(ns)).unwrap(); // 3x short
        let nl = m.v.n_max_long(200).unwrap();
        let l1 = m.open(2, Side::Long, nl, col(nl)).unwrap(); // 3x long
        m.deposit(3, 100_000 * SOL).unwrap();
        for _ in 0..40 { // 3x whale pushes the price up
            let n = m.v.n_max_long(200).unwrap().min(m.p.cap.saturating_sub(m.oi_n[0]));
            if n == 0 || m.open(3, Side::Long, n, col(n)).is_err() { break; }
        }
        let sz = m.pos[l1].size;
        let free_before = m.free[2];
        close_chunked(&mut m, l1, sz, false); // early winner realises its gain; no keeper has touched the short
        let free2 = m.free[2];
        m.withdraw(2, free2).unwrap(); // ... and withdraws everything withdrawable
        assert!(m.is_open(s));
        eprintln!("short exit equity {} | winner withdrew {} (its own collateral back + gain paid by losers so far) | still owed {} | pool {}",
            m.exit_equity(s).unwrap(), free2 as i128 - free_before as i128, m.owed(2), m.pnl_pool);
        assert!(m.backing_ok(), "winner was paid money losers have not paid");
        assert!(m.owed(2) > 0, "the unbacked part of the gain must wait as an owed claim");
        // the market settles: losers pay in first, then the early winner's owed claim is paid from what they paid.
        // Any default would be written off pro rata against owed claims (emergency_settlement_leaves_every_claim_backed),
        // so the early winner would share it instead of passing it to whoever is left.
        let unpaid_before = m.owed(2);
        m.settle_all().unwrap();
        claim_all(&mut m);
        assert!(m.backing_ok());
        assert!(m.owed(2) == 0 || m.uncovered == 0);
        eprintln!("bad debt {} | early winner's owed claim {} -> collected {} more | trading ADL {} | settle haircut {}", m.realised_bad_debt, unpaid_before, m.free[2], m.adl_haircut, m.settle_haircut);
    }

    /// Fourth review 9: the ledger itself rejects a close that moves the mark by more than delta, and the per-slot
    /// budget stops opens (not closes) once the slot's mark has moved 4%.
    #[test]
    fn delta_enforced_on_close_and_slot_budget_gives_closes_priority() {
        let mut m = market(300, 10);
        m.p.slot_delta_bps = 400;
        m.begin_slot(1);
        let col = |n: u128| n + margin::fee(n, 50).unwrap() + 2;
        let mut ids = vec![];
        let n = m.v.n_max_long(200).unwrap();
        ids.push(m.open(1, Side::Long, n, col(n)).unwrap()); // ~2%
        let n = m.v.n_max_long(150).unwrap();
        ids.push(m.open(1, Side::Long, n, col(n)).unwrap()); // ~3.5% used in this slot
        // a further 2% open would exceed the 4% slot budget and is refused; a close is still allowed
        let n = m.v.n_max_long(200).unwrap();
        assert!(m.open(1, Side::Long, n, col(n)).is_err());
        let sz = m.pos[ids[0]].size;
        let chunk = m.max_close_within_delta(ids[0]).unwrap();
        assert!(chunk <= sz);
        m.close(ids[0], chunk).unwrap();
        // next slot: opens allowed again
        m.begin_slot(2);
        let n = m.v.n_max_long(200).unwrap();
        ids.push(m.open(1, Side::Long, n, col(n)).unwrap());
        // a single close bigger than delta is rejected
        let big: u128 = ids.iter().map(|&i| m.pos[i].size).max().unwrap();
        let j = *ids.iter().max_by_key(|&&i| m.pos[i].size).unwrap();
        m.p.delta_bps = 50;
        assert!(m.close(j, big).is_err());
        assert!(m.close(j, 1).is_ok());
    }

    /// Convergence cap: only opens toward the index get the larger cap; away from it the normal cap applies.
    #[test]
    fn convergence_cap_applies_only_toward_the_index() {
        let mut m = market(300, 0);
        m.p.cap = m.v.x / 20; // 5%
        m.p.conv_cap = m.v.x / 4; // 25%
        m.p.conv_tol_bps = 100;
        let mark = m.v.mark_wad().unwrap();
        m.index_wad = mark * 12 / 10; // index 20% above the perp: longs converge, shorts diverge
        assert_eq!(m.cap_for(Side::Long).unwrap(), m.p.conv_cap);
        assert_eq!(m.cap_for(Side::Short).unwrap(), m.p.cap);
        m.index_wad = mark * 8 / 10;
        assert_eq!(m.cap_for(Side::Long).unwrap(), m.p.cap);
        assert_eq!(m.cap_for(Side::Short).unwrap(), m.p.conv_cap);
        m.index_wad = mark * 1005 / 1000; // inside the tolerance: normal cap both ways
        assert_eq!(m.cap_for(Side::Long).unwrap(), m.p.cap);
        assert_eq!(m.cap_for(Side::Short).unwrap(), m.p.cap);
        // a long above the normal cap is accepted only while the index is above the mark
        m.index_wad = mark * 12 / 10;
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let mut opened = 0u128;
        for _ in 0..20 {
            let n = m.v.n_max_long(200).unwrap().min(m.room(Side::Long).unwrap());
            if n == 0 || m.open(1, Side::Long, n, col(n)).is_err() { break; }
            opened += n;
        }
        assert!(opened > m.p.cap, "convergence opens should pass the normal cap");
        m.index_wad = m.v.mark_wad().unwrap(); // perp has converged: no more longs above the normal cap
        assert!(m.open(1, Side::Long, SOL, col(SOL)).is_err());
    }

    /// Fifth review item 6: two winners hold pending claims; one collects early, then the loser defaults.
    /// Under the pro rata claim book both get the same share of their claims whichever collects first, and
    /// the default is shared pro rata.
    #[test]
    fn claim_order_does_not_change_who_gets_what() {
        let mut m = market(300, 0);
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let ns = m.v.n_max_short(200).unwrap();
        let s = m.open(1, Side::Short, ns, col(ns)).unwrap(); // 3x short, the loser
        let nl = m.v.n_max_long(200).unwrap();
        let l2 = m.open(2, Side::Long, nl, col(nl)).unwrap();
        let l3 = m.open(3, Side::Long, nl * 9 / 10, col(nl * 9 / 10)).unwrap();
        m.deposit(4, 100_000 * SOL).unwrap();
        for _ in 0..40 {
            let n = m.v.n_max_long(200).unwrap().min(m.p.cap.saturating_sub(m.oi_n[0]));
            if n == 0 || m.open(4, Side::Long, n, col(n)).is_err() { break; }
        }
        for i in [l2, l3] { let sz = m.pos[i].size; close_chunked(&mut m, i, sz, false); }
        let (o2, o3) = (m.owed(2), m.owed(3));
        assert!(o2 > 0 && o3 > 0, "both winners must be waiting: {} {}", o2, o3);
        assert!(m.is_open(s));
        let run = |first: usize| {
            let mut m = m.clone();
            let base = (m.free[2], m.free[3]);
            m.claim(first).unwrap(); // one winner collects early
            // 80 hours of maximum funding against the short: it pays until its collateral runs out
            for _ in 0..80 { m.apply_funding(-((WAD / 100) as i128), m.v.mark_wad().unwrap()).unwrap(); }
            m.settle_all().unwrap(); // the loser pays what it has and defaults on the rest
            claim_all(&mut m);
            assert!(m.backing_ok() && m.conserved());
            (m.free[2] - base.0, m.free[3] - base.1, m.realised_bad_debt)
        };
        let (a2, a3, bad) = run(2);
        let (b2, b3, _) = run(3);
        eprintln!("claims {} / {} | collected {} / {} (either order) | bad debt {}", o2, o3, a2, a3, bad);
        assert_eq!((a2, a3), (b2, b3), "collection order changed the outcome");
        // same fraction of each claim (pro rata), to within rounding
        let (f2, f3) = (a2 as f64 / o2 as f64, a3 as f64 / o3 as f64);
        assert!(bad > 0, "the scenario must include a default");
        assert!(f2 < 1.0 && (f2 - f3).abs() < 1e-6, "not pro rata: {} vs {}", f2, f3);
    }

    /// Fourth review 6: funding is collected, not just charged. A receiver who settles before the payer gets only
    /// what payers have actually paid (the rest waits as an owed claim); a payer who cannot cover funding produces
    /// bad debt (insurance first), never an unbacked credit.
    #[test]
    fn funding_is_paid_only_from_collected_money() {
        let mut m = market(300, 0);
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let nl = m.v.n_max_long(200).unwrap();
        let long = m.open(1, Side::Long, nl, col(nl)).unwrap();
        let ns = m.v.n_max_short(200).unwrap();
        let short = m.open(2, Side::Short, ns, col(ns)).unwrap();
        // longs pay 1%/h for 60 hours: far more than a 3x long's ~33% margin
        for _ in 0..60 { m.apply_funding((WAD / 100) as i128, m.v.mark_wad().unwrap()).unwrap(); }
        // the receiver closes first: the payer has not been touched, so nothing has been collected yet
        let sz = m.pos[short].size;
        close_chunked(&mut m, short, sz, false);
        assert!(m.backing_ok());
        let owed_short = m.owed(2);
        assert!(owed_short > 0, "uncollected funding must wait as an owed claim");
        // the payer settles: it pays what its collateral covers, the rest is bad debt, recognised now
        let sz = m.pos[long].size;
        close_chunked(&mut m, long, sz, false);
        assert!(m.backing_ok());
        assert!(m.realised_bad_debt > 0, "a payer that cannot cover its funding creates bad debt");
        claim_all(&mut m);
        assert!(m.backing_ok());
        // with no insurance the shortfall stays uncovered and the receiver's remaining claim is what is unpaid
        assert!(m.owed(2) <= owed_short);
        // final loss allocation writes the receiver's unpaid claim off against the uncovered default; what can remain
        // uncovered is rounding dust with no claimant (payers are charged rounded up, receivers credited rounded down)
        m.settle_all().unwrap();
        claim_all(&mut m);
        assert!(m.owed(2) == 0 && m.uncovered <= 2 && m.backing_ok(), "owed {} uncovered {}", m.owed(2), m.uncovered);
    }

    #[test]
    fn rescale_flat_market_is_free_and_grows_depth_and_cap() {
        let mut m = market(300, 10);
        m.p.rescale_max_step_bps = 2000;
        let (x0, y0, cap0, mark0) = (m.v.x, m.y0, m.p.cap, m.v.mark_wad().unwrap());
        assert_eq!(m.rescale(WAD * 2).unwrap(), WAD + WAD / 5); // capped at +20% per step
        assert_eq!(m.v.x, x0 * 6 / 5);
        assert_eq!(m.y0, m.v.y);
        assert!(m.y0 >= y0 * 6 / 5 - 1);
        assert_eq!(m.p.cap, cap0 * 6 / 5);
        assert!(m.v.mark_wad().unwrap().abs_diff(mark0) * 1_000_000 <= mark0);
        assert_eq!(m.rescale_spent, 0);
    }

    #[test]
    fn rescale_limited_by_budget_and_refused_with_uncovered_debt() {
        let mut m = market(300, 10);
        m.p.rescale_max_step_bps = 2000;
        // a net long position: rescaling it costs real money
        let n = m.v.n_max_long(200).unwrap();
        for _ in 0..6 { m.open(1, Side::Long, n / 2, n).unwrap(); }
        let full = m.rescale_cost(WAD + WAD / 5).unwrap();
        assert!(full > 0);
        m.rescale_budget = (full / 2) as u128;
        m.vault += (full / 2) as u128;
        let s = m.rescale(WAD + WAD / 5).unwrap();
        assert!(s > WAD && s < WAD + WAD / 5, "partial rescale expected, got {s}");
        assert!(m.rescale_budget < (full / 2) as u128);
        assert!(m.conserved());
        let mut z = m.clone();
        z.rescale_budget = 0;
        z.uncovered = 1;
        assert_eq!(z.rescale(WAD + WAD / 5).unwrap(), WAD);
    }

    /// Diagnostics (run with --ignored --nocapture): the rescale property test really rescales, with open positions.
    #[test]
    #[ignore]
    fn rescale_activity_stats() {
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(1000));
        let st = std::cell::RefCell::new([0u64; 5]); // runs, rescales, rescales with open net, partial (budget-limited), SOL spent x1000
        let _ = runner.run(&(150u128..2_000, 0u128..30, prop::collection::vec(op(), 1..150)), |(q, seed, ops)| {
            let mut m = market(q, 10);
            m.p.rescale_fee_share_bps = 2000;
            m.p.rescale_max_step_bps = 2000;
            m.rescale_budget += seed * SOL;
            m.vault += seed * SOL;
            for o in ops {
                if let Op::Rescale(pm) = o {
                    let net = m.oi_tok[0] != m.oi_tok[1];
                    let target = WAD + WAD * pm as u128 / 1000;
                    let s = m.rescale(target).unwrap();
                    let mut x = st.borrow_mut();
                    if s > WAD { x[1] += 1; if net { x[2] += 1; } if s < target.min(WAD + WAD / 5) { x[3] += 1; } }
                } else {
                    let _ = run(&mut m, vec![o], true);
                }
            }
            let mut x = st.borrow_mut();
            x[0] += 1;
            x[4] += (m.rescale_spent / (SOL / 1000)) as u64;
            Ok(())
        });
        let x = st.borrow();
        eprintln!("{} runs: rescales applied {} | with a net open position {} | budget-limited (partial) {} | budget spent {:.3} SOL total", x[0], x[1], x[2], x[3], x[4] as f64 / 1000.0);
    }

    /// Diagnostics (run with --ignored --nocapture): shows the property tests exercise real activity.
    #[test]
    #[ignore]
    fn ledger_activity_stats() {
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(500));
        let stats = std::cell::RefCell::new([0u64; 7]); // opens, liquidations, runs w/ bad debt, runs w/ uncovered, runs w/ negative pnl_pool, max open positions
        let _ = runner.run(&(150u128..2_000, prop::collection::vec(op(), 1..150), any::<bool>()), |(q, ops, keepers)| {
            let mut m = market(q, 5);
            let mut saw_bad = false; let mut saw_neg = false; let mut liqs = 0; let mut real_bad = false;
            for o in ops {
                let before = m.pos.len();
                let _ = run(&mut m, vec![o], false);
                if m.pos.len() > before { stats.borrow_mut()[0] += 1; }
                if keepers { liqs += keep(&mut m); }
                let r = m.report().unwrap();
                saw_bad |= r.bad_debt > 0; saw_neg |= m.total_owed() > 0; real_bad |= m.realised_bad_debt > 0;
                let open = (0..m.pos.len()).filter(|&j| m.is_open(j)).count() as u64;
                let mut st = stats.borrow_mut(); st[5] = st[5].max(open);
            }
            let mut st = stats.borrow_mut();
            st[1] += liqs as u64; st[2] += saw_bad as u64; st[6] += real_bad as u64; st[3] += (m.uncovered > 0) as u64; st[4] += saw_neg as u64;
            Ok(())
        });
        let s = stats.borrow();
        eprintln!("500 runs (half with keepers): opens {} | liquidations {} | runs with settle-now bad debt {} | runs with realised bad debt {} | runs with uncovered debt {} | runs where a winner had to wait for losers to pay (owed > 0) {} | max simultaneous positions {}", s[0], s[1], s[2], s[6], s[3], s[4], s[5]);
    }

    /// Who pays for a squeeze? Runs the same op sequence with insurance takeover off and on (insurance seeded at
    /// the design target, 5% of 2 x cap), then lets the fund unwind and force-settles. Reports, in SOL:
    /// whale net, other traders' net, insurance change, realised bad debt, ADL haircuts, uncovered.
    fn squeeze_outcome(ops: &[Op], q: u128, takeover: bool) -> [f64; 7] {
        let target = q * 5 * SOL / 4 * 2 / 20; // 5% of 2 x cap, cap = x0/4, x0 = 5 q
        let mut m = market(q, 0);
        m.deposit(N - 1, 0).unwrap();
        m.insurance += target;
        m.vault += target;
        m.p.insurance_takeover = takeover;
        let start: Vec<u128> = m.free.clone();
        let ins0 = m.insurance;
        let ops: Vec<Op> = ops.iter().filter(|o| !matches!(o, Op::Withdraw(..) | Op::Deposit(..))).cloned().collect();
        let _ = run(&mut m, ops, true);
        for _ in 0..3 {
            for j in 0..m.pos.len() { while m.unwind_insurance(j).unwrap() {} }
        }
        let settle_haircut = m.settle_all().unwrap();
        claim_all(&mut m);
        let s = |x: i128| x as f64 / SOL as f64;
        let whale = s(m.free[0] as i128 - start[0] as i128);
        let others: i128 = (1..N - 1).map(|a| m.free[a] as i128 - start[a] as i128).sum();
        [whale, s(others), s(m.insurance as i128 - ins0 as i128), s(m.realised_bad_debt as i128), s((m.adl_haircut + settle_haircut) as i128), s(m.uncovered as i128), m.takeovers as f64]
    }

    /// Caps follow the fund: with no insurance nothing can open; with insurance I and ratio 10%, a side's open
    /// notional never exceeds 10 x I; the cap grows as the fund grows.
    #[test]
    fn caps_follow_the_insurance_fund() {
        let mut m = market(150, 0);
        m.p.insurance_cap_ratio_bps = 1000;
        let n = m.v.n_max_long(m.p.delta_bps).unwrap() / 2;
        assert!(m.open(1, Side::Long, n, n).is_err(), "no insurance: no market");
        m.insurance += 2 * SOL;
        m.vault += 2 * SOL;
        assert_eq!(m.effective_cap().unwrap(), 20 * SOL);
        let mut opened = 0u128;
        while m.open(1, Side::Long, SOL, SOL).is_ok() { opened += SOL; }
        assert!(opened <= 20 * SOL && opened >= 19 * SOL, "opened {opened}");
        m.insurance += 3 * SOL;
        m.vault += 3 * SOL;
        assert!(m.open(1, Side::Long, SOL, SOL).is_ok(), "cap grows with the fund");
        assert!(m.conserved());
    }

    /// With insurance takeover and the fund at its design target, the squeeze that cascades into 11 SOL of
    /// bad debt without takeover produces none, never touches winners, and cuts the attacker's profit.
    #[test]
    fn takeover_contains_the_squeeze_cascade() {
        let det = vec![Op::Open(1, false, 79, 10), Op::Open(1, false, 690, 10), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10),
            Op::Push(false, 27), Op::Open(1, false, 1, 10), Op::Close(21, 85), Op::Close(20, 86), Op::Open(1, false, 704, 11), Op::Close(5, 70), Op::Close(12, 88),
            Op::Close(1, 63), Op::Open(1, false, 824, 12), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10), Op::Push(true, 29), Op::Close(6, 84)];
        let off = squeeze_outcome(&det, 150, false);
        let on = squeeze_outcome(&det, 150, true);
        assert!(off[3] > 1.0, "without takeover the cascade should create bad debt");
        assert_eq!(on[3], 0.0, "takeover: no bad debt");
        assert!(on[2] >= 0.0, "takeover: insurance not drawn");
        assert_eq!(on[4] + on[5], 0.0, "takeover: no haircuts, nothing uncovered");
        assert!(on[0] < off[0] / 2.0, "takeover should at least halve the attacker's profit: {} vs {}", on[0], off[0]);
    }

    /// Seventh review item 6 & Eighth review item 7: stress-based insurance sizing WITH full terminal settlement
    /// (`settle_all()` + `claim_all()`), evaluating BOTH:
    ///  1. **Immediate wind-down (no keeper recovery)**: keepers stay offline straight into emergency `settle_all()`,
    ///     including insurance-held positions and outstanding claims — measures exact total bad debt + haircuts
    ///     needed to settle cleanly with zero recovery;
    ///  2. **Limited keeper recovery + full terminal settlement**: keepers get a finite budget (50 steps, then
    ///     up to 50 unwind steps), followed by full `settle_all()` + `claim_all()`;
    ///  3. **Circuit breaker ON** (`funding_stale_secs = 3600`, `enforce_liq_before_funding = true`): same targeted
    ///     outages when the contract itself suspends funding once keepers are stale or positions are liquidatable,
    ///     followed by immediate wind-down (`settle_all()`).
    /// Reports realised bad debt (total insurance needed to avoid haircuts), peak uncovered, settlement haircut,
    /// and unpaid claims after settlement. A search, not a proof.
    /// Run: PROPTEST_CASES=20000 cargo test -p sollaunch-math --release insurance_stress_search -- --ignored --nocapture
    #[test]
    #[ignore]
    fn insurance_stress_search() {
        use proptest::test_runner::{Config, TestRunner};
        use std::cell::Cell;
        // Full terminal settlement without idealized keeper recovery (eighth review item 7):
        // returns (total_bad_debt, max_uncovered, settle_haircut, unpaid_claims)
        let settle_zero_recovery = |m: &mut Market| -> (u128, u128, u128, u128) {
            let _ = m.settle_all().unwrap();
            claim_all(m);
            assert!(m.conserved() && m.backing_ok());
            (m.realised_bad_debt, m.max_uncovered, m.settle_haircut, m.total_owed())
        };
        let settle_limited_recovery = |m: &mut Market| -> (u128, u128, u128, u128) {
            let mut budget = 50usize;
            while budget > 0 {
                let worst = (0..m.pos.len())
                    .filter(|&j| m.is_liquidatable(j).unwrap())
                    .min_by(|&a, &b| m.health(a).unwrap().partial_cmp(&m.health(b).unwrap()).unwrap());
                match worst { Some(j) => { m.liquidate(j, N - 1).unwrap(); budget -= 1; } None => break }
            }
            let mut u_budget = 50usize;
            for j in 0..m.pos.len() {
                while u_budget > 0 && m.unwind_insurance(j).unwrap() { u_budget -= 1; }
            }
            let _ = m.settle_all().unwrap();
            claim_all(m);
            assert!(m.conserved() && m.backing_ok());
            (m.realised_bad_debt, m.max_uncovered, m.settle_haircut, m.total_owed())
        };
        const HOURS: [u32; 6] = [0, 1, 4, 8, 24, 72];
        println!("=== Part A: Full terminal settlement (NO circuit breaker, zero keeper recovery -> straight to settle_all) ===");
        println!("Worst total realised bad debt (insurance needed for zero haircut) as % of side cap (SOL in brackets).");
        println!("cap   lev  Q_ref  cap SOL | outage 0 h       | 1 h              | 4 h              | 8 h              | 24 h             | 72 h             | random (lim rec)");
        for &(cap_bps, lev) in &[(500u128, 2u32), (500, 3), (1000, 2), (1000, 3), (2500, 3)] {
            for q in [150u128, 500] {
                let mk = |cb: bool| {
                    let mut m = market(q, 0);
                    m.p.cap = m.v.x * cap_bps / 10_000;
                    m.p.margin.max_leverage = lev as u128;
                    m.p.insurance_takeover = true;
                    if cb {
                        m.p.funding_stale_secs = 3600;
                        m.p.enforce_liq_before_funding = true;
                    }
                    m
                };
                let cap = mk(false).p.cap;
                let mut by_h = [0u128; 6];
                for (hi, &hours) in HOURS.iter().enumerate() {
                    for long in [true, false] {
                        let mut m = mk(false);
                        let mut ops = vec![];
                        for _ in 0..60 { for a in 1..N - 1 { ops.push(Op::Open(a, long, 1000, (lev * 10) as u16)); } }
                        ops.push(Op::Push(!long, 255));
                        for _ in 0..hours { ops.push(Op::Funding(if long { 10_000 } else { -10_000 }, 100)); }
                        run(&mut m, ops, false).unwrap();
                        let (bad, _munc, _shc, owed) = settle_zero_recovery(&mut m);
                        assert_eq!(owed, 0, "unpaid claims left after terminal settlement");
                        by_h[hi] = by_h[hi].max(bad);
                    }
                }
                let worst_r = Cell::new(0u128);
                let mut runner = TestRunner::new_with_rng(Config { cases: cases(), failure_persistence: None, ..Config::default() }, proptest::test_runner::TestRng::deterministic_rng(proptest::test_runner::RngAlgorithm::ChaCha));
                runner.run(&prop::collection::vec(op(), 1..150), |ops| {
                    let mut m = mk(false);
                    run(&mut m, ops, false)?;
                    let (b, _, _, owed) = settle_limited_recovery(&mut m);
                    assert_eq!(owed, 0);
                    worst_r.set(worst_r.get().max(b));
                    Ok(())
                }).unwrap();
                let f = |x: u128| x as f64 / 1e9;
                let cell = |x: u128| format!("{:>5.1}% ({:>6.2})", 100.0 * x as f64 / cap as f64, f(x));
                println!("{:>4}% {:>3}x {:>5}  {:>7.2} | {} | {} | {} | {} | {} | {} | {}", cap_bps / 100, lev, q, f(cap),
                    cell(by_h[0]), cell(by_h[1]), cell(by_h[2]), cell(by_h[3]), cell(by_h[4]), cell(by_h[5]), cell(worst_r.get()));
            }
        }
        println!();
        println!("=== Part B: Same targeted outages WITH contract-enforced funding circuit breaker (1 h stale, liq sweep required) + full settle_all ===");
        println!("cap   lev  Q_ref  cap SOL | outage 0 h       | 1 h              | 4 h              | 8 h              | 24 h             | 72 h             | funding blocked");
        for &(cap_bps, lev) in &[(500u128, 2u32), (500, 3), (1000, 2), (1000, 3), (2500, 3)] {
            for q in [150u128, 500] {
                let mk = || {
                    let mut m = market(q, 0);
                    m.p.cap = m.v.x * cap_bps / 10_000;
                    m.p.margin.max_leverage = lev as u128;
                    m.p.insurance_takeover = true;
                    m.p.funding_stale_secs = 3600;
                    m.p.enforce_liq_before_funding = true;
                    m
                };
                let cap = mk().p.cap;
                let mut by_h = [0u128; 6];
                let mut blocked_72 = 0u32;
                for (hi, &hours) in HOURS.iter().enumerate() {
                    for long in [true, false] {
                        let mut m = mk();
                        let mut ops = vec![];
                        for _ in 0..60 { for a in 1..N - 1 { ops.push(Op::Open(a, long, 1000, (lev * 10) as u16)); } }
                        ops.push(Op::Push(!long, 255));
                        run(&mut m, ops, false).unwrap();
                        let rate = (if long { 10_000i128 } else { -10_000i128 }) * (WAD as i128) / 1_000_000;
                        let mut blocked = 0u32;
                        for h in 1..=hours {
                            m.set_time(h as u64 * 3600);
                            let ema = m.v.mark_wad().unwrap();
                            if m.apply_funding(rate, ema).is_err() { blocked += 1; }
                        }
                        if hours == 72 { blocked_72 = blocked_72.max(blocked); }
                        let (bad, _, _, owed) = settle_zero_recovery(&mut m);
                        assert_eq!(owed, 0);
                        by_h[hi] = by_h[hi].max(bad);
                    }
                }
                let f = |x: u128| x as f64 / 1e9;
                let cell = |x: u128| format!("{:>5.1}% ({:>6.2})", 100.0 * x as f64 / cap as f64, f(x));
                println!("{:>4}% {:>3}x {:>5}  {:>7.2} | {} | {} | {} | {} | {} | {} | {}/72", cap_bps / 100, lev, q, f(cap),
                    cell(by_h[0]), cell(by_h[1]), cell(by_h[2]), cell(by_h[3]), cell(by_h[4]), cell(by_h[5]), blocked_72);
            }
        }
    }

    #[test]
    #[ignore]
    fn squeeze_takeover_comparison() {
        // the deterministic squeeze found by the property tests, then random squeeze-heavy runs
        let det = vec![Op::Open(1, false, 79, 10), Op::Open(1, false, 690, 10), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10),
            Op::Push(false, 27), Op::Open(1, false, 1, 10), Op::Close(21, 85), Op::Close(20, 86), Op::Open(1, false, 704, 11), Op::Close(5, 70), Op::Close(12, 88),
            Op::Close(1, 63), Op::Open(1, false, 824, 12), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10), Op::Push(true, 29), Op::Close(6, 84)];
        for tk in [false, true] {
            let r = squeeze_outcome(&det, 150, tk);
            eprintln!("deterministic squeeze, takeover={tk}: whale {:+.2} others {:+.2} insurance {:+.2} bad debt {:.2} haircuts {:.2} uncovered {:.2} takeovers {}", r[0], r[1], r[2], r[3], r[4], r[5], r[6]);
        }
        use proptest::strategy::ValueTree;
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        let strat = (150u128..2_000, prop::collection::vec(op(), 20..150));
        let mut agg = [[0f64; 7]; 2];
        let mut runs_socialised = [0u32; 2];
        let n = 400;
        for _ in 0..n {
            let (q, ops) = strat.new_tree(&mut runner).unwrap().current();
            for (k, tk) in [false, true].into_iter().enumerate() {
                let r = squeeze_outcome(&ops, q, tk);
                for i in 0..7 { agg[k][i] += r[i]; }
                if r[4] + r[5] > 1e-9 { runs_socialised[k] += 1; }
            }
        }
        for k in 0..2 {
            let a = agg[k];
            eprintln!("{n} random runs, takeover={}: whale {:+.1} others {:+.1} insurance {:+.1} bad debt {:.1} haircuts {:.1} uncovered {:.1} takeovers {} | runs with haircut/uncovered {}",
                k == 1, a[0], a[1], a[2], a[3], a[4], a[5], a[6], runs_socialised[k]);
        }
    }

    /// Regression / documented limitation: a side-wide short squeeze (whale shorts at the cap, then a large
    /// buyback) cascades through on-curve liquidations into bad debt even with exit-value margin, chunked
    /// liquidation and keepers re-checking after every chunk, when insurance takeover is OFF.
    #[test]
    fn side_wide_squeeze_creates_bad_debt() {
        let ops = vec![Op::Open(1, false, 79, 10), Op::Open(1, false, 690, 10), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10),
            Op::Push(false, 27), Op::Open(1, false, 1, 10), Op::Close(21, 85), Op::Close(20, 86), Op::Open(1, false, 704, 11), Op::Close(5, 70), Op::Close(12, 88),
            Op::Close(1, 63), Op::Open(1, false, 824, 12), Op::Open(1, false, 1, 10), Op::Open(1, false, 1, 10), Op::Push(true, 29), Op::Close(6, 84)];
        let mut m = market(150, 0);
        for o in ops {
            let before: Vec<(usize, Pos, i128)> = (0..m.pos.len()).filter(|&j| m.is_open(j)).map(|j| {
                let p = m.pos[j]; let mark = m.v.mark_wad().unwrap();
                let mp = MPos { side: p.side, size: p.size, entry_notional: p.entry_n, collateral: p.collateral.max(0) as u128 };
                (j, p, margin::equity_at(&mp, mark, m.funding_owed(j).unwrap()).unwrap())
            }).collect();
            let bd0 = m.realised_bad_debt;
            let mark0 = m.v.mark_wad().unwrap();
            let _ = run(&mut m, vec![o.clone()], true);
            if m.realised_bad_debt > bd0 {
                eprintln!("BAD DEBT +{} on {:?}; mark {} -> {} ({:+.2}%)", m.realised_bad_debt - bd0, o, mark0, m.v.mark_wad().unwrap(), (m.v.mark_wad().unwrap() as f64 / mark0 as f64 - 1.0) * 100.0);
                assert!(m.v.mark_wad().unwrap() as f64 / mark0 as f64 > 1.5, "expected the cascade to come from a >50% squeeze");
                for (j, p, eq) in before { if !m.is_open(j) { eprintln!("   closed pos {j}: owner {} {:?} size {} n {} coll {} equity-at-mark-before {} ({:.2}% of n)", p.owner, p.side, p.size, p.entry_n, p.collateral, eq, eq as f64 / p.entry_n as f64 * 100.0); } }
                break;
            }
        }
        assert!(m.realised_bad_debt > 0, "squeeze case no longer produces bad debt: update the docs/claims");
        assert!(m.conserved());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(cases()))]

        /// Seventh review P0: settlement must not depend on the order positions are registered in. The same state with
        /// its positions permuted (registration order changes; nothing else does) must give every account the same
        /// final balance, including when the PnL pool already holds money and losers cannot cover everything.
        #[test]
        fn settlement_is_independent_of_registration_order(q in 150u128..2_000, ins in 0u128..20, ops in prop::collection::vec(op(), 1..150),
                                                         seed in any::<u64>()) {
            let mut m = market(q, ins);
            run(&mut m, ops, false)?;
            let mut p = m.clone();
            // deterministic shuffle of the position list
            let mut x = seed | 1;
            for i in (1..p.pos.len()).rev() { x ^= x << 13; x ^= x >> 7; x ^= x << 17; let j = (x % (i as u64 + 1)) as usize; p.pos.swap(i, j); }
            for mm in [&mut m, &mut p] { mm.settle_all().unwrap(); claim_all(mm); }
            for a in 0..m.free.len() {
                let d = m.free[a].abs_diff(p.free[a]);
                // per-position rounding (P* values, ceil haircuts) may differ by a few lamports
                prop_assert!(d <= 2 * m.pos.len() as u128 + 4, "account {} gets {} vs {} depending on registration order (pool before settle {})", a, m.free[a], p.free[a], 0);
            }
        }

        /// Emergency settlement from any reachable state (with or without keepers, squeezes included):
        /// every position ends closed, lamports are conserved, and every remaining claim (free balances +
        /// fees) is backed by the vault net of insurance, except a reported `uncovered` residual that can
        /// only arise when winners' gains are smaller than the bad debt beyond insurance.
        #[test]
        fn emergency_settlement_leaves_every_claim_backed(q in 150u128..2_000, ins in 0u128..50, keepers in any::<bool>(), tk in any::<bool>(), ops in prop::collection::vec(op(), 1..150)) {
            let mut m = market(q, ins);
            m.p.insurance_takeover = tk;
            run(&mut m, ops, keepers)?;
            m.settle_all().unwrap();
            prop_assert!((0..m.pos.len()).all(|i| !m.is_open(i)));
            prop_assert!(m.conserved(), "conservation broken");
            prop_assert_eq!(m.oi_tok, [0, 0]);
            prop_assert_eq!(m.oi_n, [0, 0]);
            prop_assert!(m.backing_ok());
            claim_all(&mut m);
            prop_assert!(m.backing_ok());
            // loss allocation is complete: uncovered debt was written off against owed claims, and every remaining
            // owed claim is paid from the pool
            let owed: u128 = m.total_owed();
            prop_assert!(owed == 0 || m.uncovered == 0, "owed {} left while uncovered {}", owed, m.uncovered);
            prop_assert_eq!(owed, 0, "owed claims left unpaid after settlement: {} (pool {})", owed, m.pnl_pool);
            let claims: u128 = m.free.iter().sum::<u128>() + m.fees;
            prop_assert!(claims + m.insurance + m.rescale_budget <= m.vault, "claims {} + ins {} > vault {}", claims, m.insurance, m.vault);
        }

        /// P* settlement pays the curve unwind total (never more; rounding dust only), and closing every
        /// position one by one on the curve, longs first or shorts first, pays the same total.
        #[test]
        fn settlement_total_equals_sequential_curve_closes(q in 150u128..2_000, ops in prop::collection::vec(op(), 1..120), longs_first in any::<bool>()) {
            let mut m = market(q, 0);
            run(&mut m, ops, false)?;
            let open: Vec<usize> = (0..m.pos.len()).filter(|&i| m.is_open(i)).collect();
            if open.is_empty() { return Ok(()); }
            let exact = m.curve_unwind_total().unwrap();
            let pstar_total: i128 = m.pstar_pnls().unwrap().iter().map(|x| x.1).sum();
            prop_assert!(pstar_total <= exact, "P* total {} exceeds curve unwind total {}", pstar_total, exact);
            prop_assert!(exact - pstar_total <= 2 * open.len() as i128, "P* dust {}", exact - pstar_total);
            let mut v = m.v;
            let mut order = open.clone();
            order.sort_by_key(|&i| (m.pos[i].side == Side::Long) != longs_first);
            let mut seq: i128 = 0;
            for &i in &order {
                let p = m.pos[i];
                match p.side {
                    Side::Long => { let (out, nv) = v.close_long(p.size).unwrap(); v = nv; seq += out as i128 - p.basis as i128; }
                    Side::Short => { let (cost, nv) = v.close_short(p.size).unwrap(); v = nv; seq += p.basis as i128 - cost as i128; }
                }
            }
            prop_assert!((seq - exact).abs() <= 2 * open.len() as i128 + 2, "sequential {} vs unwind {}", seq, exact);
        }
    }

    /// The reviewer's counterexample: 100 SOL / 100 tokens, one 25 SOL long. A curve close returns 25 SOL
    /// (PnL 0); the common mark 1.5625 would value it at 31.25 SOL (PnL +6.25) that nobody funds.
    /// Settlement at P* returns 25 SOL minus rounding dust.
    #[test]
    fn reviewer_counterexample_common_price_vs_pstar() {
        let v = Vamm::new(100 * SOL, 100 * SOL).unwrap();
        let mut p = market(150, 0).p;
        p.fee_bps = 0;
        p.cap = 100 * SOL;
        p.delta_bps = 10_000;
        let mut m = Market::new(p, v, 2, 0);
        m.deposit(0, 100 * SOL).unwrap();
        m.open(0, Side::Long, 25 * SOL, 25 * SOL).unwrap();
        assert_eq!((m.v.x, m.v.y), (125 * SOL, 80 * SOL));
        let at_mark = m.pos[0].size as f64 * m.v.mark_wad().unwrap() as f64 / WAD as f64 / SOL as f64;
        assert!((at_mark - 31.25).abs() < 1e-6, "{at_mark}");
        let before = m.free[0];
        m.settle_all().unwrap();
        let back = m.free[0] - before;
        assert!(back <= 25 * SOL && 25 * SOL - back <= 2, "P* settlement returned {back}");
        assert!(m.conserved());
        assert_eq!((m.v.x, m.v.y), (100 * SOL, 100 * SOL));
    }

    #[test]
    fn single_price_settlement_is_not_zero_sum_when_unbalanced() {
        // Why settlement uses the net-unwind price P*, not one external/TWAP price.
        let mut m = market(500, 0);
        m.open(0, Side::Long, 20 * SOL, 10 * SOL).unwrap();
        m.open(1, Side::Long, 20 * SOL, 10 * SOL).unwrap();
        m.open(2, Side::Short, 5 * SOL, 5 * SOL).unwrap();
        let p = m.v.mark_wad().unwrap();
        let (l, s) = (m.oi_tok[0], m.oi_tok[1]);
        let at_mark = (l as f64 - s as f64) * p as f64 / WAD as f64 - (m.oi_n[0] as f64 - m.oi_n[1] as f64);
        let at_unwind = m.v.close_net_value(l as i128 - s as i128).unwrap() as f64 - (m.oi_n[0] as f64 - m.oi_n[1] as f64);
        // marking the net long at the current mark overstates what the curve can pay
        assert!(at_mark > at_unwind && at_mark > 0.0, "mark {at_mark} unwind {at_unwind}");
        assert!(at_unwind <= 0.0);
    }

    /// Eighth review §4: deterministic regression where settling funding reduces outstanding claims and
    /// variation margin reduces them further — claims must strictly stay <= the funding-only copy.
    #[test]
    fn vm_never_increases_owed_when_funding_reduces_claims() {
        let mut m = market(300, 0);
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let ns = m.v.n_max_short(200).unwrap();
        let s = m.open(1, Side::Short, ns, col(ns)).unwrap();
        let nl = m.v.n_max_long(200).unwrap();
        let l1 = m.open(2, Side::Long, nl, col(nl)).unwrap();
        m.deposit(3, 100_000 * SOL).unwrap();
        for _ in 0..20 {
            let n = m.v.n_max_long(200).unwrap().min(m.p.cap.saturating_sub(m.oi_n[0]));
            if n == 0 || m.open(3, Side::Long, n, col(n)).is_err() { break; }
        }
        // long closes at a profit -> waiting claim exists
        let sz = m.pos[l1].size;
        close_chunked(&mut m, l1, sz, false);
        let owed0 = m.total_owed();
        assert!(owed0 > 0, "winner must hold a waiting claim");
        // funding against shorts so settling s pays funding into pnl_pool (reducing owed) AND s is also losing at P*
        m.apply_funding(-((WAD / 100) as i128), m.v.mark_wad().unwrap()).unwrap();
        let mut f = m.clone();
        f.settle_funding(s).unwrap();
        assert!(f.total_owed() < owed0, "funding settlement must have reduced claims: {} vs {}", f.total_owed(), owed0);
        let moved = m.settle_open_loss(s).unwrap();
        assert!(moved > 0, "VM must settle open loss on the underwater short");
        assert!(m.total_owed() <= f.total_owed(), "VM increased claims vs funding-only: {} > {}", m.total_owed(), f.total_owed());
        assert_eq!(m.exit_equity(s).unwrap(), f.exit_equity(s).unwrap());
        assert!(m.conserved() && m.backing_ok());
    }

    /// Eighth review items 5 & 6: terminal settlement write-off enters `settle_haircut` ONLY (not `adl_haircut`),
    /// and `max_uncovered` captures the transient uncovered peak before settlement writes it off.
    #[test]
    fn settlement_haircut_not_double_counted_and_max_uncovered_captured() {
        let mut m = market(300, 0);
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let nl = m.v.n_max_long(200).unwrap();
        let long = m.open(1, Side::Long, nl, col(nl)).unwrap();
        let ns = m.v.n_max_short(200).unwrap();
        let short = m.open(2, Side::Short, ns, col(ns)).unwrap();
        for _ in 0..60 { m.apply_funding((WAD / 100) as i128, m.v.mark_wad().unwrap()).unwrap(); }
        // receiver closes first (claim waits), then payer closes and creates uncovered bad debt
        let sz = m.pos[short].size;
        close_chunked(&mut m, short, sz, false);
        let sz = m.pos[long].size;
        close_chunked(&mut m, long, sz, false);
        let peak_before = m.uncovered;
        assert!(peak_before > 0);
        assert_eq!(m.max_uncovered, peak_before);
        assert_eq!(m.adl_haircut, 0, "no trading-time ADL occurred");
        let shc = m.settle_all().unwrap();
        assert!(shc > 0, "terminal write-off must be recorded in settle_haircut");
        assert_eq!(m.settle_haircut, shc);
        assert_eq!(m.adl_haircut, 0, "terminal write-off must NOT be double-counted in adl_haircut");
        assert!(m.max_uncovered >= peak_before, "max_uncovered must preserve peak after write-off");
        assert!(m.uncovered <= 2);
    }

    /// Eighth review item 8: contract-enforced funding circuit breaker rejects funding when any position is
    /// liquidatable or when keepers are stale, puts the market in close-only for opens when stale, leaves
    /// rejected calls completely atomic, and re-enables once keepers sweep and confirm.
    #[test]
    fn funding_circuit_breaker_blocks_funding_and_opens_when_stale_or_unliquidated() {
        let mut m = market(300, 10);
        m.p.funding_stale_secs = 3600;
        m.p.enforce_liq_before_funding = true;
        let col = |n: u128| n / 3 + margin::fee(n, 50).unwrap() + 2;
        let ns = m.v.n_max_short(200).unwrap();
        let s = m.open(1, Side::Short, ns, col(ns)).unwrap();
        // push price up so the 3x short becomes liquidatable
        for _ in 0..35 {
            let n = m.v.n_max_long(200).unwrap().min(m.p.cap.saturating_sub(m.oi_n[0]));
            if n == 0 || m.open(0, Side::Long, n, col(n)).is_err() { break; }
        }
        assert!(m.is_liquidatable(s).unwrap(), "short must be liquidatable");
        // 1. Even before stale timeout, funding & confirm_liq_sweep must REJECT while a liquidatable position exists
        m.set_time(1800);
        let snap = m.clone();
        assert!(m.apply_funding((WAD / 100) as i128, m.v.mark_wad().unwrap()).is_err());
        assert_eq!(m, snap, "rejected funding must not mutate state");
        assert!(m.confirm_liq_sweep().is_err());
        assert_eq!(m, snap, "rejected confirm_liq_sweep must not mutate state");
        // 2. After stale timeout (> 3600 s since last_liq_sweep=0), market is close-only: opens rejected, closes/liqs allowed
        m.set_time(3601);
        assert!(m.keeper_stale() && m.is_close_only());
        let snap2 = m.clone();
        let ns2 = m.v.n_max_short(200).unwrap();
        assert!(m.open(2, Side::Short, ns2 / 4, col(ns2 / 4)).is_err(), "opens must be rejected while stale");
        assert_eq!(m, snap2, "rejected stale open must not mutate state");
        assert!(m.apply_funding(0, m.v.mark_wad().unwrap()).is_err(), "funding rejected while stale even at r=0");
        // 3. Keepers liquidate the underwater position and confirm sweep -> circuit breaker clears
        keep(&mut m);
        assert!(!m.has_liquidatable().unwrap());
        m.confirm_liq_sweep().unwrap();
        assert!(!m.keeper_stale() && !m.is_close_only());
        assert!(m.apply_funding((WAD / 100) as i128, m.v.mark_wad().unwrap()).is_ok());
        let ns3 = m.v.n_max_short(200).unwrap();
        assert!(m.open(2, Side::Short, ns3 / 4, col(ns3 / 4)).is_ok(), "opens work again after clean sweep");
        assert!(m.conserved() && m.backing_ok());
    }
}
