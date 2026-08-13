use std::{env, str::FromStr};

use alloy_primitives::{Address, B256, keccak256};
use anyhow::{Context, Result, bail};

const BEFORE_SWAP_FLAG: u16 = 1 << 7;
const AFTER_SWAP_FLAG: u16 = 1 << 6;
const BEFORE_SWAP_RETURNS_DELTA_FLAG: u16 = 1 << 3;
const AFTER_SWAP_RETURNS_DELTA_FLAG: u16 = 1 << 2;
const ALL_HOOK_MASK: u16 = (1 << 14) - 1;

#[derive(Clone, Debug)]
pub struct HookPolicy {
    pub address: Option<Address>,
    pub expected_codehash: B256,
    pub buy_data: Vec<u8>,
    pub sell_data: Vec<u8>,
}

impl HookPolicy {
    pub fn load() -> Result<Self> {
        let address = optional("HOOK_ADDRESS")
            .map(|value| Address::from_str(&value).context("invalid HOOK_ADDRESS"))
            .transpose()?;
        let codehash = optional("HOOK_CODEHASH")
            .map(|value| B256::from_str(&value).context("invalid HOOK_CODEHASH"))
            .transpose()?;
        let buy = optional("BUY_HOOK_DATA");
        let sell = optional("SELL_HOOK_DATA");

        if address.is_some() && codehash.is_none() {
            bail!("HOOK_ADDRESS requires HOOK_CODEHASH");
        }
        if codehash.is_none() && (buy.is_some() || sell.is_some()) {
            bail!("hookData requires HOOK_CODEHASH");
        }
        Ok(Self {
            address,
            expected_codehash: codehash.unwrap_or(B256::ZERO),
            buy_data: decode_hook_data(buy.as_deref().unwrap_or("0x"))?,
            sell_data: decode_hook_data(sell.as_deref().unwrap_or("0x"))?,
        })
    }

    pub fn validate_candidate(&self, hook: Address, fee: u32) -> Result<()> {
        if hook == Address::ZERO {
            return Ok(());
        }
        if fee & 0x80_0000 != 0 {
            bail!("dynamic-fee hook requires a specialized local simulator");
        }
        let flags = hook_flags(hook);
        if flags & BEFORE_SWAP_RETURNS_DELTA_FLAG != 0 || flags & AFTER_SWAP_RETURNS_DELTA_FLAG != 0
        {
            bail!("hook return-delta permissions require a specialized local simulator");
        }
        if flags & (BEFORE_SWAP_FLAG | AFTER_SWAP_FLAG) == 0 {
            // A non-swap hook cannot observe or alter our swap. Its codehash and
            // liquidity hookData are irrelevant to execution safety.
            return Ok(());
        }
        if self.expected_codehash == B256::ZERO {
            bail!("swap-enabled hook has no preconfigured codehash/data policy");
        }
        if let Some(expected_address) = self.address
            && expected_address != hook
        {
            bail!("launch hook address differs from configured HOOK_ADDRESS");
        }
        Ok(())
    }

    #[must_use]
    pub fn executor_codehash(&self, hook: Address) -> B256 {
        if hook == Address::ZERO || hook_flags(hook) & (BEFORE_SWAP_FLAG | AFTER_SWAP_FLAG) == 0 {
            B256::ZERO
        } else {
            self.expected_codehash
        }
    }

    #[must_use]
    pub fn buy_data_hash(&self) -> B256 {
        keccak256(&self.buy_data)
    }

    #[must_use]
    pub fn sell_data_hash(&self) -> B256 {
        keccak256(&self.sell_data)
    }
}

fn hook_flags(hook: Address) -> u16 {
    u16::from_be_bytes([hook.as_slice()[18], hook.as_slice()[19]]) & ALL_HOOK_MASK
}

pub fn decode_hook_data(value: &str) -> Result<Vec<u8>> {
    let value = value.trim().strip_prefix("0x").unwrap_or(value.trim());
    if !value.len().is_multiple_of(2) {
        bail!("hookData hex must contain an even number of digits");
    }
    hex::decode(value).context("hookData is not valid hex")
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prefixed_and_empty_hook_data() {
        assert_eq!(decode_hook_data("0x1234").unwrap(), [0x12, 0x34]);
        assert!(decode_hook_data("0x").unwrap().is_empty());
        assert!(decode_hook_data("0x1").is_err());
    }

    #[test]
    fn return_delta_hook_is_rejected_without_adapter() {
        let hook =
            Address::from_slice(&hex::decode("4eb4ce14c049dee33402d75e908ff5327c9e0088").unwrap());
        let policy = HookPolicy {
            address: Some(hook),
            expected_codehash: B256::with_last_byte(1),
            buy_data: vec![],
            sell_data: vec![],
        };
        assert!(policy.validate_candidate(hook, 20_000).is_err());
    }

    #[test]
    fn unrelated_hook_config_does_not_block_zero_hook() {
        let policy = HookPolicy {
            address: None,
            expected_codehash: B256::with_last_byte(1),
            buy_data: vec![],
            sell_data: vec![],
        };
        assert!(policy.validate_candidate(Address::ZERO, 3_000).is_ok());
    }

    #[test]
    fn non_swap_hook_needs_no_manual_policy() {
        let policy = HookPolicy {
            address: None,
            expected_codehash: B256::ZERO,
            buy_data: vec![],
            sell_data: vec![],
        };
        assert!(
            policy
                .validate_candidate(Address::with_last_byte(0x01), 3_000)
                .is_ok()
        );
    }

    #[test]
    fn matching_static_hook_address_and_external_data_are_accepted() {
        let hook =
            Address::from_slice(&hex::decode("0000000000000000000000000000000000000080").unwrap());
        let policy = HookPolicy {
            address: Some(hook),
            expected_codehash: B256::with_last_byte(1),
            buy_data: vec![0x12],
            sell_data: vec![0x34],
        };
        assert!(policy.validate_candidate(hook, 3_000).is_ok());
        assert!(
            policy
                .validate_candidate(Address::with_last_byte(0xc0), 3_000)
                .is_err()
        );
    }
}
