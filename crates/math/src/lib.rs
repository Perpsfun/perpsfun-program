//! Shared fixed-point math for the perps launchpad (CLAUDE.md section 3).
//! Used by the on-chain program and the backtest, so both run the exact same arithmetic.
//! Rule: every rounding goes against the trader and in favour of solvency.

pub mod claims;
pub mod fp;
pub mod funding;
pub mod ledger;
pub mod margin;
pub mod oracle;
pub mod vamm;
pub mod vperp;

pub use fp::{MathError, Result, BPS, U256, WAD};
