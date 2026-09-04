use std::collections::BTreeMap;

use alloy_primitives::{Address, U256};
use anyhow::{Result, bail};

use crate::v4::math::get_tick_at_sqrt_price;

/// Sorted Uniswap V3 pool identity: `token0 < token1`, fee in hundredths of a bip.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct V3PoolKey {
    pub token0: Address,
    pub token1: Address,
    pub fee: u32,
}

impl V3PoolKey {
    pub fn new(token_a: Address, token_b: Address, fee: u32) -> Result<Self> {
        if token_a == token_b {
            bail!("V3 pool tokens must differ");
        }
        let (token0, token1) = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        let key = Self {
            token0,
            token1,
            fee,
        };
        key.validate()?;
        Ok(key)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_identity()?;
        tick_spacing_for_fee(self.fee)?;
        Ok(())
    }

    pub fn new_with_tick_spacing(
        token_a: Address,
        token_b: Address,
        fee: u32,
        tick_spacing: i32,
    ) -> Result<Self> {
        if token_a == token_b {
            bail!("V3 pool tokens must differ");
        }
        let (token0, token1) = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        let key = Self {
            token0,
            token1,
            fee,
        };
        key.validate_identity()?;
        if tick_spacing <= 0 || tick_spacing > crate::v4::math::MAX_TICK {
            bail!("invalid V3 tick spacing {tick_spacing}");
        }
        Ok(key)
    }

    fn validate_identity(&self) -> Result<()> {
        if self.token0 >= self.token1 {
            bail!("V3 pool tokens are not strictly ordered");
        }
        if self.fee >= 1_000_000 {
            bail!("V3 fee must be below one million pips");
        }
        Ok(())
    }

    #[must_use]
    pub fn tick_spacing(&self) -> i32 {
        tick_spacing_for_fee(self.fee).expect("validated fee tier")
    }

    pub fn buy_direction(&self, target: Address, quotes: &[Address]) -> Result<BuyDirection> {
        let is_quote = |address| quotes.contains(&address);
        if self.token0 == target && is_quote(self.token1) {
            Ok(BuyDirection {
                zero_for_one: false,
                quote: self.token1,
                target_is_token0: true,
            })
        } else if self.token1 == target && is_quote(self.token0) {
            Ok(BuyDirection {
                zero_for_one: true,
                quote: self.token0,
                target_is_token0: false,
            })
        } else {
            bail!("pool is not target paired with an allowed quote asset")
        }
    }
}

/// MVP fee → tickSpacing table used by Uniswap V3.
pub fn tick_spacing_for_fee(fee: u32) -> Result<i32> {
    match fee {
        100 => Ok(1),
        500 => Ok(10),
        3_000 => Ok(60),
        10_000 => Ok(200),
        _ => bail!("unsupported V3 fee tier {fee}"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuyDirection {
    pub zero_for_one: bool,
    pub quote: Address,
    pub target_is_token0: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TickInfo {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
}

/// Concentrated-liquidity pool snapshot for V3 (no hooks / no protocol fee).
#[derive(Clone, Debug)]
pub struct V3PoolState {
    pub key: V3PoolKey,
    pub tick_spacing: i32,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub ticks: BTreeMap<i32, TickInfo>,
}

impl V3PoolState {
    pub fn initialized(key: V3PoolKey, sqrt_price_x96: U256) -> Result<Self> {
        key.validate()?;
        Self::initialized_with_tick_spacing(key, sqrt_price_x96, key.tick_spacing())
    }

    pub fn initialized_with_tick_spacing(
        key: V3PoolKey,
        sqrt_price_x96: U256,
        tick_spacing: i32,
    ) -> Result<Self> {
        if tick_spacing <= 0 || tick_spacing > crate::v4::math::MAX_TICK {
            bail!("invalid V3 tick spacing {tick_spacing}");
        }
        let tick = get_tick_at_sqrt_price(sqrt_price_x96)?;
        Ok(Self {
            tick_spacing,
            key,
            sqrt_price_x96,
            tick,
            liquidity: 0,
            ticks: BTreeMap::new(),
        })
    }

    /// LP fee in pips; protocol fee is always zero on this path.
    #[must_use]
    pub fn lp_fee(&self) -> u32 {
        self.key.fee
    }

    pub fn add_position(&mut self, lower: i32, upper: i32, liquidity: u128) -> Result<()> {
        if liquidity == 0 || lower >= upper {
            bail!("invalid liquidity position");
        }
        if lower % self.tick_spacing != 0 || upper % self.tick_spacing != 0 {
            bail!("position ticks are not aligned to tick spacing");
        }
        let delta = i128::try_from(liquidity)?;
        let lower_info = checked_add_tick(self.ticks.get(&lower), liquidity, delta)?;
        let upper_info = checked_add_tick(self.ticks.get(&upper), liquidity, -delta)?;
        let active_liquidity = if lower <= self.tick && self.tick < upper {
            self.liquidity
                .checked_add(liquidity)
                .ok_or_else(|| anyhow::anyhow!("active liquidity overflow"))?
        } else {
            self.liquidity
        };
        self.ticks.insert(lower, lower_info);
        self.ticks.insert(upper, upper_info);
        self.liquidity = active_liquidity;
        Ok(())
    }

    pub fn remove_position(&mut self, lower: i32, upper: i32, liquidity: u128) -> Result<()> {
        if liquidity == 0 || lower >= upper {
            bail!("invalid liquidity position removal");
        }
        if lower % self.tick_spacing != 0 || upper % self.tick_spacing != 0 {
            bail!("position ticks are not aligned to tick spacing");
        }
        let delta = i128::try_from(liquidity)?;
        let lower_info = checked_remove_tick(self.ticks.get(&lower), liquidity, delta)?;
        let upper_info = checked_remove_tick(self.ticks.get(&upper), liquidity, -delta)?;
        let active_liquidity = if lower <= self.tick && self.tick < upper {
            self.liquidity
                .checked_sub(liquidity)
                .ok_or_else(|| anyhow::anyhow!("active liquidity removal underflow"))?
        } else {
            self.liquidity
        };
        self.ticks.insert(lower, lower_info);
        self.ticks.insert(upper, upper_info);
        self.liquidity = active_liquidity;
        for tick in [lower, upper] {
            if self
                .ticks
                .get(&tick)
                .is_some_and(|info| info.liquidity_gross == 0)
            {
                self.ticks.remove(&tick);
            }
        }
        Ok(())
    }

    pub fn apply_observed_swap(
        &mut self,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    ) -> Result<()> {
        let derived = get_tick_at_sqrt_price(sqrt_price_x96)?;
        if tick != derived && tick != derived.saturating_sub(1) {
            bail!("observed V3 swap tick is inconsistent with sqrtPriceX96");
        }
        self.sqrt_price_x96 = sqrt_price_x96;
        self.liquidity = liquidity;
        self.tick = tick;
        Ok(())
    }
}

fn checked_add_tick(current: Option<&TickInfo>, gross: u128, net: i128) -> Result<TickInfo> {
    let current = current.copied().unwrap_or_default();
    Ok(TickInfo {
        liquidity_gross: current
            .liquidity_gross
            .checked_add(gross)
            .ok_or_else(|| anyhow::anyhow!("tick gross liquidity overflow"))?,
        liquidity_net: current
            .liquidity_net
            .checked_add(net)
            .ok_or_else(|| anyhow::anyhow!("tick net liquidity overflow"))?,
    })
}

fn checked_remove_tick(current: Option<&TickInfo>, gross: u128, net: i128) -> Result<TickInfo> {
    let current = current
        .copied()
        .ok_or_else(|| anyhow::anyhow!("liquidity removal references an unknown tick"))?;
    Ok(TickInfo {
        liquidity_gross: current
            .liquidity_gross
            .checked_sub(gross)
            .ok_or_else(|| anyhow::anyhow!("tick gross liquidity removal underflow"))?,
        liquidity_net: current
            .liquidity_net
            .checked_sub(net)
            .ok_or_else(|| anyhow::anyhow!("tick net liquidity removal underflow"))?,
    })
}

#[cfg(test)]
pub(crate) fn push_address(out: &mut Vec<u8>, address: Address) {
    out.extend_from_slice(&[0_u8; 12]);
    out.extend_from_slice(address.as_slice());
}

#[cfg(test)]
pub(crate) fn push_u256(out: &mut Vec<u8>, value: U256) {
    out.extend_from_slice(&value.to_be_bytes::<32>());
}

#[cfg(test)]
pub(crate) fn push_i24(out: &mut Vec<u8>, value: i32) {
    let fill = if value < 0 { 0xff } else { 0 };
    out.extend_from_slice(&[fill; 29]);
    let raw = value.to_be_bytes();
    out.extend_from_slice(&raw[1..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v4::math::q96;

    #[test]
    fn fee_tick_spacing_table() {
        assert_eq!(tick_spacing_for_fee(100).unwrap(), 1);
        assert_eq!(tick_spacing_for_fee(500).unwrap(), 10);
        assert_eq!(tick_spacing_for_fee(3_000).unwrap(), 60);
        assert_eq!(tick_spacing_for_fee(10_000).unwrap(), 200);
        assert!(tick_spacing_for_fee(123).is_err());
    }

    #[test]
    fn derives_swap_direction_for_weth_quote() {
        let weth = Address::with_last_byte(1);
        let target = Address::with_last_byte(2);
        let key = V3PoolKey::new(weth, target, 3_000).unwrap();
        let direction = key.buy_direction(target, &[weth]).unwrap();
        assert!(direction.zero_for_one);
        assert!(!direction.target_is_token0);
    }

    #[test]
    fn add_position_activates_in_range_liquidity() {
        let key = V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), 3_000).unwrap();
        let mut pool = V3PoolState::initialized(key, q96()).unwrap();
        pool.add_position(-60, 60, 1_000).unwrap();
        assert_eq!(pool.liquidity, 1_000);
    }

    #[test]
    fn removes_position_with_checked_accounting() {
        let key = V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), 3_000).unwrap();
        let mut pool = V3PoolState::initialized(key, q96()).unwrap();
        pool.add_position(-60, 60, 1_000).unwrap();
        pool.remove_position(-60, 60, 400).unwrap();
        assert_eq!(pool.liquidity, 600);
        assert_eq!(pool.ticks[&-60].liquidity_gross, 600);
        assert!(pool.remove_position(-60, 60, 601).is_err());
    }

    #[test]
    fn failed_position_update_is_atomic() {
        let key = V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), 3_000).unwrap();
        let mut pool = V3PoolState::initialized(key, q96()).unwrap();
        pool.add_position(-60, 60, 1_000).unwrap();
        pool.ticks.get_mut(&60).unwrap().liquidity_gross = 300;
        let before_ticks = pool.ticks.clone();
        let before_liquidity = pool.liquidity;

        assert!(pool.remove_position(-60, 60, 400).is_err());
        assert_eq!(pool.ticks, before_ticks);
        assert_eq!(pool.liquidity, before_liquidity);
    }
}
