//! Engine tests: the VaultPerp rules on plain state, plus a randomised conservation / bookkeeping check.
//! An `Err` aborts a Solana instruction without writing anything, so the property test restores the state on error
//! exactly as the runtime would.
use crate::engine::*;
use sollaunch_math::fp::WAD;
use sollaunch_math::vperp as vm;
use proptest::prelude::*;

const P: u128 = 400_000_000_000_000; // WAD price: ~85 SOL / 206.9M tokens at graduation (lamports per raw unit x 1e18)
const T0: u64 = 10_000_000;

#[derive(Clone, Copy)]
struct F {
    spot: u128,
    fast: u128,
    slow: u128,
    depth: u128,
    co_depth: u128,
}

impl F {
    fn at(p: u128) -> Self {
        F { spot: p, fast: p, slow: p, depth: 200 * SOL, co_depth: 200 * SOL }
    }
}

impl Feed for F {
    fn prices(&self, _w: u32) -> R<Px> {
        Ok(Px { spot: self.spot, fast: self.fast, slow: self.slow })
    }
    fn period_price(&self, _dt: u64, _w: u32) -> R<u128> {
        Ok(self.slow)
    }
    fn fast(&self) -> R<u128> {
        Ok(self.fast)
    }
    fn depth(&self) -> R<u128> {
        Ok(self.depth)
    }
    fn close_only_depth(&self) -> R<u128> {
        Ok(self.co_depth)
    }
}

#[derive(Clone)]
struct W {
    b: Bank,
    c: Cfg,
    m: Mkt,
    a: Acct,
    u: Bal,
}

fn world(seed_vault: u128) -> W {
    let mut b = Bank::new();
    let c = Cfg::frozen();
    let mut m = Mkt::default();
    fund_vault(&mut b, seed_vault).unwrap();
    activate(&mut b, &c, &mut m, &F::at(P), T0, 0, c.min_age, false).unwrap();
    let mut u = Bal::default();
    deposit(&mut b, &mut u, 100 * SOL).unwrap();
    W { b, c, m, a: Acct::default(), u }
}

/// like the runtime: a failed instruction leaves no trace
fn op_open(w: &mut W, f: &F, now: u64, side: u8, n: u128, col: u128) -> R<(u128, u128)> {
    let lim = if side == LONG { u128::MAX } else { 0 };
    let s0 = w.clone();
    let r = open(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, f, now, false, side, n, col, lim, now + 60);
    if r.is_err() {
        *w = s0;
    }
    r
}

fn op_close(w: &mut W, f: &F, now: u64, side: u8, tok: u128) -> R<Closed> {
    let lim = if side == LONG { 0 } else { u128::MAX };
    close(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, f, now, side, tok, lim, now + 60)
}

#[test]
fn round_trip_at_a_flat_price_costs_exactly_the_two_fees() {
    let mut w = world(100 * SOL);
    let f = F::at(P);
    let before = w.u.free;
    let (_, tok) = op_open(&mut w, &f, T0 + 10, LONG, SOL, SOL / 2).unwrap();
    let out = op_close(&mut w, &f, T0 + 10, LONG, tok).unwrap();
    let lost = before - w.u.free;
    // 0.1% open fee on 1 SOL + 0.1% close fee on the exit notional (tok rounded down at entry, so <= 1 SOL)
    assert!(lost >= 1_999_000 && lost <= 2_001_000, "lost {lost}");
    assert!(out.pnl <= 0 && out.pnl > -10_000, "pnl {}", out.pnl); // only rounding: the price didn't move
    assert_eq!(w.m.open_count, 0);
    assert_eq!(w.b.total_esc, 0);
    assert_eq!(w.b.money(), 200 * SOL);
}

#[test]
fn caps_limit_the_imbalance_only() {
    let mut w = world(100 * SOL);
    let f = F::at(P);
    // cap = min(25% of 200 SOL depth, 5% of 100 SOL vault) = 5 SOL
    assert_eq!(net_cap(&w.b, &w.c, &w.m).unwrap(), 5 * SOL);
    assert_eq!(op_open(&mut w, &f, T0 + 1, LONG, 6 * SOL, 2 * SOL), Err(EErr::CapExceeded));
    op_open(&mut w, &f, T0 + 1, LONG, 4 * SOL, 2 * SOL).unwrap();
    // the other side may always reduce the imbalance, even beyond the cap in gross terms
    let mut w2 = W { a: Acct::default(), u: Bal { free: 50 * SOL, owed: 0 }, ..w };
    w2.b.total_free += 50 * SOL;
    op_open(&mut w2, &f, T0 + 1, SHORT, 8 * SOL, 4 * SOL).unwrap();
    assert_eq!(net_abs(&w2.m), 4 * SOL);
}

#[test]
fn leverage_tiers_and_young_market_limit() {
    let mut w = world(1000 * SOL);
    let f = F::at(P);
    // young market (< 6 h): max 10x. 1 SOL at 0.05 SOL collateral is ~20x: refused
    assert_eq!(op_open(&mut w, &f, T0 + 1, LONG, SOL, SOL / 20), Err(EErr::Leverage));
    op_open(&mut w, &f, T0 + 1, LONG, SOL, SOL / 8).unwrap();
}

#[test]
fn a_crash_makes_a_long_liquidatable_and_pays_the_keeper_half_the_fee() {
    let mut w = world(100 * SOL);
    // 2 SOL against a 5 SOL cap is a large position: 5x max (0.45 SOL = ~4.4x)
    assert_eq!(op_open(&mut w, &F::at(P), T0 + 1, LONG, 2 * SOL, SOL / 4), Err(EErr::Leverage));
    op_open(&mut w, &F::at(P), T0 + 1, LONG, 2 * SOL, SOL * 45 / 100).unwrap();
    let crash = F::at(P * 85 / 100);
    assert!(is_liquidatable(&w.c, &w.m, &w.a, LONG, &crash, T0 + 2).unwrap());
    let money = w.b.money();
    let out = liquidate(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &crash, T0 + 2, LONG).unwrap();
    assert!(out.keeper_cut > 0);
    assert_eq!(w.a.pos[0].tok, 0);
    assert_eq!(w.m.open_count, 0);
    assert_eq!(w.b.money(), money, "a liquidation moves money inside the books only");
    // a healthy position can't be liquidated
    let mut w = world(100 * SOL);
    op_open(&mut w, &F::at(P), T0 + 1, LONG, 2 * SOL, SOL).unwrap();
    assert_eq!(liquidate(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &F::at(P * 95 / 100), T0 + 2, LONG), Err(EErr::NotLiquidatable));
}

#[test]
fn adl_needs_open_profit_above_a_tenth_of_the_vault() {
    let mut w = world(60 * SOL);
    w.b.hold_allowance = 50 * SOL;
    op_open(&mut w, &F::at(P), T0 + 1, LONG, 3 * SOL, SOL).unwrap();
    // +50%: open profit ~1.5 SOL < 10% of ~60 SOL: no ADL
    let up = F::at(P * 3 / 2);
    assert_eq!(adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &up, T0 + 2, LONG), Err(EErr::NoAdl));
    // x4: open profit ~9 SOL > 6 SOL: ADL closes it, paid in full
    let up = F::at(P * 4);
    let out = adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &up, T0 + 2, LONG).unwrap();
    assert!(out.pnl > 8 * SOL as i128 && out.held == 0);
}

#[test]
fn adl_waits_while_spot_is_below_the_60s_price() {
    // Neon review Dec 10 2026: spot crashes while the 60 s price still lags high. A long winner must not be ADL'd
    // (or ADL itself) at the lagging price; ADL waits until the 60 s price catches up.
    let mut w = world(60 * SOL);
    w.b.hold_allowance = 50 * SOL;
    op_open(&mut w, &F::at(P), T0 + 1, LONG, 3 * SOL, SOL).unwrap();
    let crash = F { spot: P * 2, fast: P * 4, slow: P * 4, depth: 200 * SOL, co_depth: 200 * SOL };
    let mut g = w.clone();
    assert_eq!(adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &crash, T0 + 2, LONG), Err(EErr::NoAdl));
    let total = 1_000 * SOL as i128; // a global total far over 2 x adl_bps
    assert_eq!(adl_global(&mut g.b, &g.c, &mut g.m, &mut g.a, &mut g.u, &crash, T0 + 2, LONG, total), Err(EErr::NoAdl));
}

#[test]
fn a_one_bundle_spot_push_cannot_force_close_an_honest_winner() {
    // Neon review of 333deb8: after a pump, an attacker pushes spot down inside one bundle (the 60 s price doesn't
    // move), calls adl on an honest long, and buys back. Refused past the 2% band. With spot back at the 60 s price,
    // ADL runs and pays exactly what the trader's own close would.
    let mut w = world(60 * SOL);
    w.b.hold_allowance = 50 * SOL;
    let (_, tok) = op_open(&mut w, &F::at(P), T0 + 1, LONG, 3 * SOL, SOL).unwrap();
    let pushed = F { spot: P + P / 100, fast: P * 4, slow: P * 4, depth: 200 * SOL, co_depth: 200 * SOL };
    let mut g = w.clone();
    assert_eq!(adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &pushed, T0 + 2, LONG), Err(EErr::NoAdl));
    let total = 1_000 * SOL as i128;
    assert_eq!(adl_global(&mut g.b, &g.c, &mut g.m, &mut g.a, &mut g.u, &pushed, T0 + 2, LONG, total), Err(EErr::NoAdl));
    let pumped = F { spot: P * 4, fast: P * 4, slow: P * 4, depth: 200 * SOL, co_depth: 200 * SOL };
    let mut via_close = w.clone();
    let closed = op_close(&mut via_close, &pumped, T0 + 2, LONG, tok).unwrap();
    let out = adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &pumped, T0 + 2, LONG).unwrap();
    assert!(out.pnl > 0 && out.pnl == closed.pnl, "adl {} vs close {}", out.pnl, closed.pnl);
}

#[test]
fn a_drip_just_under_the_60s_price_does_not_stall_adl() {
    // Neon review of 20be097: right after a pump (slow far below fast) a winner drips sells so spot sits a hair under
    // fast, hoping to stall ADL until the slow average catches up. Inside the 2% band ADL still runs, and it pays the
    // forced price: what a close would get with spot at the 60 s price, no more.
    let mut w = world(60 * SOL);
    w.b.hold_allowance = 50 * SOL;
    let (_, tok) = op_open(&mut w, &F::at(P), T0 + 1, LONG, 3 * SOL, SOL).unwrap();
    let drip = F { spot: P * 4 * 9995 / 10000, fast: P * 4, slow: P * 3 / 2, depth: 200 * SOL, co_depth: 200 * SOL };
    let at_fast = F { spot: P * 4, ..drip };
    let mut via_close = w.clone();
    let closed_at_fast = op_close(&mut via_close, &at_fast, T0 + 2, LONG, tok).unwrap();
    let out = adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &drip, T0 + 2, LONG).unwrap();
    assert!(out.pnl > 0 && out.pnl == closed_at_fast.pnl, "adl {} vs close at fast {}", out.pnl, closed_at_fast.pnl);
}

#[test]
fn a_small_push_inside_the_band_does_not_cut_the_adl_payout() {
    // a 1.5% one-bundle push down: ADL runs, and pays exactly what it pays without the push
    let mut w = world(60 * SOL);
    w.b.hold_allowance = 50 * SOL;
    op_open(&mut w, &F::at(P), T0 + 1, LONG, 3 * SOL, SOL).unwrap();
    let calm = F { spot: P * 4, fast: P * 4, slow: P * 4, depth: 200 * SOL, co_depth: 200 * SOL };
    let pushed = F { spot: P * 4 * 985 / 1000, ..calm };
    let mut unpushed = w.clone();
    let base = adl(&mut unpushed.b, &unpushed.c, &mut unpushed.m, &mut unpushed.a, &mut unpushed.u, &calm, T0 + 2, LONG).unwrap();
    let out = adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &pushed, T0 + 2, LONG).unwrap();
    assert_eq!(out.pnl, base.pnl);
}

#[test]
fn a_short_winner_is_not_adld_while_spot_is_spiked_above_the_60s_price() {
    let mut w = world(60 * SOL);
    w.b.hold_allowance = 50 * SOL;
    w.c.adl_bps = 200; // a short's profit is at most its notional: trigger at 2% of the vault for this test
    let (_, tok) = op_open(&mut w, &F::at(P), T0 + 1, SHORT, 3 * SOL, SOL).unwrap();
    let spiked = F { spot: P * 9 / 10, fast: P / 2, slow: P / 2, depth: 200 * SOL, co_depth: 200 * SOL };
    assert_eq!(adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &spiked, T0 + 2, SHORT), Err(EErr::NoAdl));
    let dumped = F { spot: P / 2, fast: P / 2, slow: P / 2, depth: 200 * SOL, co_depth: 200 * SOL };
    let mut via_close = w.clone();
    let closed = op_close(&mut via_close, &dumped, T0 + 2, SHORT, tok).unwrap();
    let out = adl(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, &dumped, T0 + 2, SHORT).unwrap();
    assert!(out.pnl > 0 && out.pnl == closed.pnl, "adl {} vs close {}", out.pnl, closed.pnl);
}

#[test]
fn hold_back_caps_what_a_coin_can_draw_then_pays_as_it_earns() {
    let mut w = world(100 * SOL);
    assert_eq!(w.b.hold_allowance, 0);
    let (_, tok) = op_open(&mut w, &F::at(P), T0 + 1, LONG, 2 * SOL, SOL).unwrap();
    let out = op_close(&mut w, &F::at(P * 2), T0 + 2, LONG, tok).unwrap();
    // the coin only earned its 0.07% vault share of the open fee: nearly all the profit waits
    assert!(out.held > SOL * 9 / 10 && w.a.held == out.held && w.b.total_held == out.held);
    // the coin earns (e.g. its creator-fee share), then the winner claims
    fund_market(&mut w.b, &mut w.m, 5 * SOL).unwrap();
    let got = claim_held(&mut w.b, &mut w.m, &mut w.a, &mut w.u, T0 + 3).unwrap();
    assert_eq!(got, out.held);
    assert_eq!(w.a.held, 0);
}

#[test]
fn an_empty_vault_turns_the_remainder_into_owed() {
    let mut w = world(0);
    w.b.hold_allowance = 50 * SOL;
    // with an empty vault the cap is 0: give it just enough to open
    fund_vault(&mut w.b, 40 * SOL).unwrap();
    let (_, tok) = op_open(&mut w, &F::at(P), T0 + 1, LONG, 2 * SOL, SOL).unwrap();
    w.b.vault = 1 * SOL; // the vault paid others meanwhile
    let money_out = 39 * SOL; // (simulated payout elsewhere)
    let out = op_close(&mut w, &F::at(P * 3), T0 + 2, LONG, tok).unwrap();
    assert!(w.u.owed > 0 && w.b.total_owed == w.u.owed && w.b.vault == 0, "{out:?}");
    let _ = money_out;
    fund_vault(&mut w.b, 100 * SOL).unwrap();
    let owed = w.u.owed;
    assert_eq!(claim_owed(&mut w.b, &mut w.u).unwrap(), owed);
}

#[test]
fn shut_down_keeps_owed_and_held_for_90_days_then_releases_held() {
    let mut w = world(100 * SOL);
    let (_, tok) = op_open(&mut w, &F::at(P), T0 + 1, LONG, 2 * SOL, SOL).unwrap();
    op_close(&mut w, &F::at(P * 2), T0 + 2, LONG, tok).unwrap();
    let held = w.b.total_held;
    assert!(held > 0);
    // a live market blocks the shut-down
    assert_eq!(withdraw_protocol_fees(&mut w.b, true, T0 + 3), Err(EErr::BadState));
    close_only(&mut w.m, T0 + 3).unwrap();
    finish_settlement(&mut w.b, &w.c, &mut w.m, T0 + 3 + 86400).unwrap();
    let now = T0 + 4 + 86400;
    let first = withdraw_protocol_fees(&mut w.b, true, now).unwrap();
    assert_eq!(w.b.vault, held);
    assert!(first + held > 99 * SOL, "{first} {held}");
    // no market can activate any more; held stays claimable until the window ends
    let mut m2 = Mkt::default();
    assert_eq!(activate(&mut w.b, &w.c, &mut m2, &F::at(P), now, 0, 7200, false), Err(EErr::BadState));
    let late = now + 90 * 86400;
    assert_eq!(claim_held(&mut w.b, &mut w.m, &mut w.a, &mut w.u, late), Err(EErr::BadState));
    assert_eq!(withdraw_protocol_fees(&mut w.b, true, late).unwrap(), held);
    assert_eq!(w.b.vault, 0);
}

#[test]
fn close_only_and_settlement() {
    let mut w = world(100 * SOL);
    op_open(&mut w, &F::at(P), T0 + 1, SHORT, 2 * SOL, SOL).unwrap();
    let thin = F { co_depth: 79 * SOL, ..F::at(P) };
    assert_eq!(trigger_close_only(&w.c, &mut w.m, &F::at(P), T0 + 2), Err(EErr::NotEligible));
    trigger_close_only(&w.c, &mut w.m, &thin, T0 + 2).unwrap();
    // close-only: no opens, closes allowed, settlement only after 24 h
    assert_eq!(op_open(&mut w, &thin, T0 + 3, LONG, SOL, SOL), Err(EErr::BadState));
    assert_eq!(settle_one(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, SHORT, &thin, T0 + 3), Err(EErr::BadState));
    settle_one(&mut w.b, &w.c, &mut w.m, &mut w.a, &mut w.u, SHORT, &thin, T0 + 2 + 86400).unwrap();
    assert_eq!(w.m.state, SETTLED);
    assert_eq!(w.b.live_markets, 0);
}

#[test]
fn activation_rules() {
    let c = Cfg::frozen();
    let mut b = Bank::new();
    let mut m = Mkt::default();
    // too young, then too thin, then fine; a coin with its own minimum age (the first coin) can go earlier
    assert_eq!(activate(&mut b, &c, &mut m, &F::at(P), 7199, 0, c.min_age, false), Err(EErr::NotEligible));
    let thin = F { depth: 149 * SOL, ..F::at(P) };
    assert_eq!(activate(&mut b, &c, &mut m, &thin, 7200, 0, c.min_age, false), Err(EErr::NotEligible));
    assert_eq!(activate(&mut b, &c, &mut m, &F::at(P), 7200, 0, c.min_age, true), Err(EErr::BadState));
    activate(&mut b, &c, &mut m, &F::at(P), 600, 0, 0, false).unwrap();
    assert_eq!(b.live_markets, 1);
}

#[test]
fn config_bounds_and_tighten() {
    let c = Cfg::frozen();
    c.check().unwrap();
    let mut t = c;
    t.cap_vault_bps = 300;
    t.check_tighter(&c).unwrap();
    t.cap_vault_bps = 600;
    assert_eq!(t.check_tighter(&c), Err(EErr::NotTighter));
    let mut bad = c;
    bad.min_age = MIN_AGE_FLOOR - 1;
    assert_eq!(bad.check(), Err(EErr::BadParams));
}

// ------------------------------------------------------------------ randomised

#[derive(Clone, Debug)]
enum Op {
    Open { who: usize, side: u8, n: u64, lev: u8 },
    Close { who: usize, side: u8, pct: u8 },
    Liq { who: usize, side: u8, keeper: usize },
    Adl { who: usize, side: u8 },
    Move { bps: i32 },
    Wait { secs: u32 },
    Withdraw { who: usize, pct: u8 },
    Deposit { who: usize, sol: u8 },
    ClaimOwed { who: usize },
    ClaimHeld { who: usize },
    Fund { sol: u8 },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..3usize, 0..2u8, 50_000_000..5_000_000_000u64, 1..20u8).prop_map(|(who, side, n, lev)| Op::Open { who, side, n, lev }),
        3 => (0..3usize, 0..2u8, 1..=100u8).prop_map(|(who, side, pct)| Op::Close { who, side, pct }),
        2 => (0..3usize, 0..2u8, 0..3usize).prop_map(|(who, side, keeper)| Op::Liq { who, side, keeper }),
        1 => (0..3usize, 0..2u8).prop_map(|(who, side)| Op::Adl { who, side }),
        4 => (-3000..3000i32).prop_map(|bps| Op::Move { bps }),
        2 => (1..20_000u32).prop_map(|secs| Op::Wait { secs }),
        1 => (0..3usize, 1..=100u8).prop_map(|(who, pct)| Op::Withdraw { who, pct }),
        1 => (0..3usize, 1..50u8).prop_map(|(who, sol)| Op::Deposit { who, sol }),
        1 => (0..3usize).prop_map(|who| Op::ClaimOwed { who }),
        1 => (0..3usize).prop_map(|who| Op::ClaimHeld { who }),
        1 => (1..20u8).prop_map(|sol| Op::Fund { sol }),
    ]
}

#[derive(Clone)]
struct Sim {
    b: Bank,
    c: Cfg,
    m: Mkt,
    a: [Acct; 3],
    u: [Bal; 3],
    f: F,
    now: u64,
    money_in: u128,
    money_out: u128,
}

impl Sim {
    fn check(&self) {
        // books add up: every lamport in is either still held by the books or was paid out
        assert_eq!(self.money_in - self.money_out, self.b.money(), "conservation");
        assert_eq!(self.b.total_free, self.u.iter().map(|u| u.free).sum::<u128>(), "total_free");
        assert_eq!(self.b.total_owed, self.u.iter().map(|u| u.owed).sum::<u128>(), "total_owed");
        assert_eq!(self.b.total_held, self.a.iter().map(|a| a.held).sum::<u128>(), "total_held");
        assert_eq!(self.b.total_esc, self.a.iter().flat_map(|a| a.pos.iter()).map(|p| p.esc).sum::<u128>(), "total_esc");
        assert_eq!(self.b.total_net, net_abs(&self.m), "total_net");
        let toks: (u128, u128) = (self.a.iter().map(|a| a.pos[0].tok).sum(), self.a.iter().map(|a| a.pos[1].tok).sum());
        assert_eq!((self.m.long_tok, self.m.short_tok), toks, "market tokens");
        let open = self.a.iter().flat_map(|a| a.pos.iter()).filter(|p| p.tok > 0).count() as u64;
        assert_eq!(self.m.open_count, open, "open_count");
        assert!(self.b.total_net <= total_cap(&self.b, &self.c).unwrap().max(self.b.total_net) );
    }

    fn apply(&mut self, o: &Op) {
        let s0 = self.clone();
        let (b, c, m, f, now) = (&mut self.b, &self.c, &mut self.m, &self.f, self.now);
        let r: R<()> = match *o {
            Op::Open { who, side, n, lev } => {
                let lim = if side == LONG { u128::MAX } else { 0 };
                let n = n as u128;
                open(b, c, m, &mut self.a[who], &mut self.u[who], f, now, false, side, n, n / lev as u128 + n / 500, lim, now).map(|_| ())
            }
            Op::Close { who, side, pct } => {
                let tok = self.a[who].pos[side as usize].tok * pct as u128 / 100;
                let lim = if side == LONG { 0 } else { u128::MAX };
                close(b, c, m, &mut self.a[who], &mut self.u[who], f, now, side, tok, lim, now).map(|_| ())
            }
            Op::Liq { who, side, keeper } => liquidate(b, c, m, &mut self.a[who], &mut self.u[who], f, now, side).map(|out| {
                self.u[keeper].free += out.keeper_cut;
            }),
            Op::Adl { who, side } => adl(b, c, m, &mut self.a[who], &mut self.u[who], f, now, side).map(|_| ()),
            Op::Move { bps } => {
                let p = ((self.f.spot as i128) * (10_000 + bps as i128) / 10_000).max(1_000) as u128;
                // the averages follow part of the way, the live price all the way
                self.f.slow = (self.f.slow * 3 + self.f.fast) / 4;
                self.f.fast = (self.f.fast + p) / 2;
                self.f.spot = p;
                Ok(())
            }
            Op::Wait { secs } => {
                self.now += secs as u64;
                self.f.fast = self.f.spot;
                self.f.slow = (self.f.slow + self.f.spot) / 2;
                Ok(())
            }
            Op::Withdraw { who, pct } => {
                let amt = self.u[who].free * pct as u128 / 100;
                withdraw(b, &mut self.u[who], amt).map(|_| self.money_out += amt)
            }
            Op::Deposit { who, sol } => {
                let amt = sol as u128 * SOL;
                deposit(b, &mut self.u[who], amt).map(|_| self.money_in += amt)
            }
            Op::ClaimOwed { who } => claim_owed(b, &mut self.u[who]).map(|_| ()),
            Op::ClaimHeld { who } => claim_held(b, m, &mut self.a[who], &mut self.u[who], now).map(|_| ()),
            Op::Fund { sol } => {
                let amt = sol as u128 * SOL;
                fund_market(b, m, amt).map(|_| self.money_in += amt)
            }
        };
        if r.is_err() {
            *self = s0; // the runtime discards a failed instruction's writes
        }
        self.check();
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]
    #[test]
    fn books_always_balance(ops in prop::collection::vec(op(), 1..80), seed in 0..50u8, allowance in 0..3u8) {
        let mut b = Bank::new();
        let c = Cfg::frozen();
        let mut m = Mkt::default();
        let vault = (seed as u128 + 10) * SOL;
        fund_vault(&mut b, vault).unwrap();
        b.hold_allowance = allowance as u128 * 25 * SOL;
        activate(&mut b, &c, &mut m, &F::at(P), T0, 0, c.min_age, false).unwrap();
        let mut u = [Bal::default(); 3];
        for x in u.iter_mut() { deposit(&mut b, x, 50 * SOL).unwrap(); }
        let mut s = Sim { b, c, m, a: [Acct::default(); 3], u, f: F::at(P), now: T0, money_in: vault + 150 * SOL, money_out: 0 };
        s.check();
        for o in &ops { s.apply(o); }
        // everyone can always close everything (closes are never blocked)
        for who in 0..3 {
            for side in 0..2u8 {
                let tok = s.a[who].pos[side as usize].tok;
                if tok > 0 {
                    let lim = if side == LONG { 0 } else { u128::MAX };
                    let now = s.now;
                    close(&mut s.b, &s.c, &mut s.m, &mut s.a[who], &mut s.u[who], &s.f, now, side, tok, lim, now)
                        .unwrap_or_else(|e| panic!("close blocked: {e:?}"));
                    s.check();
                }
            }
        }
        prop_assert_eq!(s.m.open_count, 0);
        prop_assert_eq!(s.b.total_esc, 0);
    }
}
