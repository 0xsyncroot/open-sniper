use alloy_primitives::{Address, B256, U256, keccak256};

/// Uniswap V3 Pool init code hash (canonical across deployments that use the
/// standard Pool bytecode, including Base).
pub const POOL_INIT_CODE_HASH: B256 = B256::new(hex32(
    "e34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54",
));

/// CREATE2 pool address for `(token0, token1, fee)` on `factory`.
///
/// `token0` / `token1` must already be sorted (`token0 < token1`).
#[must_use]
pub fn compute_pool_address(
    factory: Address,
    token0: Address,
    token1: Address,
    fee: u32,
) -> Address {
    debug_assert!(token0 < token1);
    let mut encoded = [0_u8; 96];
    encoded[12..32].copy_from_slice(token0.as_slice());
    encoded[44..64].copy_from_slice(token1.as_slice());
    encoded[64..96].copy_from_slice(&U256::from(fee).to_be_bytes::<32>());
    let salt = keccak256(encoded);

    let mut preimage = [0_u8; 85];
    preimage[0] = 0xff;
    preimage[1..21].copy_from_slice(factory.as_slice());
    preimage[21..53].copy_from_slice(salt.as_slice());
    preimage[53..85].copy_from_slice(POOL_INIT_CODE_HASH.as_slice());
    Address::from_slice(&keccak256(preimage)[12..])
}

const fn hex32(value: &str) -> [u8; 32] {
    let bytes = value.as_bytes();
    let mut out = [0_u8; 32];
    let mut index = 0;
    while index < 32 {
        out[index] = (hex_nibble(bytes[index * 2]) << 4) | hex_nibble(bytes[index * 2 + 1]);
        index += 1;
    }
    out
}

const fn hex_nibble(value: u8) -> u8 {
    match value {
        b'0'..=b'9' => value - b'0',
        b'a'..=b'f' => value - b'a' + 10,
        b'A'..=b'F' => value - b'A' + 10,
        _ => panic!("invalid hex literal"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_weth_usdc_fee_500_matches_canonical_pool() {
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
        assert!(weth < usdc);
        assert_eq!(compute_pool_address(factory, weth, usdc, 500), expected);
    }
}
