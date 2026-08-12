use std::collections::BTreeMap;

use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Result, bail};

use super::math::get_tick_at_sqrt_price;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolKey {
    pub currency0: Address,
    pub currency1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
}

impl PoolKey {
    #[must_use]
    pub fn id(&self) -> B256 {
        keccak256(self.abi_encode())
    }

    #[must_use]
    pub fn abi_encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160);
        push_address(&mut out, self.currency0);
        push_address(&mut out, self.currency1);
        push_u256(&mut out, U256::from(self.fee));
        push_i24(&mut out, self.tick_spacing);
        push_address(&mut out, self.hooks);
        out
    }

    pub fn validate(&self) -> Result<()> {
        if self.currency0 >= self.currency1 {
            bail!("PoolKey currencies are not strictly ordered");
        }
        if self.fee >= 1_000_000 {
            bail!("pool fee is unsupported or consumes the entire input");
        }
        if self.tick_spacing <= 0 || self.tick_spacing > i32::from(i16::MAX) {
            bail!("invalid tick spacing");
        }
        Ok(())
    }

    pub fn buy_direction(&self, target: Address, quotes: &[Address]) -> Result<BuyDirection> {
        let is_quote = |address| quotes.contains(&address);
        if self.currency0 == target && is_quote(self.currency1) {
            Ok(BuyDirection {
                zero_for_one: false,
                quote: self.currency1,
                target_is_currency0: true,
            })
        } else if self.currency1 == target && is_quote(self.currency0) {
            Ok(BuyDirection {
                zero_for_one: true,
                quote: self.currency0,
                target_is_currency0: false,
            })
        } else {
            bail!("pool is not target paired with an allowed quote asset")
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuyDirection {
    pub zero_for_one: bool,
    pub quote: Address,
    pub target_is_currency0: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TickInfo {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
}

#[derive(Clone, Debug)]
pub struct PoolState {
    pub key: PoolKey,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub lp_fee: u32,
    pub protocol_fee: u32,
    pub ticks: BTreeMap<i32, TickInfo>,
}

impl PoolState {
    pub fn initialized(key: PoolKey, sqrt_price_x96: U256) -> Result<Self> {
        key.validate()?;
        let tick = get_tick_at_sqrt_price(sqrt_price_x96)?;
        let lp_fee = key.fee;
        Ok(Self {
            key,
            sqrt_price_x96,
            tick,
            liquidity: 0,
            lp_fee,
            protocol_fee: 0,
            ticks: BTreeMap::new(),
        })
    }

    pub fn add_position(&mut self, lower: i32, upper: i32, liquidity: u128) -> Result<()> {
        if liquidity == 0 || lower >= upper {
            bail!("invalid liquidity position");
        }
        if lower % self.key.tick_spacing != 0 || upper % self.key.tick_spacing != 0 {
            bail!("position ticks are not aligned to tick spacing");
        }
        update_tick(
            &mut self.ticks,
            lower,
            liquidity,
            i128::try_from(liquidity)?,
        );
        update_tick(
            &mut self.ticks,
            upper,
            liquidity,
            -i128::try_from(liquidity)?,
        );
        if lower <= self.tick && self.tick < upper {
            self.liquidity = self
                .liquidity
                .checked_add(liquidity)
                .ok_or_else(|| anyhow::anyhow!("active liquidity overflow"))?;
        }
        Ok(())
    }

    #[must_use]
    pub fn total_fee(&self, zero_for_one: bool) -> u32 {
        let protocol = if zero_for_one {
            self.protocol_fee & 0x0fff
        } else {
            self.protocol_fee >> 12
        };
        if protocol == 0 {
            self.lp_fee
        } else {
            let protocol_fee = (u64::from(self.lp_fee) * u64::from(protocol)).div_ceil(1_000_000);
            self.lp_fee
                .saturating_add(u32::try_from(protocol_fee).unwrap_or(u32::MAX))
        }
    }
}

fn update_tick(ticks: &mut BTreeMap<i32, TickInfo>, tick: i32, gross: u128, net: i128) {
    let info = ticks.entry(tick).or_default();
    info.liquidity_gross = info.liquidity_gross.saturating_add(gross);
    info.liquidity_net = info.liquidity_net.saturating_add(net);
}

pub(crate) fn push_address(out: &mut Vec<u8>, address: Address) {
    out.extend_from_slice(&[0_u8; 12]);
    out.extend_from_slice(address.as_slice());
}

pub(crate) fn push_u256(out: &mut Vec<u8>, value: U256) {
    out.extend_from_slice(&value.to_be_bytes::<32>());
}

pub(crate) fn push_i24(out: &mut Vec<u8>, value: i32) {
    let fill = if value < 0 { 0xff } else { 0 };
    out.extend_from_slice(&[fill; 29]);
    let raw = value.to_be_bytes();
    out.extend_from_slice(&raw[1..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_swap_direction() {
        let target = Address::with_last_byte(2);
        let quote = Address::with_last_byte(1);
        let key = PoolKey {
            currency0: quote,
            currency1: target,
            fee: 3000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        };
        let direction = key.buy_direction(target, &[quote]).unwrap();
        assert!(direction.zero_for_one);
        assert!(!direction.target_is_currency0);
    }

    #[test]
    fn pool_id_is_stable() {
        let key = PoolKey {
            currency0: Address::ZERO,
            currency1: Address::with_last_byte(1),
            fee: 500,
            tick_spacing: 10,
            hooks: Address::ZERO,
        };
        assert_eq!(key.id(), keccak256(key.abi_encode()));
    }
}
