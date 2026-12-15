//! ShongFun on pump.fun.
//!
//! Launch: one instruction CPIs pump `create_v2` with our PDA ["creator"] as the coin's creator (mayhem off, SOL
//! quote), then has that PDA set up pump fee sharing once (DevPayout 10000 - cut, treasury cut) after which pump
//! locks it. The very first launch can only be made by `first_launcher` (the platform's own coin is launch #1).
//!
//! Perps: after a coin graduates to its canonical PumpSwap pool, anyone opens its market; it activates after the
//! minimum age with enough pool depth, and trades against the shared vault (engine.rs, the port of Elysium's
//! VaultPerp). Every trading instruction first records the pool in the coin's oracle (oracle.rs).
//!
//! All SOL the books count sits as lamports on the `bank` PDA (program-owned): conservation is
//! bank lamports == rent + Bank::money() (+ anything donated).
use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    instruction::{AccountMeta, Instruction},
    program::invoke_signed,
};

pub mod engine;
pub mod oracle;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod split_tests {
    use super::{pot_split, stage2_of, Split};
    const fn s(dev_bps: u16, fund_bps: u16, treasury_bps: u16) -> Split {
        Split { dev_bps, fund_bps, treasury_bps }
    }
    #[test]
    fn any_split_of_10000_is_accepted_including_no_creator_share() {
        for ok in [s(0, 7000, 3000), s(6000, 2000, 2000), s(0, 10_000, 0), s(10_000, 0, 0)] {
            assert!(ok.check().is_ok(), "{ok:?}");
        }
    }
    #[test]
    fn stage_two_moves_the_reward_from_the_vault_share_to_the_creator() {
        assert_eq!(stage2_of(s(0, 7000, 3000), 1000), s(1000, 6000, 3000));
        assert_eq!(stage2_of(s(0, 500, 9500), 1000), s(500, 0, 9500));
        assert!(stage2_of(s(0, 7000, 3000), 1000).check().is_ok());
    }
    const SOL: u64 = 1_000_000_000;
    fn run(to_vault: u64, amt: u64) -> (u64, u64, u64) {
        pot_split(s(0, 7000, 3000), s(1000, 6000, 3000), 20 * SOL, to_vault, amt)
    }
    #[test]
    fn before_the_threshold_it_pays_70_30() {
        assert_eq!(run(0, 10 * SOL), (0, 7 * SOL, 3 * SOL));
    }
    #[test]
    fn after_the_threshold_it_pays_10_60_30() {
        assert_eq!(run(20 * SOL, 10 * SOL), (SOL, 6 * SOL, 3 * SOL));
        assert_eq!(run(25 * SOL, 10 * SOL), (SOL, 6 * SOL, 3 * SOL));
    }
    #[test]
    fn a_payment_that_crosses_the_threshold_is_split_at_it() {
        // 19 SOL in: 1 more SOL for the vault takes 1/0.7 = 1.428571429 SOL at 70/30, the rest pays 10/60/30
        let (d, v, t) = run(19 * SOL, 10 * SOL);
        assert_eq!(d + v + t, 10 * SOL);
        let a1 = 1_428_571_429u64; // ceil(1 SOL * 10000 / 7000)
        let rest = 10 * SOL - a1;
        assert_eq!(d, rest / 10);
        assert_eq!(t, a1 * 3 / 10 + rest * 3 / 10);
        // the vault reached the threshold with the stage-1 part
        assert!(a1 - a1 * 3 / 10 >= SOL);
    }
    #[test]
    fn every_lamport_is_paid_out_and_none_invented() {
        for (tv, amt) in [(0, 1), (0, 3), (19 * SOL + 999, 7), (0, u64::MAX / 2), (20 * SOL - 1, 2 * SOL), (u64::MAX - 5, 10)] {
            let (d, v, t) = run(tv, amt);
            assert_eq!(d as u128 + v as u128 + t as u128, amt as u128, "{tv} {amt}");
        }
    }
    #[test]
    fn no_vault_share_means_it_never_reaches_stage_two() {
        let (d, v, t) = pot_split(s(0, 0, 10_000), s(0, 0, 10_000), 20 * SOL, 0, 5 * SOL);
        assert_eq!((d, v, t), (0, 0, 5 * SOL));
    }
    #[test]
    fn splits_that_do_not_add_up_are_refused() {
        for bad in [s(0, 7000, 2999), s(0, 7000, 3001), s(0, 0, 0), s(u16::MAX, u16::MAX, 2)] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
    }
}

use engine::{Acct as EAcct, Bal, Bank, Cfg, Closed, EErr, Mkt};
use oracle::{spot_from_reserves, Oracle, View};

declare_id!("PERPF3D21RKKU3sSP7ZRQvQ6a25vwLMvmjpXzSq7wuV");

pub const PUMP: Pubkey = pubkey!("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P");
pub const PUMP_AMM: Pubkey = pubkey!("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA");
pub const PUMP_FEES: Pubkey = pubkey!("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");
pub const WSOL: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
const TOKEN: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

const CREATE_V2: [u8; 8] = [214, 144, 76, 236, 95, 139, 49, 180];
const CREATE_FEE_SHARING_CONFIG: [u8; 8] = [195, 78, 86, 76, 111, 52, 251, 213];
const UPDATE_FEE_SHARES: [u8; 8] = [189, 13, 136, 99, 187, 164, 237, 35];
const POOL_DISC: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];

pub const CREATOR_SEED: &[u8] = b"creator";
/// Creator-fee split: any split of 10,000 bps is allowed, including 0 for the launching dev (Dec 14 2026: new coins
/// send their creator fee to the vault and the treasury; a 0 share is left out of pump's shareholder list at launch).
/// so the creator PDA can pay rent for pump's sharing config
const CREATOR_TOPUP: u64 = 10_000_000;
/// Progressive split (Dec 2026, coins launched from this version on): pump pays a coin's whole creator fee to its pot;
/// the pot pays out at the launch split (config.split) until the coin's own fees have put POT_THRESHOLD into the vault,
/// then POT_REWARD_BPS more to the creator, taken from the vault share. Both are copied into the pot at launch, so a
/// later upgrade can't move a live coin's goalposts.
pub const POT_THRESHOLD: u64 = 20_000_000_000;
pub const POT_REWARD_BPS: u16 = 1000;
/// the first coin's own minimum age may not go below this
#[cfg(not(feature = "localnet"))]
pub const FIRST_MIN_AGE_FLOOR: u32 = 600;
#[cfg(feature = "localnet")]
pub const FIRST_MIN_AGE_FLOOR: u32 = 30;
/// true only in the local demo build (see engine::MIN_AGE_FLOOR); readable on chain via the IDL constant
pub const LOCALNET_BUILD: bool = cfg!(feature = "localnet");
/// price history the oracle must hold before a market activates, so the slow average is real (design: 15 minutes)
#[cfg(not(feature = "localnet"))]
pub const ORACLE_WARMUP: u64 = 900;
#[cfg(feature = "localnet")]
pub const ORACLE_WARMUP: u64 = 60;

#[program]
pub mod shong_pump {
    use super::*;

    // ------------------------------------------------------------------ admin

    pub fn initialize(ctx: Context<Initialize>, cfg: Cfg, first_launcher: Pubkey, split: Split) -> Result<()> {
        cfg.check().map_err(err)?;
        split.check()?;
        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.first_launcher = first_launcher;
        c.first_mint = Pubkey::default();
        c.first_min_age = cfg.min_age;
        c.split = split;
        c.localnet = LOCALNET_BUILD;
        c.paused = false;
        c.launches_paused = false;
        c.cfg = cfg;
        c.bank = Bank::new();
        c.bank_bump = ctx.bumps.bank;
        c.creator_bump = ctx.bumps.creator;
        ctx.accounts.treasury.bump = ctx.bumps.treasury;
        Ok(())
    }

    /// Admin: hand the admin role over (to the multisig).
    pub fn set_admin(ctx: Context<Admin>, admin: Pubkey) -> Result<()> {
        ctx.accounts.config.admin = admin;
        Ok(())
    }

    pub fn set_paused(ctx: Context<Admin>, paused: bool, launches_paused: bool) -> Result<()> {
        let c = &mut ctx.accounts.config;
        c.paused = paused;
        c.launches_paused = launches_paused;
        Ok(())
    }

    /// Admin: full config change (bounded). Production puts a timelock in front of this (the multisig's own delay).
    pub fn set_config(ctx: Context<Admin>, cfg: Cfg) -> Result<()> {
        cfg.check().map_err(err)?;
        ctx.accounts.config.cfg = cfg;
        Ok(())
    }

    /// Admin: the creator-fee split for coins launched from now on: stage 1 of their pot (stage 2 moves POT_REWARD_BPS from
    /// the vault share to the creator once the coin's fees have put POT_THRESHOLD into the vault). Fixed per coin at launch.
    pub fn set_split(ctx: Context<Admin>, split: Split) -> Result<()> {
        split.check()?;
        ctx.accounts.config.split = split;
        Ok(())
    }

    /// Admin or guardian-style: only tighter (lower caps/leverage, higher minimums).
    pub fn tighten(ctx: Context<Admin>, cfg: Cfg) -> Result<()> {
        cfg.check().map_err(err)?;
        let c = &mut ctx.accounts.config;
        cfg.check_tighter(&c.cfg).map_err(err)?;
        c.cfg = cfg;
        Ok(())
    }

    /// Admin: the platform's first coin may have its own (shorter) minimum age, set before it launches.
    pub fn set_first_launch(ctx: Context<Admin>, first_launcher: Pubkey, first_min_age: u32) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(c.first_mint == Pubkey::default(), ShongError::BadState);
        require!(first_min_age >= FIRST_MIN_AGE_FLOOR && first_min_age <= c.cfg.min_age, ShongError::BadParams);
        c.first_launcher = first_launcher;
        c.first_min_age = first_min_age;
        Ok(())
    }

    pub fn set_hold_allowance(ctx: Context<Admin>, amount: u64) -> Result<()> {
        engine::set_hold_allowance(&mut ctx.accounts.config.bank, amount as u128, true).map_err(err)
    }

    /// Admin: the protocol's fee share to `to`; with `shut_down` also the vault beyond what's owed/held (see engine).
    pub fn withdraw_protocol_fees(ctx: Context<AdminPay>, shut_down: bool) -> Result<()> {
        let now = now()?;
        let a = engine::withdraw_protocol_fees(&mut ctx.accounts.config.bank, shut_down, now).map_err(err)?;
        pay(&ctx.accounts.bank, &ctx.accounts.to, a)
    }

    /// Admin: the treasury's creator-fee cut.
    pub fn withdraw_treasury(ctx: Context<AdminTreasury>) -> Result<()> {
        let t = ctx.accounts.treasury.to_account_info();
        let keep = Rent::get()?.minimum_balance(t.data_len());
        let amt = t.lamports().saturating_sub(keep);
        **t.try_borrow_mut_lamports()? -= amt;
        **ctx.accounts.to.try_borrow_mut_lamports()? += amt;
        Ok(())
    }

    // ------------------------------------------------------------------ launch

    /// Create a coin on pump with our creator PDA and set up its fee split, in one instruction.
    /// remaining_accounts = pump create_v2 accounts (n_create, mint first), then pump fee-sharing
    /// `create_fee_sharing_config` accounts (n_share), then `update_fee_shares` accounts (the rest).
    pub fn launch(ctx: Context<Launch>, name: String, symbol: String, uri: String, dev: Pubkey, n_create: u8, n_share: u8) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(!c.launches_paused, ShongError::Paused);
        let mint = ctx.accounts.mint.key();
        let first = c.first_mint == Pubkey::default();
        if first {
            require_keys_eq!(ctx.accounts.payer.key(), c.first_launcher, ShongError::NotFirstLauncher);
            c.first_mint = mint;
        }
        let auth = ctx.accounts.creator.key();
        require!(name.len() <= 32 && symbol.len() <= 10 && uri.len() <= 200, ShongError::BadCreate);
        let create_data = create_v2_data(&name, &symbol, &uri, &auth)?;

        let rem = ctx.remaining_accounts;
        let (n1, n2) = (n_create as usize, n_share as usize);
        require!(rem.len() > n1 + n2, ShongError::BadAccounts);
        let (create_accs, rest) = rem.split_at(n1);
        let (share_accs, update_accs) = rest.split_at(n2);
        // every account that matters sits at its IDL index for THIS mint (audit Dec 9 2026: binding only "mint appears
        // somewhere" let a caller point the fee-sharing CPIs at another coin and leave this one without a split)
        let curve = Pubkey::find_program_address(&[b"bonding-curve", mint.as_ref()], &PUMP).0;
        let sharing = Pubkey::find_program_address(&[b"sharing-config", mint.as_ref()], &PUMP_FEES).0;
        let at = |accs: &[AccountInfo], i: usize, k: &Pubkey| accs.get(i).map(|a| a.key == k).unwrap_or(false);
        require!(at(create_accs, 0, &mint) && at(create_accs, 2, &curve), ShongError::BadAccounts);
        require!(at(share_accs, 2, &auth) && at(share_accs, 4, &mint) && at(share_accs, 5, &sharing) && at(share_accs, 7, &curve), ShongError::BadAccounts);
        require!(at(update_accs, 2, &auth) && at(update_accs, 4, &mint) && at(update_accs, 5, &sharing) && at(update_accs, 6, &curve), ShongError::BadAccounts);
        // our PDA takes no part in pump's create (it is only the `creator` argument): it can't be made to pay or sign there
        require!(create_accs.iter().all(|a| a.key != &auth), ShongError::BadAccounts);
        let seeds: &[&[u8]] = &[CREATOR_SEED, &[c.creator_bump]];

        // 1. the coin, with our PDA as its creator (an argument; nothing signs for it)
        anchor_lang::solana_program::program::invoke(&cpi_ix(PUMP, create_accs, None, create_data), create_accs)?;

        // 2. rent for pump's sharing config, then the one-time split (pump locks it after this update)
        anchor_lang::system_program::transfer(
            CpiContext::new(
                ctx.accounts.system_program.to_account_info(),
                anchor_lang::system_program::Transfer { from: ctx.accounts.payer.to_account_info(), to: ctx.accounts.creator.to_account_info() },
            ),
            // only what it lacks: the leftover from earlier launches is reused, not stranded (review Dec 9 2026)
            CREATOR_TOPUP.saturating_sub(ctx.accounts.creator.lamports()),
        )?;
        invoke_signed(&cpi_ix(PUMP_FEES, share_accs, Some(2), CREATE_FEE_SHARING_CONFIG.to_vec()), share_accs, &[seeds])?;
        let mut data = UPDATE_FEE_SHARES.to_vec();
        let sp = c.split;
        // pump pays the whole creator fee to the coin's pot; sweep_pot splits it by stage (pump allows one update only,
        // so a split that changes over time has to be ours)
        let shares: Vec<(Pubkey, u16)> = vec![(ctx.accounts.pot.key(), 10_000)];
        shares.serialize(&mut data)?;
        invoke_signed(&cpi_ix(PUMP_FEES, update_accs, Some(2), data), update_accs, &[seeds])?;
        // the result, not just the inputs: this coin's curve is pump's, not in mayhem mode, and its creator is now its
        // own fee-sharing config (so the split above is the one that pays)
        {
            let bc = &create_accs[2];
            require_keys_eq!(*bc.owner, PUMP, ShongError::BadCreate);
            let d = bc.try_borrow_data()?;
            require!(d.len() >= 82, ShongError::BadCreate);
            require!(d[49..81] == sharing.to_bytes(), ShongError::BadCreate);
            require!(d[81] == 0, ShongError::BadCreate); // is_mayhem_mode
        }

        let now = now()?;
        let l = &mut ctx.accounts.launch;
        l.mint = mint;
        l.launcher = ctx.accounts.payer.key();
        l.launched_at = now;
        l.min_age = if first { c.first_min_age } else { c.cfg.min_age };
        l.first = first;
        l.split = sp;
        let dp = &mut ctx.accounts.dev_payout;
        dp.mint = mint;
        dp.dev = dev;
        dp.bump = ctx.bumps.dev_payout;
        let pot = &mut ctx.accounts.pot;
        pot.mint = mint;
        pot.stage1 = sp;
        pot.stage2 = stage2_of(sp, POT_REWARD_BPS);
        pot.threshold = POT_THRESHOLD;
        emit!(Launched { mint, launcher: l.launcher, dev, first });
        Ok(())
    }

    /// The dev's creator-fee share (pump distributes it here; anyone can trigger pump's distribution).
    pub fn claim_dev(ctx: Context<DevOnly>) -> Result<()> {
        let dp = ctx.accounts.dev_payout.to_account_info();
        let keep = Rent::get()?.minimum_balance(dp.data_len());
        let amount = dp.lamports().saturating_sub(keep);
        **dp.try_borrow_mut_lamports()? -= amount;
        **ctx.accounts.dev.to_account_info().try_borrow_mut_lamports()? += amount;
        Ok(())
    }

    /// The dev moves their payout to a new wallet (signed by the current one; no admin recovery by design).
    pub fn rotate_dev(ctx: Context<DevOnly>, new_dev: Pubkey) -> Result<()> {
        ctx.accounts.dev_payout.dev = new_dev;
        Ok(())
    }

    /// Anyone (keepers): pay out a coin's pot (its whole creator fee, paid in by pump) by stage: the creator's share to
    /// its dev payout account, the treasury's to the treasury, the vault's into the shared vault (never counted toward
    /// that coin's own draw). Run after pump's distribution. SOL paid straight into a pot is paid out the same way.
    pub fn sweep_pot(ctx: Context<SweepPot>) -> Result<()> {
        let a = &mut *ctx.accounts;
        let p = a.pot.to_account_info();
        let keep = Rent::get()?.minimum_balance(p.data_len());
        let amt = p.lamports().saturating_sub(keep);
        if amt == 0 {
            return Ok(());
        }
        let pot = &mut a.pot;
        let (d, v, t) = pot_split(pot.stage1, pot.stage2, pot.threshold, pot.to_vault, amt);
        pot.to_vault = pot.to_vault.saturating_add(v);
        pot.to_dev = pot.to_dev.saturating_add(d);
        pot.to_treasury = pot.to_treasury.saturating_add(t);
        **p.try_borrow_mut_lamports()? -= amt;
        **a.dev_payout.to_account_info().try_borrow_mut_lamports()? += d;
        **a.treasury.to_account_info().try_borrow_mut_lamports()? += t;
        **a.bank.to_account_info().try_borrow_mut_lamports()? += v;
        // the shared vault only, never the coin's own draw (m.bud): otherwise a creator could pay SOL into their own
        // pot to reach the threshold and win it back through perps on a coin they control (review Dec 14 2026, HIGH-1)
        engine::fund_vault(&mut a.config.bank, v as u128).map_err(err)?;
        emit!(PotSwept { mint: a.pot.mint, to_dev: d, to_vault: v, to_treasury: t, vault_total: a.pot.to_vault });
        Ok(())
    }

    /// Anyone (keepers): move the coin's creator-fee vault share (paid by pump into its fund account) into the vault,
    /// counted toward what that coin's winners can draw. Run after pump's permissionless distribute_creator_fees.
    pub fn sweep_fund(ctx: Context<SweepFund>) -> Result<()> {
        let a = &mut *ctx.accounts;
        let f = a.fund.to_account_info();
        let keep = Rent::get()?.minimum_balance(f.data_len());
        let amt = f.lamports().saturating_sub(keep);
        if amt == 0 {
            return Ok(());
        }
        **f.try_borrow_mut_lamports()? -= amt;
        **a.bank.to_account_info().try_borrow_mut_lamports()? += amt;
        engine::fund_market(&mut a.config.bank, &mut a.market.m, amt as u128).map_err(err)?;
        emit!(Swept { mint: a.market.mint, amount: amt });
        Ok(())
    }

    /// Anyone (keepers): the same sweep for a coin that has no market (it has not graduated, or never will). Its fund
    /// account could otherwise only be emptied by `sweep_fund`, which needs a market, so a coin that never graduates
    /// kept its vault share there for good (review Dec 14 2026, HIGH-2). The money goes to the shared vault only: it is
    /// not counted toward any one coin's draw, so paying SOL into a coin's fund never raises what that coin's winners can
    /// take. Once the coin has a market, `sweep_fund` is the one to use (this refuses).
    pub fn sweep_fund_unlisted(ctx: Context<SweepFundUnlisted>) -> Result<()> {
        let a = &mut *ctx.accounts;
        require!(a.market.data_is_empty(), ShongError::BadState);
        let f = a.fund.to_account_info();
        let keep = Rent::get()?.minimum_balance(f.data_len());
        let amt = f.lamports().saturating_sub(keep);
        if amt == 0 {
            return Ok(());
        }
        **f.try_borrow_mut_lamports()? -= amt;
        **a.bank.to_account_info().try_borrow_mut_lamports()? += amt;
        engine::fund_vault(&mut a.config.bank, amt as u128).map_err(err)?;
        emit!(Swept { mint: a.launch.mint, amount: amt });
        Ok(())
    }

    // ------------------------------------------------------------------ markets

    /// Anyone, once the coin has graduated: opens the market record and starts its oracle.
    pub fn init_market(ctx: Context<InitMarket>) -> Result<()> {
        let now = now()?;
        let (spot, depth) = read_pool(&ctx.accounts.mint.key(), &ctx.accounts.pool, &ctx.accounts.base_vault, &ctx.accounts.quote_vault)?;
        let mut o = ctx.accounts.oracle.load_init()?;
        o.init(ctx.accounts.mint.key(), now, spot, depth);
        let m = &mut ctx.accounts.market;
        m.mint = ctx.accounts.mint.key();
        m.pool = ctx.accounts.pool.key();
        m.base_vault = ctx.accounts.base_vault.key();
        m.quote_vault = ctx.accounts.quote_vault.key();
        m.m = Mkt::default();
        Ok(())
    }

    /// Anyone (keepers, every few seconds): record the pool.
    pub fn crank(ctx: Context<Crank>) -> Result<()> {
        let (now, _spot) = observe(&ctx.accounts.market, &ctx.accounts.oracle, &ctx.accounts.pool, &ctx.accounts.base_vault, &ctx.accounts.quote_vault)?;
        let _ = now;
        Ok(())
    }

    pub fn activate(ctx: Context<MarketOp>) -> Result<()> {
        let a = &mut *ctx.accounts;
        let (now, spot) = observe(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        let o = a.oracle.load()?;
        require!(o.is_confirmed() && o.history(now) >= ORACLE_WARMUP, ShongError::NotEligible);
        let v = View { o: &o, now, spot };
        // the history the market opens with must be settled: fast and slow within 10% (a value pushed at init or
        // just before confirmation only delays activation, it can't open the market on a skewed slow average)
        {
            let p = engine::Feed::prices(&v, a.config.cfg.slow_window).map_err(err)?;
            require!(p.slow.abs_diff(p.fast) <= p.fast / 10, ShongError::NotEligible);
        }
        let c = &mut a.config;
        let paused = c.paused;
        let cfg = c.cfg;
        engine::activate(&mut c.bank, &cfg, &mut a.market.m, &v, now, a.launch.launched_at, a.launch.min_age, paused).map_err(err)?;
        Ok(())
    }

    pub fn trigger_close_only(ctx: Context<MarketOp>) -> Result<()> {
        let a = &mut *ctx.accounts;
        let (now, spot, live) = observe_or_last(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        if !live {
            // pool unreadable for longer than the oracle may be stale: wind the market down
            let last = a.oracle.load()?.last_ts;
            require!(now > last.saturating_add(a.config.cfg.oracle_max_age as u64), ShongError::NotEligible);
            return engine::close_only(&mut a.market.m, now).map_err(err);
        }
        let o = a.oracle.load()?;
        let v = View { o: &o, now, spot };
        engine::trigger_close_only(&a.config.cfg, &mut a.market.m, &v, now).map_err(err)
    }

    pub fn admin_close_only(ctx: Context<AdminMarket>) -> Result<()> {
        engine::close_only(&mut ctx.accounts.market.m, now()?).map_err(err)
    }

    pub fn finish_settlement(ctx: Context<FinishSettlement>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        let cfg = c.cfg;
        engine::finish_settlement(&mut c.bank, &cfg, &mut ctx.accounts.market.m, now()?).map_err(err)
    }

    // ------------------------------------------------------------------ money

    pub fn deposit(ctx: Context<UserMoney>, amount: u64) -> Result<()> {
        let a = &mut *ctx.accounts;
        anchor_lang::system_program::transfer(
            CpiContext::new(
                a.system_program.to_account_info(),
                anchor_lang::system_program::Transfer { from: a.owner.to_account_info(), to: a.bank.to_account_info() },
            ),
            amount,
        )?;
        if a.user.owner == Pubkey::default() {
            a.user.owner = a.owner.key();
        }
        engine::deposit(&mut a.config.bank, &mut a.user.bal, amount as u128).map_err(err)
    }

    pub fn withdraw(ctx: Context<UserMoney>, amount: u64) -> Result<()> {
        let a = &mut *ctx.accounts;
        engine::withdraw(&mut a.config.bank, &mut a.user.bal, amount as u128).map_err(err)?;
        pay(&a.bank, &a.owner.to_account_info(), amount as u128)
    }

    /// Anyone: add to the shared vault (the seed).
    pub fn fund_vault(ctx: Context<Fund>, amount: u64) -> Result<()> {
        let a = &mut *ctx.accounts;
        transfer_in(&a.system_program, &a.payer, &a.bank, amount)?;
        engine::fund_vault(&mut a.config.bank, amount as u128).map_err(err)
    }

    /// Anyone: add to the vault on behalf of one coin (counts toward what that coin's winners can draw).
    pub fn fund_market(ctx: Context<FundMarket>, amount: u64) -> Result<()> {
        let a = &mut *ctx.accounts;
        transfer_in(&a.system_program, &a.payer, &a.bank, amount)?;
        engine::fund_market(&mut a.config.bank, &mut a.market.m, amount as u128).map_err(err)
    }

    pub fn claim_owed(ctx: Context<ClaimOwed>) -> Result<()> {
        let a = &mut *ctx.accounts;
        engine::claim_owed(&mut a.config.bank, &mut a.user.bal).map_err(err)?;
        Ok(())
    }

    pub fn claim_held(ctx: Context<Trade>) -> Result<()> {
        let a = &mut *ctx.accounts;
        let now = now()?;
        engine::claim_held(&mut a.config.bank, &mut a.market.m, &mut a.acct.a, &mut a.user.bal, now).map_err(err)?;
        Ok(())
    }

    // ------------------------------------------------------------------ trading

    #[allow(clippy::too_many_arguments)]
    pub fn open(ctx: Context<Trade>, side: u8, notional: u64, collateral: u64, limit_px: u128, deadline: i64) -> Result<()> {
        let a = &mut *ctx.accounts;
        if a.acct.owner == Pubkey::default() {
            a.acct.owner = a.owner.key();
            a.acct.mint = a.market.mint;
        }
        let (now, spot) = observe(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        let o = a.oracle.load()?;
        let v = View { o: &o, now, spot };
        let c = &mut a.config;
        let (cfg, paused) = (c.cfg, c.paused);
        let (price, tok) = engine::open(
            &mut c.bank,
            &cfg,
            &mut a.market.m,
            &mut a.acct.a,
            &mut a.user.bal,
            &v,
            now,
            paused,
            side,
            notional as u128,
            collateral as u128,
            limit_px,
            deadline.max(0) as u64,
        )
        .map_err(err)?;
        emit!(Opened { mint: a.market.mint, owner: a.owner.key(), side, notional, collateral, price, tok });
        Ok(())
    }

    pub fn close(ctx: Context<Trade>, side: u8, tok: u128, limit_px: u128, deadline: i64) -> Result<()> {
        let a = &mut *ctx.accounts;
        let (now, spot, _) = observe_or_last(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        let o = a.oracle.load()?;
        let v = View { o: &o, now, spot };
        let c = &mut a.config;
        let cfg = c.cfg;
        let out = engine::close(&mut c.bank, &cfg, &mut a.market.m, &mut a.acct.a, &mut a.user.bal, &v, now, side, tok, limit_px, deadline.max(0) as u64)
            .map_err(err)?;
        emit_closed(a.market.mint, a.acct.owner, side, 0, &out);
        Ok(())
    }

    /// Anyone. The keeper's cut goes to the keeper's balance.
    pub fn liquidate(ctx: Context<Keep>, side: u8) -> Result<()> {
        let a = &mut *ctx.accounts;
        let (now, spot) = observe(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        let o = a.oracle.load()?;
        let v = View { o: &o, now, spot };
        let c = &mut a.config;
        let cfg = c.cfg;
        let out = engine::liquidate(&mut c.bank, &cfg, &mut a.market.m, &mut a.acct.a, &mut a.user.bal, &v, now, side).map_err(err)?;
        a.keeper_user.bal.free = a.keeper_user.bal.free.checked_add(out.keeper_cut).ok_or(ShongError::Math)?;
        emit_closed(a.market.mint, a.acct.owner, side, 1, &out);
        Ok(())
    }

    pub fn adl(ctx: Context<Keep>, side: u8) -> Result<()> {
        let a = &mut *ctx.accounts;
        let (now, spot) = observe(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        let o = a.oracle.load()?;
        let v = View { o: &o, now, spot };
        let c = &mut a.config;
        let cfg = c.cfg;
        let out = engine::adl(&mut c.bank, &cfg, &mut a.market.m, &mut a.acct.a, &mut a.user.bal, &v, now, side).map_err(err)?;
        // an ADL changes the open totals: every keeper's pending global scan is now stale
        c.bank.live_epoch += 1;
        emit_closed(a.market.mint, a.acct.owner, side, 2, &out);
        Ok(())
    }

    /// Global ADL, step 1 (any number of transactions): add up the open trader profit of the live markets, passed
    /// as (market, oracle) pairs in strictly ascending market-key order across the whole scan. `start` resets the
    /// keeper's own scan account. A scan is usable for SCAN_SECS and only while the live-market set is unchanged.
    pub fn adl_scan<'info>(ctx: Context<'_, '_, 'info, 'info, AdlScanAccs<'info>>, start: bool) -> Result<()> {
        let now = Clock::get()?.unix_timestamp as u64;
        let bank = ctx.accounts.config.bank;
        let s = &mut ctx.accounts.scan;
        if start {
            s.started = now;
            s.epoch = bank.live_epoch;
            s.vault = bank.vault;
            s.count = 0;
            s.sum = 0;
            s.last = Pubkey::default();
        } else {
            require!(s.started != 0 && now <= s.started + SCAN_SECS && s.epoch == bank.live_epoch, ShongError::BadState);
        }
        let rem = ctx.remaining_accounts;
        require!(!rem.is_empty() && rem.len() % 2 == 0, ShongError::BadAccounts);
        for k in 0..rem.len() / 2 {
            let (mi, oi) = (&rem[2 * k], &rem[2 * k + 1]);
            require!(mi.key() > s.last, ShongError::BadAccounts);
            s.last = mi.key();
            require_keys_eq!(*mi.owner, crate::ID, ShongError::BadAccounts);
            let mk: Account<Market> = Account::try_from(mi)?;
            require_keys_eq!(mi.key(), Pubkey::find_program_address(&[b"market", mk.mint.as_ref()], &crate::ID).0, ShongError::BadAccounts);
            require_keys_eq!(oi.key(), Pubkey::find_program_address(&[b"oracle", mk.mint.as_ref()], &crate::ID).0, ShongError::BadAccounts);
            require!(mk.m.state == engine::ACTIVE || mk.m.state == engine::CLOSE_ONLY, ShongError::BadAccounts);
            let ol: AccountLoader<Oracle> = AccountLoader::try_from(oi)?;
            let o = ol.load()?;
            let v = View { o: &o, now, spot: o.charged_px() };
            let f = engine::Feed::fast(&v).map_err(err)?;
            s.sum = s.sum.checked_add(engine::open_trader_pnl(&mk.m, f).map_err(err)?).ok_or(ShongError::Math)?;
            s.count += 1;
        }
        require!(s.count <= bank.live_markets, ShongError::BadAccounts);
        Ok(())
    }

    /// Global ADL, step 2: deleverage one winner when the scanned total over every live market passes 2 x adl_bps
    /// (VaultPerp.adlGlobal). Needs the keeper's complete, fresh scan (count == live markets, set unchanged, at most
    /// SCAN_SECS old) and consumes it, so each ADL uses a total taken after the previous one.
    pub fn adl_global(ctx: Context<AdlGlobal>, side: u8) -> Result<()> {
        let a = &mut *ctx.accounts;
        let now = Clock::get()?.unix_timestamp as u64;
        {
            let s = &a.scan;
            let b = &a.k.config.bank;
            require!(
                s.started != 0 && now <= s.started + SCAN_SECS && s.epoch == b.live_epoch && s.count == b.live_markets && s.count >= 2,
                ShongError::BadState
            );
        }
        let total = a.scan.sum;
        // against the larger of the vault at scan start and now: winners paid out between chunks can't make a total
        // that includes their old profit look bigger relative to a shrunken vault (Neon review Dec 10 2026)
        {
            let cfg = a.k.config.cfg;
            let v = a.scan.vault.max(a.k.config.bank.vault);
            let bar = sollaunch_math::fp::mul_div_floor(v, cfg.adl_bps as u128 * 2, 10_000).map_err(|_| ShongError::Math)?;
            require!(total > 0 && total as u128 > bar, ShongError::NoAdl);
        }
        a.scan.started = 0;
        a.scan.count = 0;
        let k = &mut a.k;
        let (now, spot) = observe(&k.market, &k.oracle, &k.pool, &k.base_vault, &k.quote_vault)?;
        let o = k.oracle.load()?;
        let v = View { o: &o, now, spot };
        let c = &mut k.config;
        let cfg = c.cfg;
        let out = engine::adl_global(&mut c.bank, &cfg, &mut k.market.m, &mut k.acct.a, &mut k.user.bal, &v, now, side, total).map_err(err)?;
        // invalidate every other keeper's scan: the next global ADL needs a total taken after this one
        c.bank.live_epoch += 1;
        emit_closed(k.market.mint, k.acct.owner, side, 2, &out);
        Ok(())
    }

    pub fn settle(ctx: Context<Keep>, side: u8) -> Result<()> {
        let a = &mut *ctx.accounts;
        let (now, spot, _) = observe_or_last(&a.market, &a.oracle, &a.pool, &a.base_vault, &a.quote_vault)?;
        let o = a.oracle.load()?;
        let v = View { o: &o, now, spot };
        let c = &mut a.config;
        let cfg = c.cfg;
        let out = engine::settle_one(&mut c.bank, &cfg, &mut a.market.m, &mut a.acct.a, &mut a.user.bal, side, &v, now).map_err(err)?;
        emit_closed(a.market.mint, a.acct.owner, side, 3, &out);
        Ok(())
    }
}

// ------------------------------------------------------------------ helpers

fn err(e: EErr) -> Error {
    use EErr::*;
    match e {
        Paused => ShongError::Paused,
        BadParams => ShongError::BadParams,
        NotTighter => ShongError::NotTighter,
        BadState => ShongError::BadState,
        NotEligible => ShongError::NotEligible,
        OracleStale => ShongError::OracleStale,
        MinNotional => ShongError::MinNotional,
        Slippage => ShongError::Slippage,
        Expired => ShongError::Expired,
        CapExceeded => ShongError::CapExceeded,
        Leverage => ShongError::Leverage,
        ProfitCapped => ShongError::ProfitCapped,
        NotLiquidatable => ShongError::NotLiquidatable,
        Insufficient => ShongError::Insufficient,
        NoAdl => ShongError::NoAdl,
        Math => ShongError::Math,
    }
    .into()
}

fn now() -> Result<u64> {
    Ok(Clock::get()?.unix_timestamp.max(0) as u64)
}

fn transfer_in<'info>(sp: &Program<'info, System>, from: &Signer<'info>, bank: &Account<'info, BankVault>, amount: u64) -> Result<()> {
    anchor_lang::system_program::transfer(
        CpiContext::new(sp.to_account_info(), anchor_lang::system_program::Transfer { from: from.to_account_info(), to: bank.to_account_info() }),
        amount,
    )
}

/// Pay out of the bank (program-owned, so the program debits it directly).
fn pay<'info>(bank: &Account<'info, BankVault>, to: &AccountInfo<'info>, amount: u128) -> Result<()> {
    let amount = u64::try_from(amount).map_err(|_| ShongError::Math)?;
    let b = bank.to_account_info();
    let keep = Rent::get()?.minimum_balance(b.data_len());
    require!(b.lamports().saturating_sub(keep) >= amount, ShongError::Insufficient);
    **b.try_borrow_mut_lamports()? -= amount;
    **to.try_borrow_mut_lamports()? += amount;
    Ok(())
}

fn emit_closed(mint: Pubkey, owner: Pubkey, side: u8, kind: u8, o: &Closed) {
    emit!(ClosedEv { mint, owner, side, kind, price: o.price, pnl: o.pnl, payout: o.payout, keeper_cut: o.keeper_cut, bad: o.bad, held: o.held });
}

/// Record the pool in the market's oracle; returns (now, live spot).
fn observe<'info>(
    m: &Account<'info, Market>,
    oracle: &AccountLoader<'info, Oracle>,
    pool: &UncheckedAccount<'info>,
    base_vault: &UncheckedAccount<'info>,
    quote_vault: &UncheckedAccount<'info>,
) -> Result<(u64, u128)> {
    require_keys_eq!(pool.key(), m.pool, ShongError::NotCanonical);
    require_keys_eq!(base_vault.key(), m.base_vault, ShongError::NotCanonical);
    require_keys_eq!(quote_vault.key(), m.quote_vault, ShongError::NotCanonical);
    let (spot, depth) = read_pool(&m.mint, pool, base_vault, quote_vault)?;
    let now = now()?;
    oracle.load_mut()?.update(now, spot, depth).map_err(err)?;
    Ok((now, spot))
}

/// For exits (close, settle) and the stale close-only switch: if the canonical pool can no longer be read (pump changed
/// its layout or closed it), carry on from the oracle's last recorded price instead of locking every position in
/// (audit Dec 9 2026). Returns (now, spot, pool_readable). Wrong pool or vault keys are still refused.
fn observe_or_last<'info>(
    m: &Account<'info, Market>,
    oracle: &AccountLoader<'info, Oracle>,
    pool: &UncheckedAccount<'info>,
    base_vault: &UncheckedAccount<'info>,
    quote_vault: &UncheckedAccount<'info>,
) -> Result<(u64, u128, bool)> {
    require_keys_eq!(pool.key(), m.pool, ShongError::NotCanonical);
    require_keys_eq!(base_vault.key(), m.base_vault, ShongError::NotCanonical);
    require_keys_eq!(quote_vault.key(), m.quote_vault, ShongError::NotCanonical);
    match read_pool(&m.mint, pool, base_vault, quote_vault) {
        Ok((spot, depth)) => {
            let now = now()?;
            oracle.load_mut()?.update(now, spot, depth).map_err(err)?;
            Ok((now, spot, true))
        }
        Err(_) => {
            let o = oracle.load()?;
            Ok((now()?, o.charged_px(), false))
        }
    }
}

/// The coin's canonical PumpSwap pool (index 0, SOL quote), validated, read as (price WAD, effective SOL depth).
fn read_pool(mint: &Pubkey, pool: &AccountInfo, base_vault: &AccountInfo, quote_vault: &AccountInfo) -> Result<(u128, u128)> {
    let (pool_auth, _) = Pubkey::find_program_address(&[b"pool-authority", mint.as_ref()], &PUMP);
    let (pool_key, _) =
        Pubkey::find_program_address(&[b"pool", &0u16.to_le_bytes(), pool_auth.as_ref(), mint.as_ref(), WSOL.as_ref()], &PUMP_AMM);
    require_keys_eq!(pool.key(), pool_key, ShongError::NotCanonical);
    require_keys_eq!(*pool.owner, PUMP_AMM, ShongError::NotCanonical);
    let p = pool.try_borrow_data()?;
    require!(p.len() >= 261 && p[..8] == POOL_DISC, ShongError::NotCanonical);
    let key_at = |o: usize| Pubkey::try_from(&p[o..o + 32]).unwrap();
    require_keys_eq!(key_at(43), *mint, ShongError::NotCanonical);
    require_keys_eq!(key_at(75), WSOL, ShongError::NotCanonical);
    require_keys_eq!(key_at(139), base_vault.key(), ShongError::NotCanonical);
    require_keys_eq!(key_at(171), quote_vault.key(), ShongError::NotCanonical);
    let virt = i128::from_le_bytes(p[245..261].try_into().unwrap());
    let base = token_amount(base_vault)?;
    let quote = token_amount(quote_vault)?;
    spot_from_reserves(base, quote, virt).map_err(err)
}

fn token_amount(a: &AccountInfo) -> Result<u64> {
    require!(*a.owner == TOKEN || *a.owner == TOKEN_2022, ShongError::NotCanonical);
    let d = a.try_borrow_data()?;
    require!(d.len() >= 72, ShongError::NotCanonical);
    Ok(u64::from_le_bytes(d[64..72].try_into().unwrap()))
}

/// pump create_v2 data, built here so no caller can change it: name, symbol, uri, creator = our PDA,
/// is_mayhem_mode = false, is_cashback_enabled = Some(false)-style false, creator_fee_bps = 0 (pump default),
/// is_holder_reward = false (holder rewards would hand the creator role to pump).
fn create_v2_data(name: &str, symbol: &str, uri: &str, creator: &Pubkey) -> Result<Vec<u8>> {
    let mut d = CREATE_V2.to_vec();
    name.serialize(&mut d)?;
    symbol.serialize(&mut d)?;
    uri.serialize(&mut d)?;
    creator.serialize(&mut d)?;
    false.serialize(&mut d)?; // is_mayhem_mode
    false.serialize(&mut d)?; // is_cashback_enabled (OptionBool)
    0u64.serialize(&mut d)?; // creator_fee_bps (OptionU64)
    false.serialize(&mut d)?; // is_holder_reward (OptionBool)
    Ok(d)
}

/// `sign_at`: the one account index our PDA signs as (None: it signs nothing). Signer flags the caller set elsewhere are
/// kept (they are real signatures from the transaction).
fn cpi_ix(program_id: Pubkey, accs: &[AccountInfo], sign_at: Option<usize>, data: Vec<u8>) -> Instruction {
    Instruction {
        program_id,
        accounts: accs
            .iter()
            .enumerate()
            .map(|(i, a)| AccountMeta { pubkey: a.key(), is_signer: a.is_signer || sign_at == Some(i), is_writable: a.is_writable })
            .collect(),
        data,
    }
}

// ------------------------------------------------------------------ accounts

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub first_launcher: Pubkey,
    pub first_mint: Pubkey,
    pub first_min_age: u32,
    pub split: Split,
    /// built with the `localnet` feature (local demo chain only)
    pub localnet: bool,
    pub paused: bool,
    pub launches_paused: bool,
    pub bank_bump: u8,
    pub creator_bump: u8,
    pub cfg: Cfg,
    pub bank: Bank,
}

/// How pump's creator fee on our coins is shared: the launching dev, the coin's vault share, the treasury.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq, InitSpace)]
pub struct Split {
    pub dev_bps: u16,
    pub fund_bps: u16,
    pub treasury_bps: u16,
}

impl Split {
    pub fn check(&self) -> Result<()> {
        require!(
            self.dev_bps as u32 + self.fund_bps as u32 + self.treasury_bps as u32 == 10_000,
            ShongError::BadParams
        );
        Ok(())
    }
}

/// Stage 2 of the progressive split: `reward` bps more for the creator, taken from the vault share (at most all of it).
pub fn stage2_of(s1: Split, reward: u16) -> Split {
    let r = reward.min(s1.fund_bps);
    Split { dev_bps: s1.dev_bps + r, fund_bps: s1.fund_bps - r, treasury_bps: s1.treasury_bps }
}

fn apply(s: Split, x: u64) -> (u64, u64, u64) {
    let d = (x as u128 * s.dev_bps as u128 / 10_000) as u64;
    let t = (x as u128 * s.treasury_bps as u128 / 10_000) as u64;
    (d, x - d - t, t) // rounding goes to the vault
}

/// How `amt` lamports in a coin's pot are paid out: (creator, vault, treasury). Stage 1 until the coin's vault total
/// `to_vault` reaches `threshold`, stage 2 after; a payment that crosses it is split at the point where it does.
pub fn pot_split(s1: Split, s2: Split, threshold: u64, to_vault: u64, amt: u64) -> (u64, u64, u64) {
    let mut a1 = 0u64;
    if to_vault < threshold {
        a1 = if s1.fund_bps == 0 {
            amt
        } else {
            let need = (threshold - to_vault) as u128;
            let fb = s1.fund_bps as u128;
            ((need * 10_000 + fb - 1) / fb).min(amt as u128) as u64
        };
    }
    let (d1, v1, t1) = apply(s1, a1);
    let (d2, v2, t2) = apply(s2, amt - a1);
    (d1 + d2, v1 + v2, t1 + t2)
}

/// A coin's creator-fee vault share lands here (pump pays it), until swept into the vault.
#[account]
#[derive(InitSpace)]
pub struct MarketFund {
    pub mint: Pubkey,
}

/// Coins launched from the progressive-split version on: pump pays the coin's whole creator fee here, and `sweep_pot`
/// pays it out (creator / vault / treasury) by stage. The terms are fixed at launch.
#[account]
#[derive(InitSpace)]
pub struct CoinPot {
    pub mint: Pubkey,
    pub stage1: Split,
    pub stage2: Split,
    /// lamports this coin's fees must put into the vault before stage 2
    pub threshold: u64,
    /// running totals paid out of this pot
    pub to_vault: u64,
    pub to_dev: u64,
    pub to_treasury: u64,
}

/// Holds every lamport the books count.
#[account]
#[derive(InitSpace)]
pub struct BankVault {}

/// Receives the launchpad's creator-fee cut from pump.
#[account]
#[derive(InitSpace)]
pub struct Treasury {
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct LaunchRecord {
    pub mint: Pubkey,
    pub launcher: Pubkey,
    pub launched_at: u64,
    pub min_age: u32,
    pub first: bool,
    pub split: Split,
}

#[account]
#[derive(InitSpace)]
pub struct DevPayout {
    pub mint: Pubkey,
    pub dev: Pubkey,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Market {
    pub mint: Pubkey,
    pub pool: Pubkey,
    pub base_vault: Pubkey,
    pub quote_vault: Pubkey,
    pub m: Mkt,
}

#[account]
#[derive(InitSpace)]
pub struct User {
    pub owner: Pubkey,
    pub bal: Bal,
}

#[account]
#[derive(InitSpace)]
pub struct PosAcct {
    pub mint: Pubkey,
    pub owner: Pubkey,
    pub a: EAcct,
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(init, payer = admin, space = 8 + BankVault::INIT_SPACE, seeds = [b"bank"], bump)]
    pub bank: Account<'info, BankVault>,
    #[account(init, payer = admin, space = 8 + Treasury::INIT_SPACE, seeds = [b"treasury"], bump)]
    pub treasury: Account<'info, Treasury>,
    /// CHECK: the creator PDA (only its bump is stored)
    #[account(seeds = [CREATOR_SEED], bump)]
    pub creator: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    /// only the program's upgrade authority may initialize, so nobody can front-run the deploy and become admin
    pub program: Program<'info, crate::program::ShongPump>,
    #[account(
        constraint = program.programdata_address()? == Some(program_data.key()) @ ShongError::BadAccounts,
        constraint = program_data.upgrade_authority_address == Some(admin.key()) @ ShongError::BadAccounts,
    )]
    pub program_data: Account<'info, ProgramData>,
}

#[derive(Accounts)]
pub struct Admin<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump, has_one = admin)]
    pub config: Account<'info, Config>,
}

#[derive(Accounts)]
pub struct AdminPay<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump, has_one = admin)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    /// CHECK: any destination the admin chooses, except our own books (the bank or the config)
    #[account(mut, constraint = to.key() != bank.key() && to.key() != config.key() @ ShongError::BadAccounts)]
    pub to: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct AdminTreasury<'info> {
    pub admin: Signer<'info>,
    #[account(seeds = [b"config"], bump, has_one = admin)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"treasury"], bump = treasury.bump)]
    pub treasury: Account<'info, Treasury>,
    /// CHECK: any destination the admin chooses
    #[account(mut)]
    pub to: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct AdminMarket<'info> {
    pub admin: Signer<'info>,
    #[account(seeds = [b"config"], bump, has_one = admin)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
}

#[derive(Accounts)]
pub struct Launch<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: the new coin's mint (signs; pump creates it)
    #[account(mut, signer)]
    pub mint: UncheckedAccount<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    /// CHECK: our creator PDA (signs pump's create and fee-sharing setup)
    #[account(mut, seeds = [CREATOR_SEED], bump = config.creator_bump)]
    pub creator: UncheckedAccount<'info>,
    #[account(seeds = [b"treasury"], bump = treasury.bump)]
    pub treasury: Account<'info, Treasury>,
    #[account(init, payer = payer, space = 8 + LaunchRecord::INIT_SPACE, seeds = [b"launch", mint.key().as_ref()], bump)]
    pub launch: Account<'info, LaunchRecord>,
    #[account(init, payer = payer, space = 8 + DevPayout::INIT_SPACE, seeds = [b"dev_payout", mint.key().as_ref()], bump)]
    pub dev_payout: Account<'info, DevPayout>,
    #[account(init, payer = payer, space = 8 + CoinPot::INIT_SPACE, seeds = [b"pot", mint.key().as_ref()], bump)]
    pub pot: Account<'info, CoinPot>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SweepFund<'info> {
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
    #[account(mut, seeds = [b"fund", market.mint.as_ref()], bump)]
    pub fund: Account<'info, MarketFund>,
}

#[derive(Accounts)]
pub struct SweepFundUnlisted<'info> {
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    /// the coin was launched through us (its record names the mint)
    #[account(seeds = [b"launch", launch.mint.as_ref()], bump)]
    pub launch: Account<'info, LaunchRecord>,
    /// CHECK: the coin's market address; must be empty (no market yet), checked in the instruction
    #[account(seeds = [b"market", launch.mint.as_ref()], bump)]
    pub market: UncheckedAccount<'info>,
    #[account(mut, seeds = [b"fund", launch.mint.as_ref()], bump)]
    pub fund: Account<'info, MarketFund>,
}

#[derive(Accounts)]
pub struct SweepPot<'info> {
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    #[account(mut, seeds = [b"pot", pot.mint.as_ref()], bump)]
    pub pot: Account<'info, CoinPot>,
    #[account(mut, seeds = [b"dev_payout", pot.mint.as_ref()], bump = dev_payout.bump)]
    pub dev_payout: Account<'info, DevPayout>,
    #[account(mut, seeds = [b"treasury"], bump = treasury.bump)]
    pub treasury: Account<'info, Treasury>,
}

#[derive(Accounts)]
pub struct DevOnly<'info> {
    #[account(mut)]
    pub dev: Signer<'info>,
    #[account(mut, seeds = [b"dev_payout", dev_payout.mint.as_ref()], bump = dev_payout.bump, has_one = dev)]
    pub dev_payout: Account<'info, DevPayout>,
}

#[derive(Accounts)]
pub struct InitMarket<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: the coin; must have been launched through us
    pub mint: UncheckedAccount<'info>,
    #[account(seeds = [b"launch", mint.key().as_ref()], bump)]
    pub launch: Account<'info, LaunchRecord>,
    #[account(init, payer = payer, space = 8 + Market::INIT_SPACE, seeds = [b"market", mint.key().as_ref()], bump)]
    pub market: Account<'info, Market>,
    #[account(init, payer = payer, space = Oracle::SIZE, seeds = [b"oracle", mint.key().as_ref()], bump)]
    pub oracle: AccountLoader<'info, Oracle>,
    /// CHECK: validated in read_pool (canonical derivation, owner, discriminator, mint, WSOL, vaults)
    pub pool: UncheckedAccount<'info>,
    /// CHECK: validated against the pool
    pub base_vault: UncheckedAccount<'info>,
    /// CHECK: validated against the pool
    pub quote_vault: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Crank<'info> {
    #[account(seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
    #[account(mut, seeds = [b"oracle", market.mint.as_ref()], bump)]
    pub oracle: AccountLoader<'info, Oracle>,
    /// CHECK: checked against the market
    pub pool: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub base_vault: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub quote_vault: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct MarketOp<'info> {
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(seeds = [b"launch", market.mint.as_ref()], bump)]
    pub launch: Account<'info, LaunchRecord>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
    #[account(mut, seeds = [b"oracle", market.mint.as_ref()], bump)]
    pub oracle: AccountLoader<'info, Oracle>,
    /// CHECK: checked against the market
    pub pool: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub base_vault: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub quote_vault: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct FinishSettlement<'info> {
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
}

#[derive(Accounts)]
pub struct UserMoney<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    #[account(init_if_needed, payer = owner, space = 8 + User::INIT_SPACE, seeds = [b"user", owner.key().as_ref()], bump,
        constraint = user.owner == owner.key() || user.owner == Pubkey::default() @ ShongError::BadAccounts)]
    pub user: Account<'info, User>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Fund<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct FundMarket<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"bank"], bump = config.bank_bump)]
    pub bank: Account<'info, BankVault>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct ClaimOwed<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"user", owner.key().as_ref()], bump, has_one = owner)]
    pub user: Account<'info, User>,
}

/// The trader's own position in one market.
#[derive(Accounts)]
pub struct Trade<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
    #[account(mut, seeds = [b"oracle", market.mint.as_ref()], bump)]
    pub oracle: AccountLoader<'info, Oracle>,
    #[account(mut, seeds = [b"user", owner.key().as_ref()], bump, has_one = owner)]
    pub user: Account<'info, User>,
    #[account(init_if_needed, payer = owner, space = 8 + PosAcct::INIT_SPACE, seeds = [b"acct", market.mint.as_ref(), owner.key().as_ref()], bump,
        constraint = (acct.owner == owner.key() && acct.mint == market.mint) || acct.owner == Pubkey::default() @ ShongError::BadAccounts)]
    pub acct: Account<'info, PosAcct>,
    /// CHECK: checked against the market
    pub pool: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub base_vault: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub quote_vault: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// A keeper acting on someone else's position (liquidate / adl / settle).
#[derive(Accounts)]
pub struct Keep<'info> {
    pub keeper: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"market", market.mint.as_ref()], bump)]
    pub market: Account<'info, Market>,
    #[account(mut, seeds = [b"oracle", market.mint.as_ref()], bump)]
    pub oracle: AccountLoader<'info, Oracle>,
    #[account(mut, seeds = [b"user", acct.owner.as_ref()], bump)]
    pub user: Account<'info, User>,
    #[account(mut, seeds = [b"acct", market.mint.as_ref(), acct.owner.as_ref()], bump)]
    pub acct: Account<'info, PosAcct>,
    /// the keeper's own balance (receives the liquidation cut); must differ from the position owner's
    #[account(mut, seeds = [b"user", keeper.key().as_ref()], bump, constraint = keeper_user.key() != user.key() @ ShongError::BadAccounts)]
    pub keeper_user: Account<'info, User>,
    /// CHECK: checked against the market
    pub pool: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub base_vault: UncheckedAccount<'info>,
    /// CHECK: checked against the market
    pub quote_vault: UncheckedAccount<'info>,
}

/// A keeper's running global-ADL total (see adl_scan / adl_global)
#[account]
#[derive(InitSpace)]
pub struct AdlScan {
    pub started: u64,
    pub epoch: u64,
    pub count: u64,
    pub sum: i128,
    pub last: Pubkey,
    /// the vault when the scan started
    pub vault: u128,
}
/// short, so positions closing or prices moving between scan chunks (which the epoch does not track) can only skew a
/// total over seconds (Neon review Dec 10 2026: residual, bounded to an early ADL at full payout, never a loss)
pub const SCAN_SECS: u64 = 10;

#[derive(Accounts)]
pub struct AdlScanAccs<'info> {
    #[account(mut)]
    pub keeper: Signer<'info>,
    #[account(seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    #[account(init_if_needed, payer = keeper, space = 8 + AdlScan::INIT_SPACE, seeds = [b"adl_scan", keeper.key().as_ref()], bump)]
    pub scan: Account<'info, AdlScan>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct AdlGlobal<'info> {
    pub k: Keep<'info>,
    #[account(mut, seeds = [b"adl_scan", k.keeper.key().as_ref()], bump)]
    pub scan: Account<'info, AdlScan>,
}

// ------------------------------------------------------------------ events & errors

#[event]
pub struct Launched {
    pub mint: Pubkey,
    pub launcher: Pubkey,
    pub dev: Pubkey,
    pub first: bool,
}

#[event]
pub struct PotSwept {
    pub mint: Pubkey,
    pub to_dev: u64,
    pub to_vault: u64,
    pub to_treasury: u64,
    /// this coin's vault total after the sweep (stage 2 from POT_THRESHOLD)
    pub vault_total: u64,
}

#[event]
pub struct Swept {
    pub mint: Pubkey,
    pub amount: u64,
}

#[event]
pub struct Opened {
    pub mint: Pubkey,
    pub owner: Pubkey,
    pub side: u8,
    pub notional: u64,
    pub collateral: u64,
    pub price: u128,
    pub tok: u128,
}

/// kind: 0 close, 1 liquidation, 2 ADL, 3 settlement
#[event]
pub struct ClosedEv {
    pub mint: Pubkey,
    pub owner: Pubkey,
    pub side: u8,
    pub kind: u8,
    pub price: u128,
    pub pnl: i128,
    pub payout: u128,
    pub keeper_cut: u128,
    pub bad: u128,
    pub held: u128,
}

#[error_code]
pub enum ShongError {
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
    NotCanonical,
    BadAccounts,
    BadCreate,
    NotFirstLauncher,
}
