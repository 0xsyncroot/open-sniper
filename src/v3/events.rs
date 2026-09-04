use std::collections::HashMap;

use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, bail};

use crate::v3_feed::{PreconfirmedLog, ShadowTransaction};

use super::{
    detector::V3LaunchCandidate,
    state::{V3PoolKey, V3PoolState},
};

#[derive(Clone, Debug)]
pub struct V3PoolDescriptor {
    pub pool: Address,
    pub key: V3PoolKey,
    pub tick_spacing: i32,
    pub state: Option<V3PoolState>,
}

#[derive(Clone, Debug)]
struct TrackedPool {
    key: V3PoolKey,
    tick_spacing: i32,
    state: Option<V3PoolState>,
    positions: usize,
}

#[derive(Clone, Debug)]
pub struct EventDetector {
    target: Address,
    quote_token: Address,
    pools: HashMap<Address, TrackedPool>,
}

impl EventDetector {
    pub fn new(
        target: Address,
        quote_token: Address,
        descriptors: Vec<V3PoolDescriptor>,
    ) -> Result<Self> {
        if target == quote_token {
            bail!("V3 target cannot equal the quote token");
        }
        let mut pools = HashMap::with_capacity(descriptors.len());
        for descriptor in descriptors {
            if descriptor.key.token0 != target && descriptor.key.token1 != target
                || descriptor.key.token0 != quote_token && descriptor.key.token1 != quote_token
            {
                bail!("event detector pool is not the configured quote/target pair");
            }
            if pools
                .insert(
                    descriptor.pool,
                    TrackedPool {
                        key: descriptor.key,
                        tick_spacing: descriptor.tick_spacing,
                        state: descriptor.state,
                        positions: 0,
                    },
                )
                .is_some()
            {
                bail!("duplicate V3 pool descriptor");
            }
        }
        if pools.is_empty() {
            bail!("no enabled V3 fee tiers were found");
        }
        Ok(Self {
            target,
            quote_token,
            pools,
        })
    }

    #[must_use]
    pub fn pool_addresses(&self) -> Vec<Address> {
        self.pools.keys().copied().collect()
    }

    pub fn replace_descriptors(&mut self, descriptors: Vec<V3PoolDescriptor>) -> Result<()> {
        *self = Self::new(self.target, self.quote_token, descriptors)?;
        Ok(())
    }

    pub fn inspect(&mut self, log: &PreconfirmedLog) -> Result<Option<V3LaunchCandidate>> {
        let Some(topic0) = log.topics.first().copied() else {
            return Ok(None);
        };
        let Some(tracked) = self.pools.get_mut(&log.address) else {
            return Ok(None);
        };

        if topic0 == initialize_topic() {
            if log.data.len() < 64 {
                bail!("truncated V3 Initialize event");
            }
            let sqrt_price_x96 = U256::from_be_slice(word(&log.data, 0)?);
            let emitted_tick = decode_i24(word(&log.data, 32)?)?;
            let state = V3PoolState::initialized_with_tick_spacing(
                tracked.key,
                sqrt_price_x96,
                tracked.tick_spacing,
            )?;
            if state.tick != emitted_tick {
                bail!("V3 Initialize tick does not match sqrtPriceX96");
            }
            match &tracked.state {
                Some(existing) if existing.sqrt_price_x96 != sqrt_price_x96 => {
                    bail!("V3 pool emitted conflicting Initialize prices");
                }
                Some(_) => {}
                None => tracked.state = Some(state),
            }
            return Ok(None);
        }

        if topic0 == mint_topic() {
            if log.topics.len() != 4 || log.data.len() < 128 {
                bail!("truncated V3 Mint event");
            }
            let lower = decode_i24(log.topics[2].as_slice())?;
            let upper = decode_i24(log.topics[3].as_slice())?;
            let liquidity = decode_u128(word(&log.data, 32)?)?;
            let state = tracked
                .state
                .as_mut()
                .context("V3 Mint observed before Initialize state was known")?;
            state.add_position(lower, upper, liquidity)?;
            tracked.positions = tracked.positions.saturating_add(1);
            // A valid V3 launch may mint one-sided liquidity just beyond the
            // current tick. liquidity() remains zero until the first swap
            // traverses the empty gap and crosses into that initialized range.
            // Emit the Mint candidate now; the simulator proves that the range
            // is reachable within the configured price/tick limits.
            let direction = state.key.buy_direction(self.target, &[self.quote_token])?;
            return Ok(Some(V3LaunchCandidate {
                launch_tx_hash: log.transaction_hash,
                pool: log.address,
                state: state.clone(),
                direction,
                positions: tracked.positions,
            }));
        }

        if topic0 == burn_topic() {
            if log.topics.len() != 4 || log.data.len() < 96 {
                bail!("truncated V3 Burn event");
            }
            let lower = decode_i24(log.topics[2].as_slice())?;
            let upper = decode_i24(log.topics[3].as_slice())?;
            let liquidity = decode_u128(word(&log.data, 0)?)?;
            tracked
                .state
                .as_mut()
                .context("V3 Burn observed before Initialize state was known")?
                .remove_position(lower, upper, liquidity)?;
            return Ok(None);
        }

        if topic0 == swap_topic() {
            if log.data.len() < 160 {
                bail!("truncated V3 Swap event");
            }
            let sqrt_price_x96 = U256::from_be_slice(word(&log.data, 64)?);
            let liquidity = decode_u128(word(&log.data, 96)?)?;
            let tick = decode_i24(word(&log.data, 128)?)?;
            tracked
                .state
                .as_mut()
                .context("V3 Swap observed before Initialize state was known")?
                .apply_observed_swap(sqrt_price_x96, liquidity, tick)?;
        }
        Ok(None)
    }

    /// Apply every log from one successful preconfirmed transaction atomically.
    ///
    /// `pendingLogs` emits individual events, so a Mint can be followed by a
    /// Burn or Swap in the same transaction. The atomic fallback uses this path
    /// to decide from the transaction's final pool state. A cloned detector also
    /// ensures malformed/inconsistent transaction data cannot partially poison
    /// the live state. The lower-latency pending-Mint path uses a separate
    /// detector and relies on the executor's current-price/full-fill/minOut
    /// checks to revert safely if later state makes the candidate stale.
    pub fn inspect_transaction(
        &mut self,
        transaction: &ShadowTransaction,
    ) -> Result<Option<V3LaunchCandidate>> {
        if !transaction.succeeded {
            return Ok(None);
        }
        if !transaction
            .logs
            .iter()
            .any(|log| self.pools.contains_key(&log.address))
        {
            return Ok(None);
        }

        let mut next = self.clone();
        let mut candidate_pool = None;
        let mut previous_log_index = None;
        for log in &transaction.logs {
            if log.transaction_hash != transaction.hash
                || log.block_number != transaction.block_number
                || log.transaction_index != transaction.transaction_index
            {
                bail!("shadow transaction log identity is inconsistent");
            }
            if previous_log_index.is_some_and(|previous| log.log_index <= previous) {
                bail!("shadow transaction logs are not strictly ordered");
            }
            previous_log_index = Some(log.log_index);
            if let Some(candidate) = next.inspect(log)? {
                if candidate_pool.is_some_and(|pool| pool != candidate.pool) {
                    bail!("one transaction activated multiple configured V3 pools");
                }
                candidate_pool = Some(candidate.pool);
            }
        }

        let candidate = if let Some(pool) = candidate_pool {
            let tracked = next
                .pools
                .get(&pool)
                .context("activated V3 pool disappeared from detector state")?;
            let state = tracked
                .state
                .clone()
                .context("activated V3 pool has no initialized state")?;
            if state.ticks.is_empty() {
                None
            } else {
                Some(V3LaunchCandidate {
                    launch_tx_hash: transaction.hash,
                    pool,
                    direction: state.key.buy_direction(next.target, &[next.quote_token])?,
                    state,
                    positions: tracked.positions,
                })
            }
        } else {
            None
        };
        *self = next;
        Ok(candidate)
    }
}

#[must_use]
pub fn event_topics() -> Vec<B256> {
    vec![initialize_topic(), mint_topic(), burn_topic(), swap_topic()]
}

#[must_use]
pub fn initialize_topic() -> B256 {
    keccak256("Initialize(uint160,int24)")
}

#[must_use]
pub fn mint_topic() -> B256 {
    keccak256("Mint(address,address,int24,int24,uint128,uint256,uint256)")
}

#[must_use]
pub fn burn_topic() -> B256 {
    keccak256("Burn(address,int24,int24,uint128,uint256,uint256)")
}

#[must_use]
pub fn swap_topic() -> B256 {
    keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)")
}

fn word(data: &[u8], offset: usize) -> Result<&[u8]> {
    data.get(offset..offset + 32)
        .context("truncated event word")
}

fn decode_u128(value: &[u8]) -> Result<u128> {
    if value.len() != 32 || value[..16].iter().any(|byte| *byte != 0) {
        bail!("event uint128 is not canonical");
    }
    Ok(u128::from_be_bytes(value[16..].try_into()?))
}

fn decode_i24(value: &[u8]) -> Result<i32> {
    if value.len() != 32 {
        bail!("event int24 word has invalid length");
    }
    let fill = if value[29] & 0x80 != 0 { 0xff } else { 0 };
    if value[..29].iter().any(|byte| *byte != fill) {
        bail!("event int24 is not canonical");
    }
    Ok(i32::from_be_bytes([fill, value[29], value[30], value[31]]))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::{v3::pool_address::compute_pool_address, v4::math::q96};

    fn push_word(out: &mut Vec<u8>, value: U256) {
        out.extend_from_slice(&value.to_be_bytes::<32>());
    }

    fn topic_i24(value: i32) -> B256 {
        let fill = if value < 0 { 0xff } else { 0 };
        let mut out = [fill; 32];
        out[29..].copy_from_slice(&value.to_be_bytes()[1..]);
        B256::from(out)
    }

    fn log(address: Address, topic0: B256, topics: Vec<B256>, data: Vec<u8>) -> PreconfirmedLog {
        let mut all_topics = vec![topic0];
        all_topics.extend(topics);
        PreconfirmedLog {
            received_at: Instant::now(),
            address,
            topics: all_topics,
            data,
            block_number: 10,
            transaction_hash: B256::with_last_byte(1),
            transaction_index: 2,
            log_index: 3,
        }
    }

    fn shadow(mut logs: Vec<PreconfirmedLog>, succeeded: bool) -> ShadowTransaction {
        for (index, log) in logs.iter_mut().enumerate() {
            log.log_index = u64::try_from(index).unwrap();
        }
        ShadowTransaction {
            received_at: Instant::now(),
            hash: B256::with_last_byte(1),
            block_number: 10,
            transaction_index: 2,
            succeeded,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 1,
            logs,
        }
    }

    #[test]
    fn initialize_then_exact_mint_emits_candidate() {
        let factory = Address::with_last_byte(1);
        let weth = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let key = V3PoolKey::new(weth, target, 3_000).unwrap();
        let pool = compute_pool_address(factory, key.token0, key.token1, key.fee);
        let mut detector = EventDetector::new(
            target,
            weth,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: None,
            }],
        )
        .unwrap();

        let mut init_data = Vec::new();
        push_word(&mut init_data, q96());
        push_word(&mut init_data, U256::ZERO);
        assert!(
            detector
                .inspect(&log(pool, initialize_topic(), vec![], init_data))
                .unwrap()
                .is_none()
        );

        let mut mint_data = vec![0_u8; 32];
        push_word(&mut mint_data, U256::from(1_000_000_u64));
        push_word(&mut mint_data, U256::from(10_u8));
        push_word(&mut mint_data, U256::from(10_u8));
        let candidate = detector
            .inspect(&log(
                pool,
                mint_topic(),
                vec![B256::ZERO, topic_i24(-60), topic_i24(60)],
                mint_data,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state.liquidity, 1_000_000);
        assert_eq!(candidate.positions, 1);
    }

    #[test]
    fn burn_and_swap_events_keep_exact_pool_state() {
        let factory = Address::with_last_byte(1);
        let weth = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let key = V3PoolKey::new(weth, target, 3_000).unwrap();
        let pool = compute_pool_address(factory, key.token0, key.token1, key.fee);
        let mut detector = EventDetector::new(
            target,
            weth,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: None,
            }],
        )
        .unwrap();

        let mut init_data = Vec::new();
        push_word(&mut init_data, q96());
        push_word(&mut init_data, U256::ZERO);
        detector
            .inspect(&log(pool, initialize_topic(), vec![], init_data))
            .unwrap();

        let mint = |liquidity: u64| {
            let mut data = vec![0_u8; 32];
            push_word(&mut data, U256::from(liquidity));
            push_word(&mut data, U256::from(10_u8));
            push_word(&mut data, U256::from(10_u8));
            log(
                pool,
                mint_topic(),
                vec![B256::ZERO, topic_i24(-60), topic_i24(60)],
                data,
            )
        };
        assert_eq!(
            detector
                .inspect(&mint(1_000_000))
                .unwrap()
                .unwrap()
                .state
                .liquidity,
            1_000_000
        );

        let mut burn_data = Vec::new();
        push_word(&mut burn_data, U256::from(1_000_000_u64));
        push_word(&mut burn_data, U256::from(10_u8));
        push_word(&mut burn_data, U256::from(10_u8));
        detector
            .inspect(&log(
                pool,
                burn_topic(),
                vec![B256::ZERO, topic_i24(-60), topic_i24(60)],
                burn_data,
            ))
            .unwrap();
        let reminted = detector.inspect(&mint(2_000_000)).unwrap().unwrap();
        assert_eq!(reminted.state.liquidity, 2_000_000);

        let sqrt_at_one = crate::v4::math::get_sqrt_price_at_tick(1).unwrap();
        let mut swap_data = Vec::new();
        push_word(&mut swap_data, U256::ZERO);
        push_word(&mut swap_data, U256::ZERO);
        push_word(&mut swap_data, sqrt_at_one);
        push_word(&mut swap_data, U256::from(2_000_000_u64));
        push_word(&mut swap_data, U256::from(1_u8));
        detector
            .inspect(&log(pool, swap_topic(), vec![], swap_data))
            .unwrap();
        let after_swap = detector.inspect(&mint(1)).unwrap().unwrap();
        assert_eq!(after_swap.state.sqrt_price_x96, sqrt_at_one);
        assert_eq!(after_swap.state.tick, 1);
        assert_eq!(after_swap.state.liquidity, 2_000_001);
    }

    #[test]
    fn factory_enabled_custom_fee_and_spacing_are_supported() {
        let factory = Address::with_last_byte(1);
        let weth = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let key = V3PoolKey::new_with_tick_spacing(weth, target, 250, 5).unwrap();
        let pool = compute_pool_address(factory, key.token0, key.token1, key.fee);
        let state = V3PoolState::initialized_with_tick_spacing(key, q96(), 5).unwrap();
        let mut detector = EventDetector::new(
            target,
            weth,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 5,
                state: Some(state),
            }],
        )
        .unwrap();
        let mut mint_data = vec![0_u8; 32];
        push_word(&mut mint_data, U256::from(123_456_u64));
        push_word(&mut mint_data, U256::from(1_u8));
        push_word(&mut mint_data, U256::from(1_u8));
        let candidate = detector
            .inspect(&log(
                pool,
                mint_topic(),
                vec![B256::ZERO, topic_i24(-5), topic_i24(5)],
                mint_data,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state.lp_fee(), 250);
        assert_eq!(candidate.state.tick_spacing, 5);
        assert_eq!(candidate.state.liquidity, 123_456);
    }

    #[test]
    fn malformed_event_is_rejected_without_poisoning_state() {
        let weth = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let key = V3PoolKey::new(weth, target, 3_000).unwrap();
        let pool = Address::with_last_byte(9);
        let mut detector = EventDetector::new(
            target,
            weth,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: None,
            }],
        )
        .unwrap();
        assert!(
            detector
                .inspect(&log(pool, initialize_topic(), vec![], vec![0_u8; 31]))
                .is_err()
        );
    }

    #[test]
    fn transaction_mint_then_burn_does_not_emit_stale_candidate() {
        let quote = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let key = V3PoolKey::new(quote, target, 3_000).unwrap();
        let pool = Address::with_last_byte(9);
        let mut detector = EventDetector::new(
            target,
            quote,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: None,
            }],
        )
        .unwrap();

        let mut init_data = Vec::new();
        push_word(&mut init_data, q96());
        push_word(&mut init_data, U256::ZERO);
        let mut mint_data = vec![0_u8; 32];
        push_word(&mut mint_data, U256::from(1_000_000_u64));
        push_word(&mut mint_data, U256::from(10_u8));
        push_word(&mut mint_data, U256::from(10_u8));
        let mut burn_data = Vec::new();
        push_word(&mut burn_data, U256::from(1_000_000_u64));
        push_word(&mut burn_data, U256::from(10_u8));
        push_word(&mut burn_data, U256::from(10_u8));

        let transaction = shadow(
            vec![
                log(pool, initialize_topic(), vec![], init_data),
                log(
                    pool,
                    mint_topic(),
                    vec![B256::ZERO, topic_i24(-60), topic_i24(60)],
                    mint_data,
                ),
                log(
                    pool,
                    burn_topic(),
                    vec![B256::ZERO, topic_i24(-60), topic_i24(60)],
                    burn_data,
                ),
            ],
            true,
        );
        assert!(
            detector
                .inspect_transaction(&transaction)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reverted_transaction_never_mutates_detector() {
        let quote = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let key = V3PoolKey::new(quote, target, 3_000).unwrap();
        let pool = Address::with_last_byte(9);
        let mut detector = EventDetector::new(
            target,
            quote,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: None,
            }],
        )
        .unwrap();
        let mut init_data = Vec::new();
        push_word(&mut init_data, q96());
        push_word(&mut init_data, U256::ZERO);
        detector
            .inspect_transaction(&shadow(
                vec![log(pool, initialize_topic(), vec![], init_data)],
                false,
            ))
            .unwrap();

        let mut mint_data = vec![0_u8; 32];
        push_word(&mut mint_data, U256::from(1_u8));
        push_word(&mut mint_data, U256::from(1_u8));
        push_word(&mut mint_data, U256::from(1_u8));
        assert!(
            detector
                .inspect(&log(
                    pool,
                    mint_topic(),
                    vec![B256::ZERO, topic_i24(-60), topic_i24(60)],
                    mint_data,
                ))
                .is_err()
        );
    }
}
