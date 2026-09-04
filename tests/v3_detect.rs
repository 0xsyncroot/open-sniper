//! Integration-style checks for the Uniswap V3 detector / CREATE2 helpers.
//!
//! Unit coverage also lives beside the modules under `src/v3/`.

use alloy_primitives::{Address, B256, U256, keccak256};
use open_sniper::{
    decoder::DecodedTx,
    v3::{Detector, V3PoolKey, compute_pool_address, simulate_exact_input, tick_spacing_for_fee},
    v4::math::{MIN_SQRT_PRICE, q96},
};

fn selector(signature: &str) -> [u8; 4] {
    keccak256(signature.as_bytes())[..4].try_into().unwrap()
}

fn push_address(out: &mut Vec<u8>, address: Address) {
    out.extend_from_slice(&[0_u8; 12]);
    out.extend_from_slice(address.as_slice());
}

fn push_u256(out: &mut Vec<u8>, value: U256) {
    out.extend_from_slice(&value.to_be_bytes::<32>());
}

fn push_i24(out: &mut Vec<u8>, value: i32) {
    let fill = if value < 0 { 0xff } else { 0 };
    out.extend_from_slice(&[fill; 29]);
    let raw = value.to_be_bytes();
    out.extend_from_slice(&raw[1..]);
}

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
fn create2_base_weth_usdc_fee_500() {
    let factory: Address = "0x33128a8fC17869897dcE68Ed026d694621f6FDfD"
        .parse()
        .unwrap();
    let weth: Address = "0x4200000000000000000000000000000000000006"
        .parse()
        .unwrap();
    let usdc: Address = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"
        .parse()
        .unwrap();
    let expected: Address = "0xd0b53d9277642d899df5c87a3966a349a798f224"
        .parse()
        .unwrap();
    assert_eq!(compute_pool_address(factory, weth, usdc, 500), expected);
    assert_eq!(tick_spacing_for_fee(500).unwrap(), 10);
}

#[test]
fn fixture_multicall_create_and_mint_detects_and_sims() {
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

    // Optional on-disk hex for operators debugging calldata layout.
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/v3/synthetic_multicall_create_mint.hex");
    if !fixture_path.exists() {
        std::fs::write(&fixture_path, hex::encode(&data)).unwrap();
    }

    let candidate = detector.inspect(&decoded(npm, data, 9)).unwrap().unwrap();
    assert_eq!(
        candidate.state.key,
        V3PoolKey::new(weth, target, 3_000).unwrap()
    );
    assert!(candidate.state.liquidity > 0);

    let sim = simulate_exact_input(
        &candidate.state,
        candidate.direction.zero_for_one,
        U256::from(1_000_000_000_000_u64),
        U256::from(MIN_SQRT_PRICE + 1),
    )
    .unwrap();
    assert!(sim.amount_out > U256::ZERO);
}

#[test]
fn mint_without_initialize_is_rejected() {
    let weth = Address::with_last_byte(1);
    let target = Address::with_last_byte(2);
    let npm = Address::with_last_byte(0x10);
    let factory = Address::with_last_byte(0x20);
    let mut detector = Detector::new(target, npm, factory, weth);
    let data = mint_call(
        weth,
        target,
        500,
        -10,
        10,
        U256::from(1_000_000_u64),
        U256::from(1_000_000_u64),
    );
    let err = detector.inspect(&decoded(npm, data, 7)).unwrap_err();
    assert!(err.to_string().contains("without pool initialize"));
}
