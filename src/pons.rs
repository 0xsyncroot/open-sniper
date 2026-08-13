use std::{
    str::FromStr,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, bail};
use tokio::{
    sync::{mpsc, watch},
    time::sleep,
};

use crate::{
    decoder::DecodedTx,
    detector::{LaunchCandidate, LaunchSource},
    submit::RpcClient,
    v4::{
        math::{get_sqrt_price_at_tick, liquidity_for_amounts, sqrt_price_from_amounts},
        state::{PoolKey, PoolState},
    },
};

pub const PONS_V2_FACTORY: &str = "0x7eD598BcEf8bd9Edd8C97A195C6d13f40801EC7e";
const PONS_V2_FACTORY_CODEHASH: &str =
    "0x89a27da6f703e0a7cdd4f233e7cb57604ff75b164530962d3ff7cf8483a67d84";
const PONS_V2_HOOK: &str = "0xE5e702641Ea86F4ae6cC3cDaeD2B886f976Be044";
const PONS_V2_HOOK_CODEHASH: &str =
    "0xc21b1e6c1b45403e81a581f22ed6d9c747997af1cfdac1b1dc9f4b1d346a10db";

const PHASE_SWEPT: u8 = 1;
const PHASE_POOL_CREATED: u8 = 2;
const RECORD_WORDS: usize = 15;

#[derive(Clone, Debug)]
pub struct PonsProfile {
    factory: Address,
    hook: Address,
    hook_codehash: B256,
    target: Address,
    curve: Address,
    pair_token: Address,
    graduation_threshold: U256,
    pool_fee: u32,
    tick_spacing: i32,
    creator_tax_bps: u16,
    hook_fee_bps: u16,
    phantom_quote: U256,
    initial_swept: Option<PonsSwept>,
}

#[derive(Clone, Debug)]
struct PonsRecord {
    curve: Address,
    pair_token: Address,
    graduation_threshold: U256,
    pool_fee: u32,
    tick_spacing: i32,
    creator_tax_bps: u16,
    phase: u8,
    swept_quote: U256,
    swept_tokens: U256,
    exists: bool,
}

#[derive(Clone, Debug)]
struct PonsSwept {
    record: PonsRecord,
    observed_at: Instant,
}

#[derive(Debug)]
pub struct PonsRuntime {
    profile: PonsProfile,
    swept: watch::Receiver<Option<PonsSwept>>,
    refresh: mpsc::Sender<()>,
    consumed: bool,
}

impl PonsProfile {
    pub async fn discover(
        rpc: &RpcClient,
        target: Address,
        wrapped_native: Address,
        expected_pool_manager: Address,
        expected_position_manager: Address,
    ) -> Result<Option<Self>> {
        let factory = Address::from_str(PONS_V2_FACTORY)?;
        let call_data = address_call("getLaunchedToken(address)", target);
        let raw = rpc.eth_call(factory, &call_data).await?;
        let record = PonsRecord::decode(raw)?;
        if !record.exists || record.curve == Address::ZERO {
            return Ok(None);
        }
        if record.phase >= PHASE_POOL_CREATED {
            bail!("Pons V2 target has already completed or exited graduation");
        }
        if record.pair_token != Address::ZERO && record.pair_token != wrapped_native {
            bail!("Pons V2 quote asset is not native/WETH");
        }

        verify_codehash(rpc, factory, PONS_V2_FACTORY_CODEHASH, "Pons V2 factory").await?;
        let hook = Address::from_str(PONS_V2_HOOK)?;
        let hook_codehash =
            verify_codehash(rpc, hook, PONS_V2_HOOK_CODEHASH, "Pons V2 hook").await?;
        require_address_getter(rpc, factory, "poolManager()", expected_pool_manager).await?;
        require_address_getter(rpc, factory, "positionManager()", expected_position_manager)
            .await?;
        require_address_getter(rpc, factory, "memeHook()", hook).await?;
        require_address_getter(rpc, record.curve, "token()", target).await?;
        require_address_getter(rpc, record.curve, "pairToken()", record.pair_token).await?;
        require_address_getter(rpc, target, "launchFactory()", factory).await?;
        require_address_getter(rpc, target, "curve()", record.curve).await?;

        let phantom_quote = call_u256(rpc, record.curve, "phantomQuote()").await?;
        let fee_policy = rpc
            .eth_call(
                factory,
                &address_call("getLaunchFeePolicy(address)", target),
            )
            .await?;
        if fee_policy.len() != 5 * 32 {
            bail!("Pons V2 fee policy returned non-canonical ABI data");
        }
        let hook_fee_bps = u16::try_from(word_u256(&fee_policy, 3)?)?;
        let initial_swept = (record.phase == PHASE_SWEPT).then(|| PonsSwept {
            record: record.clone(),
            observed_at: Instant::now(),
        });
        Ok(Some(Self {
            factory,
            hook,
            hook_codehash,
            target,
            curve: record.curve,
            pair_token: record.pair_token,
            graduation_threshold: record.graduation_threshold,
            pool_fee: record.pool_fee,
            tick_spacing: record.tick_spacing,
            creator_tax_bps: record.creator_tax_bps,
            hook_fee_bps,
            phantom_quote,
            initial_swept,
        }))
    }

    #[must_use]
    pub fn spawn(self, rpc: RpcClient) -> PonsRuntime {
        let initial = self.initial_swept.clone();
        let (sender, receiver) = watch::channel(initial);
        let (refresh_sender, mut refresh_receiver) = mpsc::channel(1);
        let profile = self.clone();
        tokio::spawn(async move {
            loop {
                if let Ok(raw) = rpc
                    .eth_call(
                        profile.factory,
                        &address_call("getLaunchedToken(address)", profile.target),
                    )
                    .await
                    && let Ok(record) = PonsRecord::decode(raw)
                {
                    if record.phase == PHASE_SWEPT {
                        sender.send_replace(Some(PonsSwept {
                            record,
                            observed_at: Instant::now(),
                        }));
                    } else {
                        sender.send_replace(None);
                    }
                }
                tokio::select! {
                    _ = sleep(Duration::from_millis(100)) => {}
                    _ = refresh_receiver.recv() => {}
                }
            }
        });
        PonsRuntime {
            profile: self,
            swept: receiver,
            refresh: refresh_sender,
            consumed: false,
        }
    }
}

impl PonsRuntime {
    pub fn inspect(&mut self, transaction: &DecodedTx) -> Result<Option<LaunchCandidate>> {
        if transaction.to != Some(self.profile.factory) || transaction.data.len() != 36 {
            return Ok(None);
        }
        let token = decode_address_word(&transaction.data[4..36])?;
        if token != self.profile.target {
            return Ok(None);
        }
        if transaction.data[..4] == keccak256(b"graduate(address)")[..4] {
            // Wake the background preload immediately after phase 1 appears on
            // the feed. Never wait for its RPC response in this feed task.
            let _ = self.refresh.try_send(());
            self.consumed = false;
            return Ok(None);
        }
        if transaction.data[..4] != keccak256(b"createGraduatedPool(address)")[..4] {
            return Ok(None);
        }
        if self.consumed {
            return Ok(None);
        }
        let swept = self
            .swept
            .borrow()
            .clone()
            .context("Pons V2 graduation state was not preloaded before the hot path")?;
        if swept.observed_at.elapsed() > Duration::from_secs(3) {
            bail!("Pons V2 graduation snapshot is stale");
        }
        self.consumed = true;
        self.profile
            .candidate(transaction.hash, &swept.record)
            .map(Some)
    }
}

impl PonsProfile {
    fn candidate(&self, transaction_hash: B256, record: &PonsRecord) -> Result<LaunchCandidate> {
        if record.curve != self.curve
            || record.pair_token != self.pair_token
            || record.graduation_threshold != self.graduation_threshold
            || record.pool_fee != self.pool_fee
            || record.tick_spacing != self.tick_spacing
            || record.creator_tax_bps != self.creator_tax_bps
            || record.phase != PHASE_SWEPT
        {
            bail!("Pons V2 immutable launch record changed");
        }
        if record.swept_quote < self.graduation_threshold || record.swept_tokens.is_zero() {
            bail!("Pons V2 graduation reserves are below the committed threshold");
        }
        let virtual_quote = record
            .swept_quote
            .checked_add(self.phantom_quote)
            .context("Pons V2 virtual quote overflow")?;
        let pool_tokens = record
            .swept_tokens
            .checked_mul(record.swept_quote)
            .context("Pons V2 pool-token multiplication overflow")?
            / virtual_quote;
        if pool_tokens.is_zero() {
            bail!("Pons V2 graduated pool token allocation rounds to zero");
        }

        let (currency0, currency1, amount0, amount1, reference_amount0, reference_amount1) =
            if self.pair_token < self.target {
                (
                    self.pair_token,
                    self.target,
                    record.swept_quote,
                    pool_tokens,
                    virtual_quote,
                    record.swept_tokens,
                )
            } else {
                (
                    self.target,
                    self.pair_token,
                    pool_tokens,
                    record.swept_quote,
                    record.swept_tokens,
                    virtual_quote,
                )
            };
        let sqrt_price_x96 = sqrt_price_from_amounts(amount0, amount1)?;
        let reference_sqrt_price_x96 =
            sqrt_price_from_amounts(reference_amount0, reference_amount1)?;
        let key = PoolKey {
            currency0,
            currency1,
            fee: self.pool_fee,
            tick_spacing: self.tick_spacing,
            hooks: self.hook,
        };
        let tick_lower = (-887_272 / self.tick_spacing) * self.tick_spacing;
        let tick_upper = (887_272 / self.tick_spacing) * self.tick_spacing;
        let liquidity = liquidity_for_amounts(
            sqrt_price_x96,
            get_sqrt_price_at_tick(tick_lower)?,
            get_sqrt_price_at_tick(tick_upper)?,
            amount0,
            amount1,
        )?;
        let mut pool = PoolState::initialized(key, sqrt_price_x96)?;
        pool.add_position(tick_lower, tick_upper, liquidity)?;
        let direction = pool
            .key
            .buy_direction(self.target, &[Address::ZERO, self.pair_token])?;

        let output_fee = self
            .hook_fee_bps
            .checked_add(self.creator_tax_bps)
            .context("Pons V2 output fee overflow")?;
        Ok(LaunchCandidate {
            launch_tx_hash: transaction_hash,
            pool,
            direction,
            positions: 1,
            source: LaunchSource::Verified {
                name: "pons-v2",
                reference_sqrt_price_x96,
                locked_quote: record.swept_quote,
                hook_codehash: self.hook_codehash,
                hook_output_fee_bps: output_fee,
            },
        })
    }
}

impl PonsRecord {
    fn decode(raw: Vec<u8>) -> Result<Self> {
        if raw.len() != RECORD_WORDS * 32 {
            bail!("Pons V2 launch record returned non-canonical ABI data");
        }
        Ok(Self {
            curve: word_address(&raw, 1)?,
            pair_token: word_address(&raw, 4)?,
            graduation_threshold: word_u256(&raw, 5)?,
            pool_fee: u32::try_from(word_u256(&raw, 6)?)?,
            tick_spacing: word_i24(&raw, 7)?,
            creator_tax_bps: u16::try_from(word_u256(&raw, 8)?)?,
            phase: u8::try_from(word_u256(&raw, 10)?)?,
            swept_quote: word_u256(&raw, 11)?,
            swept_tokens: word_u256(&raw, 12)?,
            exists: !word_u256(&raw, 14)?.is_zero(),
        })
    }
}

async fn verify_codehash(
    rpc: &RpcClient,
    address: Address,
    expected: &str,
    label: &str,
) -> Result<B256> {
    let actual = keccak256(rpc.code(address).await?);
    let expected = B256::from_str(expected)?;
    if actual != expected {
        bail!("{label} codehash mismatch: expected {expected}, got {actual}");
    }
    Ok(actual)
}

async fn require_address_getter(
    rpc: &RpcClient,
    contract: Address,
    signature: &str,
    expected: Address,
) -> Result<()> {
    let result = rpc
        .eth_call(contract, &keccak256(signature.as_bytes())[..4])
        .await?;
    if result.len() != 32 || decode_address_word(&result)? != expected {
        bail!("{signature} does not match the verified Robinhood V4 profile");
    }
    Ok(())
}

async fn call_u256(rpc: &RpcClient, contract: Address, signature: &str) -> Result<U256> {
    let result = rpc
        .eth_call(contract, &keccak256(signature.as_bytes())[..4])
        .await?;
    if result.len() != 32 {
        bail!("{signature} returned non-canonical ABI data");
    }
    Ok(U256::from_be_slice(&result))
}

fn address_call(signature: &str, address: Address) -> Vec<u8> {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&keccak256(signature.as_bytes())[..4]);
    data.extend_from_slice(&[0_u8; 12]);
    data.extend_from_slice(address.as_slice());
    data
}

fn word_u256(data: &[u8], index: usize) -> Result<U256> {
    let start = index.checked_mul(32).context("ABI word offset overflow")?;
    let end = start + 32;
    Ok(U256::from_be_slice(
        data.get(start..end).context("truncated ABI word")?,
    ))
}

fn word_address(data: &[u8], index: usize) -> Result<Address> {
    let start = index * 32;
    decode_address_word(
        data.get(start..start + 32)
            .context("truncated ABI address")?,
    )
}

fn decode_address_word(word: &[u8]) -> Result<Address> {
    if word.len() != 32 || word[..12].iter().any(|byte| *byte != 0) {
        bail!("non-canonical ABI address");
    }
    Ok(Address::from_slice(&word[12..]))
}

fn word_i24(data: &[u8], index: usize) -> Result<i32> {
    let word = data
        .get(index * 32..index * 32 + 32)
        .context("truncated ABI int24")?;
    let raw = (i32::from(word[29]) << 16) | (i32::from(word[30]) << 8) | i32::from(word[31]);
    Ok(if raw & 0x80_0000 != 0 {
        raw | !0xff_ffff
    } else {
        raw
    })
}

#[cfg(test)]
fn write_word(data: &mut [u8], index: usize, value: U256) {
    data[index * 32..index * 32 + 32].copy_from_slice(&value.to_be_bytes::<32>());
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, path::PathBuf};

    use super::*;
    use crate::{
        config::{Config, DEFAULT_FEED_URL, DEFAULT_RPC_URL, DEFAULT_SEQUENCER_RPC},
        hook::HookPolicy,
        risk::analyze,
        v4::math::sqrt_price_deviation_bps,
    };

    fn write_address(data: &mut [u8], index: usize, value: Address) {
        let start = index * 32;
        data[start + 12..start + 32].copy_from_slice(value.as_slice());
    }

    #[test]
    fn reconstructs_historical_native_pons_graduation() {
        let target = Address::from_str("0xc8af2cc77bae2274ff7f8949e01e6c58f7a9c00d").unwrap();
        let curve = Address::from_str("0xA4018361035ACD71c45e48101cb63f0010473bc1").unwrap();
        let swept_quote = U256::from_str_radix("3a4965bf58a40053", 16).unwrap();
        let swept_tokens = U256::from_str_radix("ec565a76cddb7f1db6db6d", 16).unwrap();
        let mut raw = vec![0_u8; RECORD_WORDS * 32];
        write_address(&mut raw, 0, target);
        write_address(&mut raw, 1, curve);
        write_word(&mut raw, 5, U256::from(4_200_000_000_000_000_000_u128));
        write_word(&mut raw, 7, U256::from(200));
        write_word(&mut raw, 10, U256::from(PHASE_SWEPT));
        write_word(&mut raw, 11, swept_quote);
        write_word(&mut raw, 12, swept_tokens);
        write_word(&mut raw, 13, U256::from(1));
        write_word(&mut raw, 14, U256::from(1));
        let record = PonsRecord::decode(raw).unwrap();
        let profile = PonsProfile {
            factory: Address::from_str(PONS_V2_FACTORY).unwrap(),
            hook: Address::from_str(PONS_V2_HOOK).unwrap(),
            hook_codehash: B256::from_str(PONS_V2_HOOK_CODEHASH).unwrap(),
            target,
            curve,
            pair_token: Address::ZERO,
            graduation_threshold: U256::from(4_200_000_000_000_000_000_u128),
            pool_fee: 0,
            tick_spacing: 200,
            creator_tax_bps: 0,
            hook_fee_bps: 100,
            phantom_quote: U256::from(1_680_000_000_000_000_000_u128),
            initial_swept: None,
        };
        let candidate = profile.candidate(B256::with_last_byte(1), &record).unwrap();
        assert_eq!(candidate.pool.key.currency0, Address::ZERO);
        assert_eq!(candidate.pool.key.currency1, target);
        assert_eq!(candidate.pool.key.hooks, profile.hook);
        // Differential fixture from Robinhood tx
        // 0xbe589482...ff538: PoolManager Initialize/ModifyLiquidity logs.
        assert_eq!(
            candidate.pool.key.id(),
            B256::from_str("0x2d13eb834b0cbbfc3fd707c0ec4a9214bce569f0eea7c29d8ac21f6836d824f5")
                .unwrap()
        );
        assert_eq!(
            candidate.pool.sqrt_price_x96,
            U256::from_str_radix("1b3ab6fd93aa9a168c02af246473", 16).unwrap()
        );
        assert_eq!(
            candidate.pool.liquidity,
            u128::from_str_radix("6331c062631f58fc079", 16).unwrap()
        );
        let LaunchSource::Verified {
            reference_sqrt_price_x96,
            locked_quote,
            hook_output_fee_bps,
            ..
        } = &candidate.source
        else {
            panic!("expected verified Pons source")
        };
        assert_eq!(*locked_quote, swept_quote);
        assert_eq!(*hook_output_fee_bps, 100);
        assert!(
            sqrt_price_deviation_bps(candidate.pool.sqrt_price_x96, *reference_sqrt_price_x96)
                .unwrap()
                <= 1
        );
        let decision = analyze(&test_config(), &candidate).unwrap();
        assert!(decision.simulation.amount_out > U256::ZERO);
        assert_eq!(decision.expected_hook_codehash, profile.hook_codehash);

        let mut decoy = candidate.clone();
        decoy.source = LaunchSource::DirectV4;
        decoy.pool.key.hooks = Address::ZERO;
        assert!(analyze(&test_config(), &decoy).is_ok());

        let mut manipulated = candidate.clone();
        if let LaunchSource::Verified {
            reference_sqrt_price_x96,
            ..
        } = &mut manipulated.source
        {
            *reference_sqrt_price_x96 *= U256::from(2_u8);
        }
        assert!(
            analyze(&test_config(), &manipulated)
                .unwrap_err()
                .to_string()
                .contains("seed price")
        );

        let mut underfunded = candidate.clone();
        if let LaunchSource::Verified { locked_quote, .. } = &mut underfunded.source {
            *locked_quote = U256::from(199_999_999_999_999_999_u128);
        }
        assert!(
            analyze(&test_config(), &underfunded)
                .unwrap_err()
                .to_string()
                .contains("locked quote")
        );
    }

    fn test_config() -> Config {
        Config {
            rpc_url: DEFAULT_RPC_URL.into(),
            sequencer_feed: DEFAULT_FEED_URL.into(),
            sequencer_rpc: DEFAULT_SEQUENCER_RPC.into(),
            fallback_submit_rpc: None,
            chain_id: 4663,
            buy_amount: U256::from(100_000_000_000_000_000_u128),
            max_price_premium_bps: 1_000,
            max_price_impact_bps: 1_000,
            simulation_tolerance_bps: 200,
            max_gas_limit: 1_200_000,
            max_block_delay: 1,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: 0,
            enable_sell_probe: true,
            sell_probe_bps: 50,
            min_probe_return_bps: 9_000,
            executor: Address::with_last_byte(2),
            pool_manager: Address::with_last_byte(3),
            position_manager: Address::with_last_byte(4),
            universal_router: Address::with_last_byte(5),
            wrapped_native: Address::with_last_byte(6),
            allowed_quotes: HashSet::from([Address::ZERO]),
            hook: HookPolicy {
                address: None,
                expected_codehash: B256::ZERO,
                buy_data: vec![],
                sell_data: vec![],
            },
            feed_signers: HashSet::from([Address::with_last_byte(7)]),
            liquidity_probe_multiplier_bps: 20_000,
            max_pool_seed_deviation_bps: 200,
            max_ticks_crossed: 8,
            feed_reconnect_initial: Duration::from_millis(250),
            request_timeout: Duration::from_secs(5),
            telemetry_file: PathBuf::from("unused.jsonl"),
            telemetry_capacity: 16,
            telemetry_flush_interval: Duration::from_millis(250),
            telemetry_max_bytes: 1_048_576,
        }
    }
}
