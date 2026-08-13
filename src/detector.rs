use std::collections::HashMap;

use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, bail};

use crate::{
    decoder::DecodedTx,
    v4::state::{BuyDirection, PoolKey, PoolState},
};

const MINT_POSITION: u8 = 0x02;
const SETTLE_PAIR: u8 = 0x0d;
const SWEEP: u8 = 0x14;

#[derive(Clone, Debug)]
pub struct LaunchCandidate {
    pub launch_tx_hash: B256,
    pub pool: PoolState,
    pub direction: BuyDirection,
    pub positions: usize,
    pub source: LaunchSource,
}

#[derive(Clone, Debug)]
// Keep verified launch metadata inline: boxing would add a heap allocation to
// the one-shot detection hot path merely to shrink the unused direct variant.
#[allow(clippy::large_enum_variant)]
pub enum LaunchSource {
    DirectV4,
    Verified {
        name: &'static str,
        reference_sqrt_price_x96: U256,
        locked_quote: U256,
        hook_codehash: B256,
        hook_output_fee_bps: u16,
    },
}

#[derive(Clone, Debug)]
pub struct Detector {
    target: Option<Address>,
    position_manager: Address,
    pool_manager: Address,
    allowed_quotes: Vec<Address>,
    initialized: HashMap<B256, PoolState>,
}

impl Detector {
    #[must_use]
    pub fn new(
        target: Address,
        position_manager: Address,
        pool_manager: Address,
        allowed_quotes: Vec<Address>,
    ) -> Self {
        Self {
            target: Some(target),
            position_manager,
            pool_manager,
            allowed_quotes,
            initialized: HashMap::new(),
        }
    }

    #[must_use]
    pub fn for_replay(
        position_manager: Address,
        pool_manager: Address,
        allowed_quotes: Vec<Address>,
    ) -> Self {
        Self {
            target: None,
            position_manager,
            pool_manager,
            allowed_quotes,
            initialized: HashMap::new(),
        }
    }

    pub fn inspect(&mut self, tx: &DecodedTx) -> Result<Option<LaunchCandidate>> {
        let Some(to) = tx.to else {
            return Ok(None);
        };
        if let Some(target) = self.target
            && !contains_abi_address(&tx.data, target)
        {
            return Ok(None);
        }
        if to == self.pool_manager {
            return self.inspect_pool_manager(tx);
        }
        if to == self.position_manager {
            return self.inspect_position_manager(tx);
        }
        // Smart accounts and generic execute(...) wrappers carry the actual
        // PositionManager destination and calldata inside their outer ABI.
        // Recover those calls locally; launchers that construct calls only
        // inside contract bytecode still need a dedicated adapter.
        if !contains_abi_address(&tx.data, self.position_manager) {
            return Ok(None);
        }
        let calls = self.embedded_position_calls(&tx.data);
        if calls.is_empty() {
            return Ok(None);
        }
        self.inspect_position_calls(tx, calls)
    }

    fn inspect_pool_manager(&mut self, tx: &DecodedTx) -> Result<Option<LaunchCandidate>> {
        require_selector(
            &tx.data,
            "initialize((address,address,uint24,int24,address),uint160)",
        )?;
        let key = decode_pool_key(&tx.data, 4)?;
        let sqrt = U256::from_be_slice(word(&tx.data, 4 + 5 * 32)?);
        let pool = PoolState::initialized(key, sqrt)?;
        self.initialized.insert(pool.key.id(), pool);
        Ok(None)
    }

    fn inspect_position_manager(&mut self, tx: &DecodedTx) -> Result<Option<LaunchCandidate>> {
        let calls = if selector_is(&tx.data, "multicall(bytes[])") {
            decode_top_bytes_array(&tx.data)?
        } else if selector_is(
            &tx.data,
            "initializePool((address,address,uint24,int24,address),uint160)",
        ) || selector_is(&tx.data, "modifyLiquidities(bytes,uint256)")
        {
            vec![tx.data.as_slice()]
        } else {
            bail!("unrecognized PositionManager operation");
        };
        self.inspect_position_calls(tx, calls)
    }

    fn embedded_position_calls<'a>(&self, data: &'a [u8]) -> Vec<&'a [u8]> {
        let initialize = selector("initializePool((address,address,uint24,int24,address),uint160)");
        let modify = selector("modifyLiquidities(bytes,uint256)");
        let mut calls = Vec::with_capacity(2);
        for offset in 0..data.len().saturating_sub(3) {
            let call = &data[offset..];
            if call.starts_with(&initialize) || call.starts_with(&modify) {
                calls.push(call);
            }
        }
        calls
    }

    fn inspect_position_calls(
        &mut self,
        tx: &DecodedTx,
        calls: Vec<&[u8]>,
    ) -> Result<Option<LaunchCandidate>> {
        let mut pool = None;
        let mut pending_mints = Vec::new();
        let mut settlement_pairs = Vec::new();
        let mut sweep_currencies = Vec::new();

        for call in calls {
            if selector_is(
                call,
                "initializePool((address,address,uint24,int24,address),uint160)",
            ) {
                if pool.is_some() {
                    bail!("multiple pool initializations in launch transaction");
                }
                let key = decode_pool_key(call, 4)?;
                let sqrt = U256::from_be_slice(word(call, 4 + 5 * 32)?);
                if let Some(target) = self.target
                    && key.currency0 != target
                    && key.currency1 != target
                {
                    continue;
                }
                pool = Some(PoolState::initialized(key, sqrt)?);
            } else if selector_is(call, "modifyLiquidities(bytes,uint256)") {
                let actions = decode_modify_liquidities(call)?;
                pending_mints.extend(actions.mints);
                settlement_pairs.extend(actions.settlement_pairs);
                sweep_currencies.extend(actions.sweep_currencies);
            } else {
                bail!("unrecognized PositionManager multicall operation");
            }
        }

        if pending_mints.is_empty() {
            let pool = pool.context("target pool initialization not found")?;
            self.initialized.insert(pool.key.id(), pool);
            return Ok(None);
        }
        let mint_pool_id = pending_mints[0].key.id();
        if pending_mints
            .iter()
            .any(|mint| mint.key.id() != mint_pool_id)
        {
            bail!("liquidity transaction references multiple PoolKeys");
        }
        let mut pool = match pool {
            Some(pool) => pool,
            None => self
                .initialized
                .get(&mint_pool_id)
                .cloned()
                .context("liquidity PoolKey was not observed initialized")?,
        };
        if settlement_pairs.is_empty() {
            bail!("launch transaction has no recognized SETTLE_PAIR");
        }
        let pool_id = pool.key.id();
        for mint in &pending_mints {
            if mint.key.id() != pool_id {
                bail!("liquidity action references a different PoolKey");
            }
            pool.add_position(mint.tick_lower, mint.tick_upper, mint.liquidity)?;
        }
        for (currency0, currency1) in settlement_pairs {
            if currency0 != pool.key.currency0 || currency1 != pool.key.currency1 {
                bail!("SETTLE_PAIR references currencies outside the launch PoolKey");
            }
        }
        for currency in sweep_currencies {
            if currency != pool.key.currency0 && currency != pool.key.currency1 {
                bail!("SWEEP references a currency outside the launch PoolKey");
            }
        }
        if pool.liquidity == 0 {
            bail!("launch liquidity is not active at the initialized price");
        }
        let target = match self.target {
            Some(target) => target,
            None if self.allowed_quotes.contains(&pool.key.currency0)
                && !self.allowed_quotes.contains(&pool.key.currency1) =>
            {
                pool.key.currency1
            }
            None if self.allowed_quotes.contains(&pool.key.currency1)
                && !self.allowed_quotes.contains(&pool.key.currency0) =>
            {
                pool.key.currency0
            }
            None => bail!("replay pool does not have exactly one allowed quote asset"),
        };
        let direction = pool.key.buy_direction(target, &self.allowed_quotes)?;
        self.initialized.remove(&pool_id);
        Ok(Some(LaunchCandidate {
            launch_tx_hash: tx.hash,
            pool,
            direction,
            positions: pending_mints.len(),
            source: LaunchSource::DirectV4,
        }))
    }
}

#[derive(Clone, Debug)]
struct Mint {
    key: PoolKey,
    tick_lower: i32,
    tick_upper: i32,
    liquidity: u128,
}

#[derive(Default)]
struct LiquidityActions {
    mints: Vec<Mint>,
    settlement_pairs: Vec<(Address, Address)>,
    sweep_currencies: Vec<Address>,
}

fn decode_modify_liquidities(call: &[u8]) -> Result<LiquidityActions> {
    require_selector(call, "modifyLiquidities(bytes,uint256)")?;
    let unlock_offset = usize_from_word(word(call, 4)?)?;
    let unlock = decode_bytes(call, 4 + unlock_offset)?;
    if unlock.len() < 64 {
        bail!("truncated V4 action payload");
    }
    let actions_offset = usize_from_word(word(unlock, 0)?)?;
    let params_offset = usize_from_word(word(unlock, 32)?)?;
    let actions = decode_bytes(unlock, actions_offset)?;
    let params = decode_bytes_array(unlock, params_offset)?;
    if actions.len() != params.len() {
        bail!("V4 actions and parameters length mismatch");
    }

    let mut decoded = LiquidityActions::default();
    for (&action, params) in actions.iter().zip(params) {
        match action {
            MINT_POSITION => decoded.mints.push(decode_mint(params)?),
            SETTLE_PAIR => {
                if params.len() != 64 {
                    bail!("non-canonical SETTLE_PAIR parameters");
                }
                decoded.settlement_pairs.push((
                    decode_address(word(params, 0)?)?,
                    decode_address(word(params, 32)?)?,
                ));
            }
            SWEEP => {
                if params.len() != 64 {
                    bail!("non-canonical SWEEP parameters");
                }
                let currency = decode_address(word(params, 0)?)?;
                let _recipient = decode_address(word(params, 32)?)?;
                decoded.sweep_currencies.push(currency);
            }
            _ => bail!("unsupported V4 liquidity action 0x{action:02x}"),
        }
    }
    Ok(decoded)
}

fn decode_mint(params: &[u8]) -> Result<Mint> {
    if params.len() < 12 * 32 {
        bail!("truncated MINT_POSITION parameters");
    }
    let key = decode_pool_key(params, 0)?;
    let tick_lower = decode_i24(word(params, 5 * 32)?)?;
    let tick_upper = decode_i24(word(params, 6 * 32)?)?;
    let liquidity_word = U256::from_be_slice(word(params, 7 * 32)?);
    let liquidity = u128::try_from(liquidity_word).context("position liquidity exceeds uint128")?;
    // Liquidity hookData belongs to this already-sequenced mint. It is not the
    // swap hookData and must never be copied into our buy. Decoding it here
    // still validates the ABI bounds; PoolKey/codehash policy is checked later.
    let _liquidity_hook_data = decode_bytes(params, usize_from_word(word(params, 11 * 32)?)?)?;
    Ok(Mint {
        key,
        tick_lower,
        tick_upper,
        liquidity,
    })
}

fn decode_pool_key(data: &[u8], offset: usize) -> Result<PoolKey> {
    Ok(PoolKey {
        currency0: decode_address(word(data, offset)?)?,
        currency1: decode_address(word(data, offset + 32)?)?,
        fee: decode_u24(word(data, offset + 64)?)?,
        tick_spacing: decode_i24(word(data, offset + 96)?)?,
        hooks: decode_address(word(data, offset + 128)?)?,
    })
}

fn decode_top_bytes_array(data: &[u8]) -> Result<Vec<&[u8]>> {
    if data.len() < 36 {
        bail!("truncated multicall");
    }
    let offset = usize_from_word(word(data, 4)?)?;
    decode_bytes_array(data, 4 + offset)
}

fn decode_bytes_array(data: &[u8], start: usize) -> Result<Vec<&[u8]>> {
    let count = usize_from_word(word(data, start)?)?;
    if count > 1024 {
        bail!("dynamic array exceeds safety limit");
    }
    let heads = start.checked_add(32).context("ABI offset overflow")?;
    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        let relative = usize_from_word(word(data, heads + index * 32)?)?;
        out.push(decode_bytes(data, heads + relative)?);
    }
    Ok(out)
}

fn decode_bytes(data: &[u8], start: usize) -> Result<&[u8]> {
    let length = usize_from_word(word(data, start)?)?;
    let body = start.checked_add(32).context("ABI bytes offset overflow")?;
    let end = body
        .checked_add(length)
        .context("ABI bytes length overflow")?;
    data.get(body..end).context("truncated dynamic bytes")
}

fn word(data: &[u8], offset: usize) -> Result<&[u8]> {
    data.get(offset..offset + 32).context("truncated ABI word")
}

fn usize_from_word(value: &[u8]) -> Result<usize> {
    if value[..24].iter().any(|byte| *byte != 0) {
        bail!("ABI offset exceeds usize");
    }
    Ok(usize::try_from(u64::from_be_bytes(
        value[24..].try_into()?,
    ))?)
}

fn decode_address(value: &[u8]) -> Result<Address> {
    if value[..12].iter().any(|byte| *byte != 0) {
        bail!("non-canonical ABI address");
    }
    Ok(Address::from_slice(&value[12..]))
}

fn decode_u24(value: &[u8]) -> Result<u32> {
    if value[..29].iter().any(|byte| *byte != 0) {
        bail!("non-canonical uint24");
    }
    Ok(u32::from_be_bytes([0, value[29], value[30], value[31]]))
}

fn decode_i24(value: &[u8]) -> Result<i32> {
    let negative = value[29] & 0x80 != 0;
    let fill = if negative { 0xff } else { 0 };
    if value[..29].iter().any(|byte| *byte != fill) {
        bail!("non-canonical int24");
    }
    Ok(i32::from_be_bytes([fill, value[29], value[30], value[31]]))
}

fn contains_abi_address(data: &[u8], target: Address) -> bool {
    let mut word = [0_u8; 32];
    word[12..].copy_from_slice(target.as_slice());
    data.windows(32).any(|window| window == word)
}

fn selector(signature: &str) -> [u8; 4] {
    keccak256(signature.as_bytes())[..4].try_into().unwrap()
}

fn selector_is(data: &[u8], signature: &str) -> bool {
    data.get(..4) == Some(selector(signature).as_slice())
}

fn require_selector(data: &[u8], signature: &str) -> Result<()> {
    if !selector_is(data, signature) {
        bail!("unexpected selector, expected {signature}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_bytes(value: &[u8]) -> Vec<u8> {
        let mut encoded = Vec::new();
        super::super::v4::state::push_u256(&mut encoded, U256::from(value.len()));
        encoded.extend_from_slice(value);
        encoded.resize(encoded.len().next_multiple_of(32), 0);
        encoded
    }

    fn encode_bytes_array(values: &[Vec<u8>]) -> Vec<u8> {
        let mut encoded = Vec::new();
        super::super::v4::state::push_u256(&mut encoded, U256::from(values.len()));
        let mut relative = values.len() * 32;
        let tails: Vec<Vec<u8>> = values.iter().map(|value| encode_bytes(value)).collect();
        for tail in &tails {
            super::super::v4::state::push_u256(&mut encoded, U256::from(relative));
            relative += tail.len();
        }
        for tail in tails {
            encoded.extend_from_slice(&tail);
        }
        encoded
    }

    fn push_pool_key(data: &mut Vec<u8>, key: &PoolKey) {
        super::super::v4::state::push_address(data, key.currency0);
        super::super::v4::state::push_address(data, key.currency1);
        super::super::v4::state::push_u256(data, U256::from(key.fee));
        super::super::v4::state::push_i24(data, key.tick_spacing);
        super::super::v4::state::push_address(data, key.hooks);
    }

    fn decoded(to: Address, data: Vec<u8>, hash_byte: u8) -> DecodedTx {
        DecodedTx {
            tx_type: 2,
            hash: B256::repeat_byte(hash_byte),
            to: Some(to),
            nonce: 1,
            gas_limit: 1_000_000,
            value: U256::ZERO,
            data,
            raw: Vec::new(),
        }
    }

    fn direct_initialize(key: &PoolKey, sqrt_price_x96: U256) -> Vec<u8> {
        let mut data =
            selector("initialize((address,address,uint24,int24,address),uint160)").to_vec();
        push_pool_key(&mut data, key);
        super::super::v4::state::push_u256(&mut data, sqrt_price_x96);
        data
    }

    fn position_initialize(key: &PoolKey, sqrt_price_x96: U256) -> Vec<u8> {
        let mut data =
            selector("initializePool((address,address,uint24,int24,address),uint160)").to_vec();
        push_pool_key(&mut data, key);
        super::super::v4::state::push_u256(&mut data, sqrt_price_x96);
        data
    }

    fn direct_modify_liquidities(key: &PoolKey) -> Vec<u8> {
        let mut mint = Vec::new();
        push_pool_key(&mut mint, key);
        super::super::v4::state::push_i24(&mut mint, -60);
        super::super::v4::state::push_i24(&mut mint, 60);
        super::super::v4::state::push_u256(&mut mint, U256::from(1_000_000_u64));
        super::super::v4::state::push_u256(&mut mint, U256::ZERO);
        super::super::v4::state::push_u256(&mut mint, U256::ZERO);
        super::super::v4::state::push_address(&mut mint, Address::with_last_byte(0xbb));
        super::super::v4::state::push_u256(&mut mint, U256::from(12 * 32));
        super::super::v4::state::push_u256(&mut mint, U256::ZERO);

        let mut settle = Vec::new();
        super::super::v4::state::push_address(&mut settle, key.currency0);
        super::super::v4::state::push_address(&mut settle, key.currency1);
        let mut sweep = Vec::new();
        super::super::v4::state::push_address(&mut sweep, key.currency1);
        super::super::v4::state::push_address(&mut sweep, Address::with_last_byte(0xbb));

        let actions = [MINT_POSITION, SETTLE_PAIR, SWEEP];
        let encoded_actions = encode_bytes(&actions);
        let encoded_params = encode_bytes_array(&[mint, settle, sweep]);
        let mut unlock = Vec::new();
        super::super::v4::state::push_u256(&mut unlock, U256::from(64));
        super::super::v4::state::push_u256(&mut unlock, U256::from(64 + encoded_actions.len()));
        unlock.extend_from_slice(&encoded_actions);
        unlock.extend_from_slice(&encoded_params);

        let mut data = selector("modifyLiquidities(bytes,uint256)").to_vec();
        super::super::v4::state::push_u256(&mut data, U256::from(64));
        super::super::v4::state::push_u256(&mut data, U256::MAX);
        data.extend_from_slice(&encode_bytes(&unlock));
        data
    }

    #[test]
    fn signed_tick_decoding() {
        let mut word = [0xff; 32];
        word[29..].copy_from_slice(&(-60_i32).to_be_bytes()[1..]);
        assert_eq!(decode_i24(&word).unwrap(), -60);
    }

    #[test]
    fn token_filter_requires_abi_word() {
        let token = Address::with_last_byte(7);
        assert!(!contains_abi_address(token.as_slice(), token));
        let mut data = [0_u8; 32];
        data[12..].copy_from_slice(token.as_slice());
        assert!(contains_abi_address(&data, token));
    }

    #[test]
    fn pool_key_parsing_and_direction() {
        let mut data = Vec::new();
        let quote = Address::ZERO;
        let target = Address::with_last_byte(1);
        super::super::v4::state::push_address(&mut data, quote);
        super::super::v4::state::push_address(&mut data, target);
        super::super::v4::state::push_u256(&mut data, U256::from(3000));
        super::super::v4::state::push_i24(&mut data, 60);
        super::super::v4::state::push_address(&mut data, Address::ZERO);
        let key = decode_pool_key(&data, 0).unwrap();
        assert!(key.buy_direction(target, &[quote]).unwrap().zero_for_one);
    }

    #[test]
    fn mint_accepts_nonempty_liquidity_hook_data_without_reusing_it() {
        let mut params = Vec::new();
        super::super::v4::state::push_address(&mut params, Address::ZERO);
        super::super::v4::state::push_address(&mut params, Address::with_last_byte(1));
        super::super::v4::state::push_u256(&mut params, U256::from(3_000));
        super::super::v4::state::push_i24(&mut params, 60);
        super::super::v4::state::push_address(&mut params, Address::ZERO);
        super::super::v4::state::push_i24(&mut params, -60);
        super::super::v4::state::push_i24(&mut params, 60);
        super::super::v4::state::push_u256(&mut params, U256::from(1_000));
        super::super::v4::state::push_u256(&mut params, U256::ZERO);
        super::super::v4::state::push_u256(&mut params, U256::ZERO);
        super::super::v4::state::push_address(&mut params, Address::with_last_byte(2));
        super::super::v4::state::push_u256(&mut params, U256::from(12 * 32));
        super::super::v4::state::push_u256(&mut params, U256::from(2));
        params.extend_from_slice(&[0x12, 0x34]);

        let mint = decode_mint(&params).unwrap();
        assert_eq!(mint.liquidity, 1_000);
    }

    #[test]
    fn joins_direct_initialize_and_later_liquidity_by_pool_id() {
        let target = Address::with_last_byte(1);
        let position_manager = Address::with_last_byte(0x10);
        let pool_manager = Address::with_last_byte(0x20);
        let key = PoolKey {
            currency0: Address::ZERO,
            currency1: target,
            fee: 3_000,
            tick_spacing: 60,
            hooks: Address::with_last_byte(0x80),
        };
        let mut detector =
            Detector::new(target, position_manager, pool_manager, vec![Address::ZERO]);

        let initialization = decoded(
            pool_manager,
            direct_initialize(&key, U256::from(1_u128) << 96),
            1,
        );
        assert!(detector.inspect(&initialization).unwrap().is_none());
        assert_eq!(detector.initialized.len(), 1);

        let liquidity = decoded(position_manager, direct_modify_liquidities(&key), 2);
        let candidate = detector.inspect(&liquidity).unwrap().unwrap();
        assert_eq!(candidate.pool.key, key);
        assert_eq!(candidate.pool.key.hooks, Address::with_last_byte(0x80));
        assert_eq!(candidate.positions, 1);
        assert!(candidate.direction.zero_for_one);
        assert!(detector.initialized.is_empty());
    }

    #[test]
    fn decodes_position_manager_calls_inside_execute_wrapper() {
        let target = Address::with_last_byte(1);
        let position_manager = Address::with_last_byte(0x10);
        let pool_manager = Address::with_last_byte(0x20);
        let key = PoolKey {
            currency0: Address::ZERO,
            currency1: target,
            fee: 3_000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        };
        let inner_calls = [
            position_initialize(&key, U256::from(1_u128) << 96),
            direct_modify_liquidities(&key),
        ];
        let mut multicall = selector("multicall(bytes[])").to_vec();
        super::super::v4::state::push_u256(&mut multicall, U256::from(32));
        multicall.extend_from_slice(&encode_bytes_array(&inner_calls));

        let mut outer = selector("execute(address,bytes)").to_vec();
        super::super::v4::state::push_address(&mut outer, position_manager);
        super::super::v4::state::push_u256(&mut outer, U256::from(64));
        outer.extend_from_slice(&encode_bytes(&multicall));

        let mut detector =
            Detector::new(target, position_manager, pool_manager, vec![Address::ZERO]);
        assert_eq!(detector.embedded_position_calls(&outer).len(), 2);
        let transaction = decoded(Address::with_last_byte(0x30), outer, 3);
        let candidate = detector.inspect(&transaction).unwrap().unwrap();
        assert_eq!(candidate.pool.key, key);
        assert_eq!(candidate.positions, 1);
    }
}
