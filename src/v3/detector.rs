use std::collections::HashMap;

use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, bail};

use crate::{
    decoder::DecodedTx,
    v3::{
        pool_address::compute_pool_address,
        state::{BuyDirection, V3PoolKey, V3PoolState},
    },
    v4::math::{get_sqrt_price_at_tick, liquidity_for_amounts},
};

#[derive(Clone, Debug)]
pub struct V3LaunchCandidate {
    pub launch_tx_hash: B256,
    pub pool: Address,
    pub state: V3PoolState,
    pub direction: BuyDirection,
    pub positions: usize,
}

#[derive(Clone, Debug)]
pub struct Detector {
    target: Option<Address>,
    position_manager: Address,
    factory: Address,
    weth: Address,
    /// Fully initialized pools keyed by CREATE2 address.
    initialized: HashMap<Address, V3PoolState>,
    /// `createPool` seen without `initialize` yet.
    pending_keys: HashMap<Address, V3PoolKey>,
    /// Orphan `initialize(sqrt)` on a pool address before we know the key.
    init_prices: HashMap<Address, U256>,
}

impl Detector {
    #[must_use]
    pub fn new(
        target: Address,
        position_manager: Address,
        factory: Address,
        weth: Address,
    ) -> Self {
        Self {
            target: Some(target),
            position_manager,
            factory,
            weth,
            initialized: HashMap::new(),
            pending_keys: HashMap::new(),
            init_prices: HashMap::new(),
        }
    }

    #[must_use]
    pub fn for_replay(position_manager: Address, factory: Address, weth: Address) -> Self {
        Self {
            target: None,
            position_manager,
            factory,
            weth,
            initialized: HashMap::new(),
            pending_keys: HashMap::new(),
            init_prices: HashMap::new(),
        }
    }

    pub fn inspect(&mut self, tx: &DecodedTx) -> Result<Option<V3LaunchCandidate>> {
        let Some(to) = tx.to else {
            return Ok(None);
        };

        if to == self.factory {
            self.inspect_factory(tx)?;
            return Ok(None);
        }

        if selector_is(&tx.data, "initialize(uint160)") {
            self.cache_pool_initialize(to, &tx.data)?;
            return Ok(None);
        }

        if let Some(target) = self.target
            && to != self.position_manager
            && !contains_abi_address(&tx.data, target)
        {
            return Ok(None);
        }

        if to == self.position_manager {
            return self.inspect_position_manager(tx);
        }

        // Smart accounts / execute wrappers carry NPM destination + calldata.
        if !contains_abi_address(&tx.data, self.position_manager) {
            return Ok(None);
        }
        let calls = self.embedded_npm_calls(&tx.data);
        if calls.is_empty() {
            return Ok(None);
        }
        self.inspect_npm_calls(tx, calls)
    }

    fn inspect_factory(&mut self, tx: &DecodedTx) -> Result<()> {
        if !selector_is(&tx.data, "createPool(address,address,uint24)") {
            return Ok(());
        }
        let token_a = decode_address(word(&tx.data, 4)?)?;
        let token_b = decode_address(word(&tx.data, 4 + 32)?)?;
        let fee = decode_u24(word(&tx.data, 4 + 64)?)?;
        let key = V3PoolKey::new(token_a, token_b, fee)?;
        if !self.key_matches_filter(&key) {
            return Ok(());
        }
        let pool = compute_pool_address(self.factory, key.token0, key.token1, key.fee);
        if let Some(sqrt) = self.init_prices.remove(&pool) {
            let state = V3PoolState::initialized(key, sqrt)?;
            self.initialized.insert(pool, state);
        } else {
            self.pending_keys.insert(pool, key);
        }
        Ok(())
    }

    fn cache_pool_initialize(&mut self, pool: Address, data: &[u8]) -> Result<()> {
        require_selector(data, "initialize(uint160)")?;
        let sqrt = U256::from_be_slice(word(data, 4)?);
        if let Some(key) = self.pending_keys.remove(&pool) {
            let state = V3PoolState::initialized(key, sqrt)?;
            self.initialized.insert(pool, state);
        } else if self.initialized.contains_key(&pool) {
            // On-chain re-init reverts; keep the first observed price.
        } else {
            self.init_prices.insert(pool, sqrt);
        }
        Ok(())
    }

    fn inspect_position_manager(&mut self, tx: &DecodedTx) -> Result<Option<V3LaunchCandidate>> {
        let calls = if selector_is(&tx.data, "multicall(bytes[])") {
            decode_top_bytes_array(&tx.data)?
        } else if selector_is(
            &tx.data,
            "createAndInitializePoolIfNecessary(address,address,uint24,uint160)",
        ) || selector_is(
            &tx.data,
            "mint((address,address,uint24,int24,int24,uint256,uint256,uint256,uint256,address,uint256))",
        ) {
            vec![tx.data.as_slice()]
        } else {
            return Ok(None);
        };
        self.inspect_npm_calls(tx, calls)
    }

    fn embedded_npm_calls<'a>(&self, data: &'a [u8]) -> Vec<&'a [u8]> {
        // Mirror the V4 detector: scan for NPM selectors embedded in wrapper
        // calldata. Do not also expand multicall here — that would double-count
        // the same inner mint/create bytes that already appear in the scan.
        let create_init =
            selector("createAndInitializePoolIfNecessary(address,address,uint24,uint160)");
        let mint = selector(
            "mint((address,address,uint24,int24,int24,uint256,uint256,uint256,uint256,address,uint256))",
        );
        let mut calls = Vec::with_capacity(4);
        for offset in 0..data.len().saturating_sub(3) {
            let call = &data[offset..];
            if call.starts_with(&create_init) || call.starts_with(&mint) {
                calls.push(call);
            }
        }
        calls
    }

    fn inspect_npm_calls(
        &mut self,
        tx: &DecodedTx,
        calls: Vec<&[u8]>,
    ) -> Result<Option<V3LaunchCandidate>> {
        let mut same_tx_inits: HashMap<Address, V3PoolState> = HashMap::new();
        let mut pending_mints = Vec::new();

        for call in &calls {
            if selector_is(
                call,
                "createAndInitializePoolIfNecessary(address,address,uint24,uint160)",
            ) {
                let Some((pool, state)) = self.decode_create_and_initialize(call)? else {
                    continue;
                };
                same_tx_inits.insert(pool, state.clone());
                self.initialized.insert(pool, state);
                self.pending_keys.remove(&pool);
                self.init_prices.remove(&pool);
            } else if selector_is(
                call,
                "mint((address,address,uint24,int24,int24,uint256,uint256,uint256,uint256,address,uint256))",
            ) {
                if let Some(mint) = self.decode_mint(call)? {
                    pending_mints.push(mint);
                }
            } else {
                bail!("unrecognized NPM multicall operation");
            }
        }

        if pending_mints.is_empty() {
            return Ok(None);
        }

        let mint_pool = pending_mints[0].pool;
        if pending_mints.iter().any(|mint| mint.pool != mint_pool) {
            bail!("liquidity transaction references multiple V3 pools");
        }

        let mut state = if let Some(state) = same_tx_inits.get(&mint_pool) {
            state.clone()
        } else if let Some(state) = self.initialized.get(&mint_pool) {
            state.clone()
        } else if let Some(sqrt) = self.init_prices.get(&mint_pool).copied() {
            V3PoolState::initialized(pending_mints[0].key, sqrt)?
        } else {
            bail!("mint observed without pool initialize (sqrtPriceX96 unknown)");
        };

        if state.key != pending_mints[0].key {
            bail!("mint PoolKey does not match cached initialization");
        }

        for mint in &pending_mints {
            let liquidity = liquidity_for_amounts(
                state.sqrt_price_x96,
                get_sqrt_price_at_tick(mint.tick_lower)?,
                get_sqrt_price_at_tick(mint.tick_upper)?,
                mint.amount0_desired,
                mint.amount1_desired,
            )?;
            if liquidity == 0 {
                continue;
            }
            state.add_position(mint.tick_lower, mint.tick_upper, liquidity)?;
        }
        if state.liquidity == 0 {
            bail!("launch liquidity is not active at the initialized price");
        }

        let target = match self.target {
            Some(target) => target,
            None if state.key.token0 == self.weth && state.key.token1 != self.weth => {
                state.key.token1
            }
            None if state.key.token1 == self.weth && state.key.token0 != self.weth => {
                state.key.token0
            }
            None => bail!("replay pool does not have exactly one WETH quote asset"),
        };
        let direction = state.key.buy_direction(target, &[self.weth])?;
        self.initialized.remove(&mint_pool);
        self.pending_keys.remove(&mint_pool);
        self.init_prices.remove(&mint_pool);
        Ok(Some(V3LaunchCandidate {
            launch_tx_hash: tx.hash,
            pool: mint_pool,
            state,
            direction,
            positions: pending_mints.len(),
        }))
    }

    fn key_matches_filter(&self, key: &V3PoolKey) -> bool {
        if key.token0 != self.weth && key.token1 != self.weth {
            return false;
        }
        if let Some(target) = self.target {
            return key.token0 == target || key.token1 == target;
        }
        true
    }

    fn decode_create_and_initialize(&self, call: &[u8]) -> Result<Option<(Address, V3PoolState)>> {
        require_selector(
            call,
            "createAndInitializePoolIfNecessary(address,address,uint24,uint160)",
        )?;
        let token_a = decode_address(word(call, 4)?)?;
        let token_b = decode_address(word(call, 4 + 32)?)?;
        let fee = decode_u24(word(call, 4 + 64)?)?;
        let sqrt = U256::from_be_slice(word(call, 4 + 96)?);
        let key = V3PoolKey::new(token_a, token_b, fee)?;
        if !self.key_matches_filter(&key) {
            return Ok(None);
        }
        let pool = compute_pool_address(self.factory, key.token0, key.token1, key.fee);
        let state = V3PoolState::initialized(key, sqrt)?;
        Ok(Some((pool, state)))
    }

    fn decode_mint(&self, call: &[u8]) -> Result<Option<PendingMint>> {
        require_selector(
            call,
            "mint((address,address,uint24,int24,int24,uint256,uint256,uint256,uint256,address,uint256))",
        )?;
        // Static MintParams tuple is ABI-encoded inline after the selector.
        if call.len() < 4 + 11 * 32 {
            bail!("truncated V3 mint parameters");
        }
        let token0 = decode_address(word(call, 4)?)?;
        let token1 = decode_address(word(call, 4 + 32)?)?;
        let fee = decode_u24(word(call, 4 + 64)?)?;
        let tick_lower = decode_i24(word(call, 4 + 96)?)?;
        let tick_upper = decode_i24(word(call, 4 + 128)?)?;
        let amount0_desired = U256::from_be_slice(word(call, 4 + 160)?);
        let amount1_desired = U256::from_be_slice(word(call, 4 + 192)?);
        let key = V3PoolKey {
            token0,
            token1,
            fee,
        };
        key.validate()?;
        if !self.key_matches_filter(&key) {
            return Ok(None);
        }
        let pool = compute_pool_address(self.factory, key.token0, key.token1, key.fee);
        Ok(Some(PendingMint {
            pool,
            key,
            tick_lower,
            tick_upper,
            amount0_desired,
            amount1_desired,
        }))
    }
}

#[derive(Clone, Debug)]
struct PendingMint {
    pool: Address,
    key: V3PoolKey,
    tick_lower: i32,
    tick_upper: i32,
    amount0_desired: U256,
    amount1_desired: U256,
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
    let fill = if value[0] & 0x80 != 0 { 0xff } else { 0 };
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
    use crate::v3::state::{push_address, push_i24, push_u256};
    use crate::v4::math::q96;

    fn encode_bytes(value: &[u8]) -> Vec<u8> {
        let mut encoded = Vec::new();
        push_u256(&mut encoded, U256::from(value.len()));
        encoded.extend_from_slice(value);
        encoded.resize(encoded.len().next_multiple_of(32), 0);
        encoded
    }

    fn encode_bytes_array(values: &[Vec<u8>]) -> Vec<u8> {
        let mut encoded = Vec::new();
        push_u256(&mut encoded, U256::from(values.len()));
        let mut relative = values.len() * 32;
        let tails: Vec<Vec<u8>> = values.iter().map(|value| encode_bytes(value)).collect();
        for tail in &tails {
            push_u256(&mut encoded, U256::from(relative));
            relative += tail.len();
        }
        for tail in tails {
            encoded.extend_from_slice(&tail);
        }
        encoded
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

    fn create_and_initialize(token0: Address, token1: Address, fee: u32, sqrt: U256) -> Vec<u8> {
        let mut data =
            selector("createAndInitializePoolIfNecessary(address,address,uint24,uint160)").to_vec();
        push_address(&mut data, token0);
        push_address(&mut data, token1);
        push_u256(&mut data, U256::from(fee));
        push_u256(&mut data, sqrt);
        data
    }

    fn mint_call(
        token0: Address,
        token1: Address,
        fee: u32,
        tick_lower: i32,
        tick_upper: i32,
        amount0: U256,
        amount1: U256,
    ) -> Vec<u8> {
        let mut data = selector(
            "mint((address,address,uint24,int24,int24,uint256,uint256,uint256,uint256,address,uint256))",
        )
        .to_vec();
        push_address(&mut data, token0);
        push_address(&mut data, token1);
        push_u256(&mut data, U256::from(fee));
        push_i24(&mut data, tick_lower);
        push_i24(&mut data, tick_upper);
        push_u256(&mut data, amount0);
        push_u256(&mut data, amount1);
        push_u256(&mut data, U256::ZERO);
        push_u256(&mut data, U256::ZERO);
        push_address(&mut data, Address::with_last_byte(0xbb));
        push_u256(&mut data, U256::MAX);
        data
    }

    #[test]
    fn selectors_match_keccak() {
        assert_eq!(
            hex::encode(selector("createPool(address,address,uint24)")),
            "a1671295"
        );
        assert_eq!(
            hex::encode(selector(
                "createAndInitializePoolIfNecessary(address,address,uint24,uint160)"
            )),
            "13ead562"
        );
        assert_eq!(
            hex::encode(selector(
                "mint((address,address,uint24,int24,int24,uint256,uint256,uint256,uint256,address,uint256))"
            )),
            "88316456"
        );
        assert_eq!(hex::encode(selector("multicall(bytes[])")), "ac9650d8");
        assert_eq!(hex::encode(selector("initialize(uint160)")), "f637731d");
    }

    #[test]
    fn multicall_create_and_mint_fires() {
        let weth = Address::with_last_byte(1);
        let target = Address::with_last_byte(2);
        let npm = Address::with_last_byte(0x10);
        let factory = Address::with_last_byte(0x20);
        let mut detector = Detector::new(target, npm, factory, weth);

        let inner = [
            create_and_initialize(weth, target, 3_000, q96()),
            mint_call(
                weth,
                target,
                3_000,
                -60,
                60,
                U256::from(1_000_000_000_000_000_000_u128),
                U256::from(1_000_000_000_000_000_000_u128),
            ),
        ];
        let mut data = selector("multicall(bytes[])").to_vec();
        push_u256(&mut data, U256::from(32));
        data.extend_from_slice(&encode_bytes_array(&inner));

        let candidate = detector.inspect(&decoded(npm, data, 1)).unwrap().unwrap();
        assert_eq!(candidate.positions, 1);
        assert!(candidate.state.liquidity > 0);
        assert!(candidate.direction.zero_for_one);
        assert_eq!(
            candidate.pool,
            compute_pool_address(factory, weth, target, 3_000)
        );
    }

    #[test]
    fn mint_without_init_rejects() {
        let weth = Address::with_last_byte(1);
        let target = Address::with_last_byte(2);
        let npm = Address::with_last_byte(0x10);
        let factory = Address::with_last_byte(0x20);
        let mut detector = Detector::new(target, npm, factory, weth);
        let data = mint_call(
            weth,
            target,
            3_000,
            -60,
            60,
            U256::from(1_000_000_u64),
            U256::from(1_000_000_u64),
        );
        let err = detector.inspect(&decoded(npm, data, 2)).unwrap_err();
        assert!(
            err.to_string()
                .contains("mint observed without pool initialize"),
            "{err}"
        );
    }

    #[test]
    fn joins_create_pool_initialize_and_later_mint() {
        let weth = Address::with_last_byte(1);
        let target = Address::with_last_byte(2);
        let npm = Address::with_last_byte(0x10);
        let factory = Address::with_last_byte(0x20);
        let pool = compute_pool_address(factory, weth, target, 3_000);
        let mut detector = Detector::new(target, npm, factory, weth);

        let mut create = selector("createPool(address,address,uint24)").to_vec();
        push_address(&mut create, weth);
        push_address(&mut create, target);
        push_u256(&mut create, U256::from(3_000_u32));
        assert!(
            detector
                .inspect(&decoded(factory, create, 1))
                .unwrap()
                .is_none()
        );

        let mut init = selector("initialize(uint160)").to_vec();
        push_u256(&mut init, q96());
        assert!(detector.inspect(&decoded(pool, init, 2)).unwrap().is_none());
        assert!(detector.initialized.contains_key(&pool));

        let mint = mint_call(
            weth,
            target,
            3_000,
            -60,
            60,
            U256::from(1_000_000_000_000_000_000_u128),
            U256::from(1_000_000_000_000_000_000_u128),
        );
        let candidate = detector.inspect(&decoded(npm, mint, 3)).unwrap().unwrap();
        assert_eq!(candidate.pool, pool);
        assert!(candidate.state.liquidity > 0);
    }

    #[test]
    fn out_of_range_mint_rejects() {
        let weth = Address::with_last_byte(1);
        let target = Address::with_last_byte(2);
        let npm = Address::with_last_byte(0x10);
        let factory = Address::with_last_byte(0x20);
        let mut detector = Detector::new(target, npm, factory, weth);
        let inner = [
            create_and_initialize(weth, target, 3_000, q96()),
            mint_call(
                weth,
                target,
                3_000,
                60,
                120,
                U256::from(0),
                U256::from(1_000_000_000_000_000_000_u128),
            ),
        ];
        let mut data = selector("multicall(bytes[])").to_vec();
        push_u256(&mut data, U256::from(32));
        data.extend_from_slice(&encode_bytes_array(&inner));
        let err = detector.inspect(&decoded(npm, data, 4)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "launch liquidity is not active at the initialized price"
        );
    }

    #[test]
    fn embedded_npm_calls_inside_execute_wrapper() {
        let weth = Address::with_last_byte(1);
        let target = Address::with_last_byte(2);
        let npm = Address::with_last_byte(0x10);
        let factory = Address::with_last_byte(0x20);
        let mut detector = Detector::new(target, npm, factory, weth);

        let inner = [
            create_and_initialize(weth, target, 3_000, q96()),
            mint_call(
                weth,
                target,
                3_000,
                -60,
                60,
                U256::from(1_000_000_000_000_000_000_u128),
                U256::from(1_000_000_000_000_000_000_u128),
            ),
        ];
        let mut multicall = selector("multicall(bytes[])").to_vec();
        push_u256(&mut multicall, U256::from(32));
        multicall.extend_from_slice(&encode_bytes_array(&inner));

        let mut outer = selector("execute(address,bytes)").to_vec();
        push_address(&mut outer, npm);
        push_u256(&mut outer, U256::from(64));
        outer.extend_from_slice(&encode_bytes(&multicall));

        let candidate = detector
            .inspect(&decoded(Address::with_last_byte(0x30), outer, 5))
            .unwrap()
            .unwrap();
        assert_eq!(candidate.positions, 1);
        assert!(candidate.state.liquidity > 0);
    }
}
