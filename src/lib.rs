use anyhow::{ensure, Context, Result};
use primitive_types::U256;

/// Uniswap V2 exact-in quote using integer arithmetic, with 30 bps fee.
pub fn v2_out(amount: u128, reserve_in: u128, reserve_out: u128) -> Result<u128> {
    ensure!(amount > 0 && reserve_in > 0 && reserve_out > 0, "empty input or pool");
    let effective = U256::from(amount).checked_mul(U256::from(997u64)).context("amount overflow")?;
    let numerator = effective.checked_mul(U256::from(reserve_out)).context("numerator overflow")?;
    let denominator = U256::from(reserve_in).checked_mul(U256::from(1000u64)).and_then(|v| v.checked_add(effective)).context("denominator overflow")?;
    let result = numerator / denominator;
    ensure!(result <= U256::from(u128::MAX), "output overflow");
    Ok(result.low_u128())
}

/// Conservative fee rounding; all values are integer USDC micro-units.
pub fn net(amount: u128, returned: u128, bps: u128, costs: u128) -> Result<i128> {
    ensure!(bps <= 10_000, "invalid premium");
    let fee = amount.checked_mul(bps).and_then(|v| v.checked_add(9999)).context("fee overflow")? / 10_000;
    let total = amount.checked_add(fee).and_then(|v| v.checked_add(costs)).context("cost overflow")?;
    Ok(i128::try_from(returned)? - i128::try_from(total)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn exact_quote() { assert_eq!(v2_out(1000, 10000, 20000).unwrap(), 1813); }
    #[test] fn empty_rejected() { assert!(v2_out(1, 0, 100).is_err()); }
    #[test] fn overflow_rejected() { assert!(v2_out(u128::MAX, 1, u128::MAX).is_err()); }
    #[test] fn wide_intermediate() { let n=10u128.pow(22); let out=v2_out(n, n, n).unwrap(); assert_eq!(out, 4992488733099649474211); }
    #[test] fn net_profit() { assert_eq!(net(1_000_000, 1_003_000, 5, 1000).unwrap(), 1500); }
    #[test] fn net_loss() { assert_eq!(net(1_000_000, 1_000_000, 5, 1000).unwrap(), -1500); }
    #[test] fn fee_rounding() { assert_eq!(net(1, 1, 5, 0).unwrap(), -1); }
    #[test] fn invalid_fee() { assert!(net(1, 1, 10001, 0).is_err()); }
}
