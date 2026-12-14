//! The vault-perp engine: a line-by-line port of Elysium's `VaultPerp.sol` (Stage 1, frozen Dec 4 2026, shut-down
//! window Dec 9 2026) to plain Rust over in-memory state, so it is unit- and property-tested on the host.
//! The program (lib.rs) loads accounts, calls these functions and stores the result; an `Err` aborts the whole
//! instruction, so nothing half-applied is ever written (the Solidity `revert`).
//!
//! Units: money in lamports, token sizes in raw units, prices WAD (lamports per raw unit x 1e18), bps 1e4.
//! Differences from the EVM contract (pump.fun has no hook):
//!  - prices and depth come from our own oracle (`Feed`), built from PumpSwap reserves;
//!  - no spot-fee share flows into the vault (`syncSpotFees` is gone), and there is no whale fee;
//!  - positions are accounts, so the per-market open list is a count (keepers find positions by scanning);
//!  - a keeper's cut is returned to the caller, which credits the keeper's balance account.
use anchor_lang::prelude::*;
use sollaunch_math::fp::{mul_div_ceil, mul_div_floor, MathError, BPS, WAD};
use sollaunch_math::oracle::q_ref_update;
use sollaunch_math::vperp as vm;

pub const LONG: u8 = 0;
pub const SHORT: u8 = 1;
pub const FAST_WINDOW: u32 = 60;
pub const NEVER: u64 = u64::MAX;
pub const SOL: u128 = 1_000_000_000;

/// Time floors for config values. The `localnet` build (local demo chain only, where time can't be fast-forwarded)
/// lowers them to minutes; release builds must not enable it (the deploy kit checks).
#[cfg(not(feature = "localnet"))]
pub const MIN_AGE_FLOOR: u32 = 900;
#[cfg(feature = "localnet")]
pub const MIN_AGE_FLOOR: u32 = 60;
#[cfg(not(feature = "localnet"))]
pub const SETTLE_FLOOR: u32 = 6 * 3600;
#[cfg(feature = "localnet")]
pub const SETTLE_FLOOR: u32 = 300;

pub const INACTIVE: u8 = 0;
pub const ACTIVE: u8 = 1;
pub const CLOSE_ONLY: u8 = 2;
pub const SETTLED: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EErr {
    Paused,
    BadParams,
    NotTighter,
    BadState,
    NotEligible,
    OracleStale,
    MinNotional,
    Slippage,
    Expired,
    CapExceeded,
    Leverage,
    ProfitCapped,
    NotLiquidatable,
    Insufficient,
    NoAdl,
    Math,
}

impl From<MathError> for EErr {
    fn from(_: MathError) -> Self {
        EErr::Math
    }
}

pub type R<T> = core::result::Result<T, EErr>;

fn i(x: u128) -> R<i128> {
    i128::try_from(x).map_err(|_| EErr::Math)
}
fn add(a: u128, b: u128) -> R<u128> {
    a.checked_add(b).ok_or(EErr::Math)
}
fn sub(a: u128, b: u128) -> R<u128> {
    a.checked_sub(b).ok_or(EErr::Math)
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq, InitSpace)]
pub struct Cfg {
    pub fee_bps: u16,
    pub prot_share_bps: u16,
    pub liq_fee_bps: u16,
    pub w_bps: u16,
    pub cap_pool_bps: u16,
    pub cap_vault_bps: u16,
    pub lambda: u16,
    pub lmax: u8,
    pub young_lev: u8,
    pub slow_window: u32,
    pub min_age: u32,
    pub oracle_max_age: u32,
    pub settle_after: u32,
    pub fund_cap_wad: u64,
    pub min_notional: u128,
    pub activate_depth: u128,
    pub close_only_depth: u128,
    pub max_profit_x: u8,
    pub adl_bps: u16,
    pub cap_total_bps: u16,
}

impl Cfg {
    /// The frozen Elysium Stage 1 values (docs/stage1-frozen-params.md), HYPE amounts read as SOL: the parity reference
    /// for the engine tests. The Solana deployment uses a 5% pool cap (`cap_pool_bps` 500, init-deploy.mjs).
    pub fn frozen() -> Self {
        Cfg {
            fee_bps: 10,
            prot_share_bps: 3000,
            liq_fee_bps: 100,
            w_bps: 2500,
            cap_pool_bps: 2500,
            cap_vault_bps: 500,
            lambda: 5,
            lmax: 20,
            young_lev: 10,
            slow_window: 3600,
            min_age: 7200,
            oracle_max_age: 3600,
            settle_after: 86400,
            fund_cap_wad: 40_000_000_000_000_000,
            min_notional: SOL / 20,
            activate_depth: 150 * SOL,
            close_only_depth: 80 * SOL,
            max_profit_x: 9,
            adl_bps: 1000,
            cap_total_bps: 3000,
        }
    }

    /// `_setConfig` bounds.
    pub fn check(&self) -> R<()> {
        let c = self;
        if c.fee_bps > 100
            || c.prot_share_bps > 5000
            || c.liq_fee_bps > 300
            || c.w_bps > 10_000
            || c.cap_pool_bps > 5000
            || c.cap_vault_bps > 1000
            || c.cap_pool_bps == 0
            || c.cap_vault_bps == 0
            || c.lambda == 0
            || c.lmax == 0
            || c.lmax > 40
            || c.young_lev == 0
            || c.slow_window < FAST_WINDOW
            || c.max_profit_x == 0
            || c.adl_bps == 0
            || c.adl_bps > 5000
            || c.cap_total_bps == 0
            || c.cap_total_bps > 6000
            || c.fund_cap_wad > 100_000_000_000_000_000
            || c.close_only_depth >= c.activate_depth
            || c.min_notional == 0
            || c.oracle_max_age < 60
            || c.oracle_max_age > 86400
        {
            return Err(EErr::BadParams);
        }
        if c.lambda > 20
            || c.young_lev > c.lmax
            || c.slow_window > 86400
            || c.min_age < MIN_AGE_FLOOR
            || c.min_age > 30 * 86400
            || c.settle_after < SETTLE_FLOOR
            || c.settle_after > 30 * 86400
            || c.max_profit_x > 20
            || c.min_notional > 100 * SOL
            || c.close_only_depth < SOL
            || c.activate_depth > 10_000_000 * SOL
        {
            return Err(EErr::BadParams);
        }
        Ok(())
    }

    /// `tighten`: only lower caps/leverage or higher minimums; everything else unchanged.
    pub fn check_tighter(&self, o: &Cfg) -> R<()> {
        let c = self;
        if c.cap_pool_bps > o.cap_pool_bps
            || c.cap_vault_bps > o.cap_vault_bps
            || c.cap_total_bps > o.cap_total_bps
            || c.lmax > o.lmax
            || c.young_lev > o.young_lev
            || c.min_notional < o.min_notional
            || c.activate_depth < o.activate_depth
            || c.min_age < o.min_age
        {
            return Err(EErr::NotTighter);
        }
        if c.fee_bps != o.fee_bps
            || c.prot_share_bps != o.prot_share_bps
            || c.liq_fee_bps != o.liq_fee_bps
            || c.lambda != o.lambda
            || c.settle_after != o.settle_after
            || c.fund_cap_wad != o.fund_cap_wad
            || c.close_only_depth != o.close_only_depth
            || c.max_profit_x != o.max_profit_x
            || c.adl_bps != o.adl_bps
            || c.w_bps != o.w_bps
            || c.slow_window != o.slow_window
            || c.oracle_max_age != o.oracle_max_age
        {
            return Err(EErr::NotTighter);
        }
        Ok(())
    }
}

/// The shared vault's books (VaultPerp's global storage).
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Bank {
    pub vault: u128,
    pub protocol_fees: u128,
    pub total_owed: u128,
    pub total_free: u128,
    pub total_esc: u128,
    pub total_net: u128,
    pub hold_allowance: u128,
    pub total_held: u128,
    pub live_markets: u64,
    pub held_until: u64,
    /// bumped whenever the live-market set changes (activate / settle) and on every ADL: a multi-transaction ADL scan
    /// must see it unchanged, so no market can join or leave, and no ADL can happen, between its chunks unnoticed
    pub live_epoch: u64,
}

impl Bank {
    pub fn new() -> Self {
        Bank { held_until: NEVER, ..Default::default() }
    }
    /// every lamport the books say the program holds (conservation: bank balance == this + rent + donations).
    /// `total_owed` and `total_held` are claims on future vault money, not money held.
    pub fn money(&self) -> u128 {
        self.vault + self.protocol_fees + self.total_free + self.total_esc
    }
}

/// One wallet's balances (VaultPerp `free` / `owed`).
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Bal {
    pub free: u128,
    pub owed: u128,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Pos {
    pub tok: u128,
    pub entry_n: u128,
    pub esc: u128,
    pub idx: i128,
    pub debt: u128,
    pub col: u128,
    pub mm_bps: u16,
    pub open: bool,
}

/// A wallet's two positions in one market, plus its held-back winnings there.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Acct {
    pub pos: [Pos; 2],
    pub held: u128,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Mkt {
    pub state: u8,
    pub activated_at: u64,
    pub close_only_at: u64,
    pub last_fund_ts: u64,
    pub q_ref_ts: u64,
    pub q_ref: u128,
    pub long_tok: u128,
    pub short_tok: u128,
    pub oi_l: u128,
    pub oi_s: u128,
    pub idx_l: i128,
    pub idx_s: i128,
    pub open_count: u64,
    pub bud: i128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Px {
    pub spot: u128,
    pub fast: u128,
    pub slow: u128,
}

/// What the oracle gives the engine (the EVM hook's TWAP/depth views).
pub trait Feed {
    /// live spot, 60 s TWAP, slow TWAP (longest available window up to `slow_window`, halving)
    fn prices(&self, slow_window: u32) -> R<Px>;
    /// average price over the last `dt` seconds (funding), longest available if shorter
    fn period_price(&self, dt: u64, slow_window: u32) -> R<u128>;
    /// 60 s TWAP price (ADL valuation)
    fn fast(&self) -> R<u128>;
    /// pool depth (effective SOL reserve) on the 60 s average
    fn depth(&self) -> R<u128>;
    /// the larger of the 60 s and the 1 h depth average (close-only when both are thin)
    fn close_only_depth(&self) -> R<u128>;
}

/// Result of a close / liquidation / ADL / settlement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Closed {
    pub price: u128,
    pub pnl: i128,
    pub payout: u128,
    pub keeper_cut: u128,
    pub bad: u128,
    pub held: u128,
}

struct Cl {
    price: u128,
    entry_part: u128,
    esc_part: u128,
    pnl: i128,
    payout: u128,
    fees_paid: u128,
    debt_part: u128,
    col_part: u128,
    liq_fee: u128,
    bad: u128,
}

// ------------------------------------------------------------------ helpers

pub fn net_abs(m: &Mkt) -> u128 {
    m.oi_l.abs_diff(m.oi_s)
}

fn sync_net(b: &mut Bank, m: &Mkt, before: u128) -> R<()> {
    b.total_net = add(sub(b.total_net, before)?, net_abs(m))?;
    Ok(())
}

fn free_vault(b: &Bank) -> u128 {
    b.vault.saturating_sub(b.total_owed)
}

pub fn total_cap(b: &Bank, c: &Cfg) -> R<u128> {
    Ok(mul_div_floor(free_vault(b), c.cap_total_bps as u128, BPS)?)
}

pub fn net_cap(b: &Bank, c: &Cfg, m: &Mkt) -> R<u128> {
    let from_pool = mul_div_floor(m.q_ref, c.cap_pool_bps as u128, BPS)?;
    let from_vault = mul_div_floor(free_vault(b), c.cap_vault_bps as u128, BPS)?;
    Ok(from_pool.min(from_vault))
}

pub fn skew(m: &Mkt, fast: u128) -> R<i128> {
    Ok(i(mul_div_floor(m.long_tok, fast, WAD)?)? - i(mul_div_floor(m.short_tok, fast, WAD)?)?)
}

fn depth_d(c: &Cfg, m: &Mkt) -> R<u128> {
    (c.lambda as u128).checked_mul(m.q_ref).ok_or(EErr::Math)
}

fn bud(m: &mut Mkt, d: i128) -> R<()> {
    m.bud = m.bud.checked_add(d).ok_or(EErr::Math)?;
    Ok(())
}

fn room(b: &Bank, m: &Mkt) -> u128 {
    let r = m.bud.saturating_add(b.hold_allowance as i128);
    if r > 0 {
        r as u128
    } else {
        0
    }
}

/// Open trader PnL in a market at `px` (> 0: traders up, vault down).
pub fn open_trader_pnl(m: &Mkt, px: u128) -> R<i128> {
    let longs = i(mul_div_floor(m.long_tok, px, WAD)?)? - i(m.oi_l)?;
    let shorts = i(m.oi_s)? - i(mul_div_ceil(m.short_tok, px, WAD)?)?;
    Ok(longs + shorts)
}

/// how far (bps) live spot may sit against an ADL'd winner, relative to the 60 s price
pub const ADL_SPOT_TOL_BPS: u128 = 200;

fn forced(feed: &dyn Feed, c: &Cfg) -> R<Px> {
    let mut px = feed.prices(c.slow_window)?;
    px.spot = px.fast;
    Ok(px)
}

fn take_fee(b: &mut Bank, c: &Cfg, fee: u128) -> R<u128> {
    let prot = mul_div_floor(fee, c.prot_share_bps as u128, BPS)?;
    b.protocol_fees = add(b.protocol_fees, prot)?;
    let to_vault = sub(fee, prot)?;
    b.vault = add(b.vault, to_vault)?;
    Ok(to_vault)
}

fn fund_step(c: &Cfg, m: &Mkt, feed: &dyn Feed, now: u64) -> R<(i128, i128)> {
    let dt = now.saturating_sub(m.last_fund_ts);
    if dt == 0 {
        return Ok((0, 0));
    }
    let avg = feed.period_price(dt, c.slow_window)?;
    let r = vm::funding_rate(skew(m, avg)?, depth_d(c, m)?, c.fund_cap_wad as u128)?;
    Ok(vm::funding_index_step(r, dt, avg)?)
}

/// accrue funding on the imbalance and update the depth reference
pub fn touch(c: &Cfg, m: &mut Mkt, feed: &dyn Feed, now: u64) -> R<()> {
    let depth = feed.depth()?;
    if now > m.last_fund_ts {
        let (dl, ds) = fund_step(c, m, feed, now)?;
        m.idx_l = m.idx_l.checked_add(dl).ok_or(EErr::Math)?;
        m.idx_s = m.idx_s.checked_add(ds).ok_or(EErr::Math)?;
        m.last_fund_ts = now;
    }
    m.q_ref = q_ref_update(m.q_ref, depth, now.saturating_sub(m.q_ref_ts), 2000)?;
    m.q_ref_ts = now;
    Ok(())
}

fn exit_terms(c: &Cfg, m: &Mkt, p: &Pos, side: u8, px: &Px, d: u128) -> R<(i128, u128, u128)> {
    let notional = mul_div_ceil(p.tok, px.fast, WAD)?;
    let price = vm::exec_price(px.spot, px.fast, px.slow, c.w_bps as u128, side == SHORT, skew(m, px.fast)?, notional, d)?;
    let mut pnl = vm::pnl(side == LONG, p.tok, p.entry_n, price)?;
    let max_win = i(p.col.checked_mul(c.max_profit_x as u128).ok_or(EErr::Math)?)?;
    if pnl > max_win {
        pnl = max_win;
    }
    let close_fee = vm::fee(mul_div_ceil(p.tok, price, WAD)?, c.fee_bps as u128)?;
    Ok((pnl, close_fee, notional))
}

/// funding since the snapshot moves between the position's collateral and the vault
fn realize_funding(b: &mut Bank, m: &mut Mkt, a: &mut Acct, side: u8) -> R<()> {
    let idx_now = if side == LONG { m.idx_l } else { m.idx_s };
    let p = &mut a.pos[side as usize];
    let f = vm::position_funding(p.tok, idx_now, p.idx)?;
    p.idx = idx_now;
    if f > 0 {
        let f = f as u128;
        let take = f.min(p.esc);
        p.esc -= take;
        b.total_esc = sub(b.total_esc, take)?;
        b.vault = add(b.vault, take)?;
        bud(m, i(take)?)?;
        p.debt = add(p.debt, f - take)?;
    } else if f < 0 {
        let mut due = f.unsigned_abs();
        let d = due.min(p.debt);
        p.debt -= d;
        due -= d;
        let r = room(b, m);
        let lim = b.vault.min(r);
        let pay = due.min(lim);
        b.vault -= pay;
        bud(m, -i(pay)?)?;
        p.esc = add(p.esc, pay)?;
        b.total_esc = add(b.total_esc, pay)?;
        if due > pay {
            a.held = add(a.held, due - pay)?;
            b.total_held = add(b.total_held, due - pay)?;
        }
    }
    Ok(())
}

fn check_cap(b: &Bank, c: &Cfg, m: &Mkt, side: u8, n: u128, cap: u128) -> R<()> {
    let net0 = i(m.oi_l)? - i(m.oi_s)?;
    let net1 = if side == LONG { net0 + i(n)? } else { net0 - i(n)? };
    if net1.unsigned_abs() > net0.unsigned_abs() {
        if net1.unsigned_abs() > cap {
            return Err(EErr::CapExceeded);
        }
        if add(sub(b.total_net, net0.unsigned_abs())?, net1.unsigned_abs())? > total_cap(b, c)? {
            return Err(EErr::CapExceeded);
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ money in / out

pub fn deposit(b: &mut Bank, u: &mut Bal, amt: u128) -> R<()> {
    u.free = add(u.free, amt)?;
    b.total_free = add(b.total_free, amt)?;
    Ok(())
}

pub fn withdraw(b: &mut Bank, u: &mut Bal, amt: u128) -> R<()> {
    if amt > u.free {
        return Err(EErr::Insufficient);
    }
    u.free -= amt;
    b.total_free = sub(b.total_free, amt)?;
    Ok(())
}

pub fn fund_vault(b: &mut Bank, amt: u128) -> R<()> {
    b.vault = add(b.vault, amt)?;
    Ok(())
}

/// Money a coin brings in from outside the trading books (e.g. its share of pump creator fees) counts toward its
/// budget like the EVM hook's spot-fee share did.
pub fn fund_market(b: &mut Bank, m: &mut Mkt, amt: u128) -> R<()> {
    b.vault = add(b.vault, amt)?;
    bud(m, i(amt)?)
}

pub fn claim_owed(b: &mut Bank, u: &mut Bal) -> R<u128> {
    let amt = u.owed.min(b.vault);
    u.owed -= amt;
    b.total_owed = sub(b.total_owed, amt)?;
    b.vault -= amt;
    u.free = add(u.free, amt)?;
    b.total_free = add(b.total_free, amt)?;
    Ok(amt)
}

pub fn claim_held(b: &mut Bank, m: &mut Mkt, a: &mut Acct, u: &mut Bal, now: u64) -> R<u128> {
    if now >= b.held_until {
        return Err(EErr::BadState);
    }
    let amt = a.held.min(room(b, m)).min(b.vault);
    a.held -= amt;
    b.total_held = sub(b.total_held, amt)?;
    b.vault -= amt;
    bud(m, -i(amt)?)?;
    u.free = add(u.free, amt)?;
    b.total_free = add(b.total_free, amt)?;
    Ok(amt)
}

pub fn set_hold_allowance(b: &mut Bank, a: u128, by_owner: bool) -> R<()> {
    if a > 50 * SOL || (!by_owner && a > b.hold_allowance) {
        return Err(EErr::NotTighter);
    }
    b.hold_allowance = a;
    Ok(())
}

/// Owner: the protocol's fee share; with `shut_down` also the vault beyond what's owed (and held, for 90 days).
pub fn withdraw_protocol_fees(b: &mut Bank, shut_down: bool, now: u64) -> R<u128> {
    let mut a = b.protocol_fees;
    b.protocol_fees = 0;
    if shut_down {
        if b.live_markets != 0 {
            return Err(EErr::BadState);
        }
        if b.held_until == NEVER {
            b.held_until = now.checked_add(90 * 86400).ok_or(EErr::Math)?;
        }
        let keep = add(b.total_owed, if now < b.held_until { b.total_held } else { 0 })?;
        if b.vault > keep {
            a = add(a, b.vault - keep)?;
            b.vault = keep;
        }
    }
    Ok(a)
}

// ------------------------------------------------------------------ lifecycle

/// `launched_at` + `min_age` (the first coin may carry its own minimum age) and the depth on the 60 s average.
pub fn activate(b: &mut Bank, c: &Cfg, m: &mut Mkt, feed: &dyn Feed, now: u64, launched_at: u64, min_age: u32, paused: bool) -> R<u128> {
    if m.state != INACTIVE || paused || b.held_until != NEVER {
        return Err(EErr::BadState);
    }
    if now < launched_at.saturating_add(min_age as u64) {
        return Err(EErr::NotEligible);
    }
    feed.prices(c.slow_window)?;
    let depth = feed.depth()?;
    if depth < c.activate_depth {
        return Err(EErr::NotEligible);
    }
    m.state = ACTIVE;
    b.live_markets += 1;
    b.live_epoch += 1;
    m.activated_at = now;
    m.last_fund_ts = now;
    m.q_ref = depth;
    m.q_ref_ts = now;
    Ok(depth)
}

pub fn close_only(m: &mut Mkt, now: u64) -> R<()> {
    if m.state != ACTIVE {
        return Err(EErr::BadState);
    }
    m.state = CLOSE_ONLY;
    m.close_only_at = now;
    Ok(())
}

/// Anyone, once the pool is too thin on BOTH the 60 s and the 1 h average.
pub fn trigger_close_only(c: &Cfg, m: &mut Mkt, feed: &dyn Feed, now: u64) -> R<()> {
    if feed.close_only_depth()? >= c.close_only_depth {
        return Err(EErr::NotEligible);
    }
    close_only(m, now)
}

fn settle_ready(c: &Cfg, m: &Mkt, now: u64) -> R<()> {
    if m.state != CLOSE_ONLY || now < m.close_only_at.saturating_add(c.settle_after as u64) {
        return Err(EErr::BadState);
    }
    Ok(())
}

/// After `settle_after` of close-only: close one side of one wallet at the current (forced) price. The program calls
/// it per position account; when the last one is gone the market is Settled.
pub fn settle_one(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, side: u8, feed: &dyn Feed, now: u64) -> R<Closed> {
    settle_ready(c, m, now)?;
    if side > SHORT || a.pos[side as usize].tok == 0 {
        return Err(EErr::BadParams);
    }
    touch(c, m, feed, now)?;
    let px = forced(feed, c)?;
    let tok = a.pos[side as usize].tok;
    let out = close_inner(b, c, m, a, u, side, tok, &px, false)?;
    finish_if_empty(b, m);
    Ok(out)
}

/// A settling market with no positions left becomes Settled (also callable on its own).
pub fn finish_settlement(b: &mut Bank, c: &Cfg, m: &mut Mkt, now: u64) -> R<()> {
    settle_ready(c, m, now)?;
    if m.open_count != 0 {
        return Err(EErr::BadState);
    }
    finish_if_empty(b, m);
    Ok(())
}

fn finish_if_empty(b: &mut Bank, m: &mut Mkt) {
    if m.open_count == 0 && m.state == CLOSE_ONLY {
        m.state = SETTLED;
        b.live_markets -= 1;
        b.live_epoch += 1;
    }
}

// ------------------------------------------------------------------ trading

#[allow(clippy::too_many_arguments)]
pub fn open(
    b: &mut Bank,
    c: &Cfg,
    m: &mut Mkt,
    a: &mut Acct,
    u: &mut Bal,
    feed: &dyn Feed,
    now: u64,
    paused: bool,
    side: u8,
    n: u128,
    collateral: u128,
    limit_px: u128,
    deadline: u64,
) -> R<(u128, u128)> {
    if paused {
        return Err(EErr::Paused);
    }
    if now > deadline {
        return Err(EErr::Expired);
    }
    if side > SHORT {
        return Err(EErr::BadParams);
    }
    if m.state != ACTIVE {
        return Err(EErr::BadState);
    }
    if n < c.min_notional {
        return Err(EErr::MinNotional);
    }
    if collateral > u.free {
        return Err(EErr::Insufficient);
    }
    touch(c, m, feed, now)?;
    let px = feed.prices(c.slow_window)?;
    let cap = net_cap(b, c, m)?;
    check_cap(b, c, m, side, n, cap)?;
    let nb = net_abs(m);
    let (price, tok) = open_fill(b, c, m, a, u, side, n, collateral, limit_px, &px)?;
    sync_net(b, m, nb)?;
    check_health(c, m, &mut a.pos[side as usize], side, cap, &px, now)?;
    Ok((price, tok))
}

#[allow(clippy::too_many_arguments)]
fn open_fill(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, side: u8, n: u128, collateral: u128, limit_px: u128, px: &Px) -> R<(u128, u128)> {
    let d = depth_d(c, m)?;
    let price = vm::exec_price(px.spot, px.fast, px.slow, c.w_bps as u128, side == LONG, skew(m, px.fast)?, n, d)?;
    if if side == LONG { price > limit_px } else { price < limit_px } {
        return Err(EErr::Slippage);
    }
    let tok = if side == LONG { mul_div_floor(n, WAD, price)? } else { mul_div_ceil(n, WAD, price)? };
    let fee = vm::fee(n, c.fee_bps as u128)?;
    if fee >= collateral {
        return Err(EErr::Insufficient);
    }
    u.free -= collateral;
    b.total_free = sub(b.total_free, collateral)?;
    let tv = take_fee(b, c, fee)?;
    bud(m, i(tv)?)?;
    if a.pos[side as usize].tok > 0 {
        // a position past its profit cap can't be topped up (measured at the live and the 60 s price)
        let p = a.pos[side as usize];
        let (pnl_now, _, _) = exit_terms(c, m, &p, side, px, d)?;
        let fpx = Px { spot: px.fast, ..*px };
        let (pnl_f, _, _) = exit_terms(c, m, &p, side, &fpx, d)?;
        if pnl_f.max(pnl_now) >= i(p.col.checked_mul(c.max_profit_x as u128).ok_or(EErr::Math)?)? {
            return Err(EErr::ProfitCapped);
        }
        realize_funding(b, m, a, side)?;
    } else {
        m.open_count += 1;
        let p = &mut a.pos[side as usize];
        p.open = true;
        p.idx = if side == LONG { m.idx_l } else { m.idx_s };
    }
    let p = &mut a.pos[side as usize];
    let net_col = collateral - fee;
    p.tok = add(p.tok, tok)?;
    p.entry_n = add(p.entry_n, n)?;
    p.esc = add(p.esc, net_col)?;
    // the profit-cap base grows by at most the notional added
    p.col = add(p.col, net_col.min(n))?;
    b.total_esc = add(b.total_esc, net_col)?;
    if side == LONG {
        m.long_tok = add(m.long_tok, tok)?;
        m.oi_l = add(m.oi_l, n)?;
    } else {
        m.short_tok = add(m.short_tok, tok)?;
        m.oi_s = add(m.oi_s, n)?;
    }
    Ok((price, tok))
}

/// leverage tier on the whole position, and not liquidatable straight away (1.2x maintenance)
fn check_health(c: &Cfg, m: &Mkt, p: &mut Pos, side: u8, cap: u128, px: &Px, now: u64) -> R<()> {
    let lev = vm::tier_lev(p.entry_n, cap, now.saturating_sub(m.activated_at), c.lmax as u128, c.young_lev as u128);
    if p.entry_n > p.esc.checked_mul(lev).ok_or(EErr::Math)? {
        return Err(EErr::Leverage);
    }
    p.mm_bps = (BPS / (2 * lev)) as u16;
    let (pnl, close_fee, notional) = exit_terms(c, m, p, side, px, depth_d(c, m)?)?;
    if vm::liquidatable(p.esc, pnl, i(p.debt)?, close_fee, p.mm_bps as u128 * 12 / 10, notional)? {
        return Err(EErr::Leverage);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn close(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, feed: &dyn Feed, now: u64, side: u8, tok: u128, limit_px: u128, deadline: u64) -> R<Closed> {
    if now > deadline {
        return Err(EErr::Expired);
    }
    if m.state != ACTIVE && m.state != CLOSE_ONLY {
        return Err(EErr::BadState);
    }
    if side > SHORT || tok == 0 || tok > a.pos[side as usize].tok {
        return Err(EErr::BadParams);
    }
    touch(c, m, feed, now)?;
    let px = feed.prices(c.slow_window)?;
    let out = close_inner(b, c, m, a, u, side, tok, &px, false)?;
    if if side == LONG { out.price < limit_px } else { out.price > limit_px } {
        return Err(EErr::Slippage);
    }
    Ok(out)
}

/// Anyone: liquidate a position whose exit equity is below maintenance. The keeper's cut is in the result.
#[allow(clippy::too_many_arguments)]
pub fn liquidate(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, feed: &dyn Feed, now: u64, side: u8) -> R<Closed> {
    if m.state != ACTIVE && m.state != CLOSE_ONLY {
        return Err(EErr::BadState);
    }
    if side > SHORT || a.pos[side as usize].tok == 0 {
        return Err(EErr::NotLiquidatable);
    }
    touch(c, m, feed, now)?;
    let px = forced(feed, c)?;
    realize_funding(b, m, a, side)?;
    let p = a.pos[side as usize];
    let (pnl, close_fee, notional) = exit_terms(c, m, &p, side, &px, depth_d(c, m)?)?;
    if !vm::liquidatable(p.esc, pnl, i(p.debt)?, close_fee, p.mm_bps as u128, notional)? {
        return Err(EErr::NotLiquidatable);
    }
    close_inner(b, c, m, a, u, side, p.tok, &px, true)
}

/// Read-only: would `liquidate` succeed now (funding accrued since the last touch included)?
pub fn is_liquidatable(c: &Cfg, m: &Mkt, a: &Acct, side: u8, feed: &dyn Feed, now: u64) -> R<bool> {
    let p = &a.pos[side as usize];
    if p.tok == 0 {
        return Ok(false);
    }
    let px = forced(feed, c)?;
    let (dl, ds) = fund_step(c, m, feed, now)?;
    let idx = if side == LONG { m.idx_l + dl } else { m.idx_s + ds };
    let f = vm::position_funding(p.tok, idx, p.idx)? + i(p.debt)?;
    let (pnl, close_fee, notional) = exit_terms(c, m, p, side, &px, depth_d(c, m)?)?;
    Ok(vm::liquidatable(p.esc, pnl, f, close_fee, p.mm_bps as u128, notional)?)
}

/// Anyone: once a market's open trader profit exceeds `adl_bps` of the vault, close a winning position on the winning
/// side at the forced price (spot replaced by the 60 s price), paid in full. Refused while live spot is more than
/// ADL_SPOT_TOL_BPS against the winner.
#[allow(clippy::too_many_arguments)]
pub fn adl(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, feed: &dyn Feed, now: u64, side: u8) -> R<Closed> {
    if m.state != ACTIVE && m.state != CLOSE_ONLY {
        return Err(EErr::BadState);
    }
    if side > SHORT || a.pos[side as usize].tok == 0 {
        return Err(EErr::NoAdl);
    }
    touch(c, m, feed, now)?;
    // trigger on the 60 s price; `deleverage` checks spot against it and pays at the forced price
    let px = feed.prices(c.slow_window)?;
    let open_ = open_trader_pnl(m, px.fast)?;
    if open_ <= 0 || open_ as u128 <= mul_div_floor(b.vault, c.adl_bps as u128, BPS)? {
        return Err(EErr::NoAdl);
    }
    deleverage(b, c, m, a, u, side, &px)
}

/// The global trigger (several coins together over 2 x `adl_bps`): the program sums `open_trader_pnl` over every
/// live market at its 60 s price and passes the total here.
#[allow(clippy::too_many_arguments)]
pub fn adl_global(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, feed: &dyn Feed, now: u64, side: u8, total: i128) -> R<Closed> {
    if total <= 0 || total as u128 <= mul_div_floor(b.vault, c.adl_bps as u128 * 2, BPS)? {
        return Err(EErr::NoAdl);
    }
    if m.state != ACTIVE && m.state != CLOSE_ONLY {
        return Err(EErr::BadParams);
    }
    if side > SHORT || a.pos[side as usize].tok == 0 {
        return Err(EErr::NoAdl);
    }
    touch(c, m, feed, now)?;
    // as in `adl`: trigger on the 60 s price; `deleverage` checks spot against it
    let px = feed.prices(c.slow_window)?;
    if open_trader_pnl(m, px.fast)? <= 0 {
        return Err(EErr::NoAdl);
    }
    deleverage(b, c, m, a, u, side, &px)
}

#[allow(clippy::too_many_arguments)]
fn deleverage(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, side: u8, px: &Px) -> R<Closed> {
    // Refused while live spot is more than ADL_SPOT_TOL_BPS against the winner relative to the 60 s price (long: spot
    // below fast; short: above). Paid at the forced price (spot replaced by fast), so (Neon reviews Dec 10 2026):
    // - a one-bundle spot push can't cut an honest winner's payout (the payout ignores live spot), and a push past the
    //   band only refuses that one ADL;
    // - after a real crash a trader can't ADL themselves at the lagging 60 s price (refused past the band; inside it the
    //   gain over a normal close is under ADL_SPOT_TOL_BPS);
    // - holding spot below fast to stall ADL while the slow average catches up needs a fall of ~4%/min, which costs the
    //   winner more than the wait gains.
    let band = if side == LONG {
        mul_div_floor(px.fast, BPS - ADL_SPOT_TOL_BPS, BPS)?
    } else {
        mul_div_ceil(px.fast, BPS + ADL_SPOT_TOL_BPS, BPS)?
    };
    let adverse = if side == LONG { px.spot < band } else { px.spot > band };
    if adverse {
        return Err(EErr::NoAdl);
    }
    let px = &Px { spot: px.fast, ..*px };
    let side_wins = if side == LONG {
        mul_div_floor(m.long_tok, px.fast, WAD)? > m.oi_l
    } else {
        mul_div_ceil(m.short_tok, px.fast, WAD)? < m.oi_s
    };
    if !side_wins {
        return Err(EErr::NoAdl);
    }
    let p = a.pos[side as usize];
    let (pnl, _, _) = exit_terms(c, m, &p, side, px, depth_d(c, m)?)?;
    if pnl <= 0 {
        return Err(EErr::NoAdl);
    }
    close_inner(b, c, m, a, u, side, p.tok, px, false)
}

// ------------------------------------------------------------------ close internals

#[allow(clippy::too_many_arguments)]
fn close_inner(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, side: u8, tok: u128, px: &Px, liq: bool) -> R<Closed> {
    realize_funding(b, m, a, side)?;
    let x = close_terms(c, m, &a.pos[side as usize], side, tok, px, liq)?;
    let nb = net_abs(m);
    {
        let p = &mut a.pos[side as usize];
        p.tok = sub(p.tok, tok)?;
        p.entry_n = sub(p.entry_n, x.entry_part)?;
        p.esc = sub(p.esc, x.esc_part)?;
        p.debt = sub(p.debt, x.debt_part)?;
        p.col = sub(p.col, x.col_part)?;
    }
    b.total_esc = sub(b.total_esc, x.esc_part)?;
    if side == LONG {
        m.long_tok = sub(m.long_tok, tok)?;
        m.oi_l = sub(m.oi_l, x.entry_part)?;
    } else {
        m.short_tok = sub(m.short_tok, tok)?;
        m.oi_s = sub(m.oi_s, x.entry_part)?;
    }
    sync_net(b, m, nb)?;
    let p = &mut a.pos[side as usize];
    if p.tok == 0 {
        p.entry_n = 0;
        p.debt = 0;
        p.col = 0;
        if p.open {
            p.open = false;
            m.open_count -= 1;
        }
    }
    pay_out(b, c, m, a, u, x)
}

fn close_terms(c: &Cfg, m: &Mkt, p: &Pos, side: u8, tok: u128, px: &Px, liq: bool) -> R<Cl> {
    let kn = mul_div_floor(tok, px.fast, WAD)?;
    let price = vm::exec_price(px.spot, px.fast, px.slow, c.w_bps as u128, side == SHORT, skew(m, px.fast)?, kn, depth_d(c, m)?)?;
    let long = side == LONG;
    let (entry_part, esc_part, debt_part, col_part) = if tok == p.tok {
        (p.entry_n, p.esc, p.debt, p.col)
    } else {
        (
            if long { mul_div_ceil(p.entry_n, tok, p.tok)? } else { mul_div_floor(p.entry_n, tok, p.tok)? },
            mul_div_floor(p.esc, tok, p.tok)?,
            mul_div_ceil(p.debt, tok, p.tok)?,
            mul_div_floor(p.col, tok, p.tok)?,
        )
    };
    let mut pnl = vm::pnl(long, tok, entry_part, price)?;
    let max_win = i(col_part.checked_mul(c.max_profit_x as u128).ok_or(EErr::Math)?)?;
    if pnl > max_win {
        pnl = max_win;
    }
    let close_fee = vm::fee(mul_div_ceil(tok, price, WAD)?, c.fee_bps as u128)?;
    // on the smaller of the live and the entry notional (a pumped short can't mint a keeper fee above its collateral)
    let ln = mul_div_ceil(tok, px.fast, WAD)?;
    let liq_fee = if liq { vm::fee(ln.min(entry_part), c.liq_fee_bps as u128)? } else { 0 };
    let (payout, fees_paid, _liq_paid, bad) = vm::settle(esc_part, pnl, i(debt_part)?, close_fee, liq_fee)?;
    Ok(Cl { price, entry_part, esc_part, pnl, payout, fees_paid, debt_part, col_part, liq_fee, bad })
}

/// the vault receives the closed collateral and pays the payout, the protocol's fee share and the keeper's half
fn pay_out(b: &mut Bank, c: &Cfg, m: &mut Mkt, a: &mut Acct, u: &mut Bal, mut x: Cl) -> R<Closed> {
    let mut prot = mul_div_floor(x.fees_paid, c.prot_share_bps as u128, BPS)?;
    let mut keeper_cut = x.liq_fee / 2;
    let mut outflow = x.payout + prot + keeper_cut;
    let mut held = 0;
    if outflow > x.esc_part {
        let r = room(b, m);
        let draw = outflow - x.esc_part;
        if draw > r {
            let mut e = draw - r;
            let h = e.min(x.payout);
            x.payout -= h;
            a.held = add(a.held, h)?;
            b.total_held = add(b.total_held, h)?;
            held = h;
            e -= h;
            keeper_cut -= e.min(keeper_cut);
            outflow = x.payout + prot + keeper_cut;
        }
    }
    bud(m, i(x.esc_part)? - i(outflow)?)?;
    if x.esc_part >= outflow {
        b.vault = add(b.vault, x.esc_part - outflow)?;
    } else if outflow - x.esc_part <= b.vault {
        b.vault -= outflow - x.esc_part;
    } else {
        // vault empty: protocol and keeper cuts give way first, then the winner's remainder becomes `owed`
        let mut shortfall = outflow - x.esc_part - b.vault;
        b.vault = 0;
        let s = shortfall.min(prot);
        prot -= s;
        shortfall -= s;
        let s = shortfall.min(keeper_cut);
        keeper_cut -= s;
        shortfall -= s;
        x.payout = sub(x.payout, shortfall)?;
        u.owed = add(u.owed, shortfall)?;
        b.total_owed = add(b.total_owed, shortfall)?;
    }
    b.protocol_fees = add(b.protocol_fees, prot)?;
    u.free = add(u.free, x.payout)?;
    b.total_free = add(b.total_free, x.payout)?;
    // the caller credits keeper_cut to the keeper's balance; the books count it as free already
    b.total_free = add(b.total_free, keeper_cut)?;
    Ok(Closed { price: x.price, pnl: x.pnl, payout: x.payout, keeper_cut, bad: x.bad, held })
}
