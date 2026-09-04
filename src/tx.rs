use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, bail};

use crate::{signer::LocalSigner, v4::state::PoolKey};

#[derive(Clone, Debug)]
pub struct TransactionTemplate {
    pub chain_id: u64,
    pub to: Address,
    pub gas_limit: u64,
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
}

#[derive(Clone, Debug)]
pub struct SnipeCall {
    pub pool_key: PoolKey,
    pub zero_for_one: bool,
    pub amount_in: U256,
    pub min_amount_out: U256,
    pub sqrt_price_limit_x96: U256,
    pub max_block_number: u64,
    pub max_spend: U256,
    pub expected_pool_id: B256,
    pub expected_hook_codehash: B256,
    pub expected_buy_hook_data_hash: B256,
    pub expected_sell_hook_data_hash: B256,
    pub enable_sell_probe: bool,
    pub sell_probe_bps: u16,
    pub min_probe_return_bps: u16,
    pub buy_hook_data: Vec<u8>,
    pub sell_hook_data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct SignedTransaction {
    pub raw: Vec<u8>,
    pub hash: B256,
    pub nonce: u64,
}

#[derive(Clone, Debug)]
pub struct V3SnipeCall {
    pub pool: Address,
    pub expected_token_out: Address,
    pub amount_in: U256,
    pub min_amount_out: U256,
    pub sqrt_price_limit_x96: U256,
    pub max_block_number: u64,
    pub enable_sell_probe: bool,
    pub sell_probe_bps: u16,
    pub min_probe_return_bps: u16,
}

impl TransactionTemplate {
    pub fn sign_snipe(
        &self,
        signer: &LocalSigner,
        nonce: u64,
        call: &SnipeCall,
    ) -> Result<SignedTransaction> {
        if call.amount_in > U256::from(u128::MAX)
            || call.min_amount_out > U256::from(u128::MAX)
            || call.sqrt_price_limit_x96 >= (U256::from(1_u8) << 160)
        {
            bail!("executor call value exceeds Solidity field width");
        }
        let data = encode_snipe(call);
        self.sign_call(signer, nonce, call.max_spend, &data)
    }

    pub fn sign_v3_snipe(
        &self,
        signer: &LocalSigner,
        nonce: u64,
        call: &V3SnipeCall,
    ) -> Result<SignedTransaction> {
        if call.amount_in > U256::from(u128::MAX)
            || call.min_amount_out > U256::from(u128::MAX)
            || call.sqrt_price_limit_x96 >= (U256::from(1_u8) << 160)
        {
            bail!("V3 executor call value exceeds Solidity field width");
        }
        let data = encode_v3_snipe(call);
        self.sign_call(signer, nonce, U256::ZERO, &data)
    }

    /// Sign an arbitrary EIP-1559 contract call using the already prepared fee
    /// and chain template. This is shared by the V4 executor and direct SeaDrop
    /// public mints so both hot paths use the same small local signer.
    pub fn sign_call(
        &self,
        signer: &LocalSigner,
        nonce: u64,
        value: U256,
        data: &[u8],
    ) -> Result<SignedTransaction> {
        let fields = vec![
            rlp_u256(U256::from(self.chain_id)),
            rlp_u256(U256::from(nonce)),
            rlp_u256(U256::from(self.max_priority_fee_per_gas)),
            rlp_u256(U256::from(self.max_fee_per_gas)),
            rlp_u256(U256::from(self.gas_limit)),
            rlp_bytes(self.to.as_slice()),
            rlp_u256(value),
            rlp_bytes(data),
            rlp_list(&[]),
        ];
        let unsigned_body = rlp_list(&fields);
        let mut signing_payload = Vec::with_capacity(unsigned_body.len() + 1);
        signing_payload.push(2);
        signing_payload.extend_from_slice(&unsigned_body);
        let signature = signer.sign_hash(keccak256(&signing_payload))?;

        let mut signed_fields = fields;
        signed_fields.push(rlp_u256(U256::from(signature.y_parity)));
        signed_fields.push(rlp_bytes(trim_zeros(signature.r.as_slice())));
        signed_fields.push(rlp_bytes(trim_zeros(signature.s.as_slice())));
        let body = rlp_list(&signed_fields);
        let mut raw = Vec::with_capacity(body.len() + 1);
        raw.push(2);
        raw.extend_from_slice(&body);
        Ok(SignedTransaction {
            hash: keccak256(&raw),
            raw,
            nonce,
        })
    }
}

#[must_use]
pub fn encode_snipe(call: &SnipeCall) -> Vec<u8> {
    let signature = "snipe(((address,address,uint24,int24,address),bool,uint128,uint128,uint160,uint256,uint256,bytes32,bytes32,bytes32,bytes32,bool,uint16,uint16,bytes,bytes))";
    const HEAD_WORDS: usize = 20;
    let buy_tail = padded_dynamic_len(call.buy_hook_data.len());
    let sell_tail = padded_dynamic_len(call.sell_hook_data.len());
    let mut out = Vec::with_capacity(4 + 32 + HEAD_WORDS * 32 + buy_tail + sell_tail);
    out.extend_from_slice(&keccak256(signature.as_bytes())[..4]);
    // SnipeParams is dynamic after adding bytes fields, so the single function
    // argument is an offset to the tuple body.
    push_word(&mut out, U256::from(32));
    out.extend_from_slice(&call.pool_key.abi_encode());
    push_word(&mut out, U256::from(call.zero_for_one));
    push_word(&mut out, call.amount_in);
    push_word(&mut out, call.min_amount_out);
    push_word(&mut out, call.sqrt_price_limit_x96);
    push_word(&mut out, U256::from(call.max_block_number));
    push_word(&mut out, call.max_spend);
    out.extend_from_slice(call.expected_pool_id.as_slice());
    out.extend_from_slice(call.expected_hook_codehash.as_slice());
    out.extend_from_slice(call.expected_buy_hook_data_hash.as_slice());
    out.extend_from_slice(call.expected_sell_hook_data_hash.as_slice());
    push_word(&mut out, U256::from(call.enable_sell_probe));
    push_word(&mut out, U256::from(call.sell_probe_bps));
    push_word(&mut out, U256::from(call.min_probe_return_bps));
    push_word(&mut out, U256::from(HEAD_WORDS * 32));
    push_word(&mut out, U256::from(HEAD_WORDS * 32 + buy_tail));
    push_dynamic_bytes(&mut out, &call.buy_hook_data);
    push_dynamic_bytes(&mut out, &call.sell_hook_data);
    out
}

#[must_use]
pub fn encode_v3_snipe(call: &V3SnipeCall) -> Vec<u8> {
    let signature = "snipe(address,address,uint256,uint256,uint160,uint64,uint32)";
    const HEAD_WORDS: usize = 7;
    let mut out = Vec::with_capacity(4 + HEAD_WORDS * 32);
    out.extend_from_slice(&keccak256(signature.as_bytes())[..4]);
    push_address_word(&mut out, call.pool);
    push_address_word(&mut out, call.expected_token_out);
    push_word(&mut out, call.amount_in);
    push_word(&mut out, call.min_amount_out);
    push_word(&mut out, call.sqrt_price_limit_x96);
    push_word(&mut out, U256::from(call.max_block_number));
    let probe_config = if call.enable_sell_probe {
        (u32::from(call.sell_probe_bps) << 16) | u32::from(call.min_probe_return_bps)
    } else {
        0
    };
    push_word(&mut out, U256::from(probe_config));
    out
}

fn push_address_word(out: &mut Vec<u8>, address: Address) {
    out.extend_from_slice(&[0_u8; 12]);
    out.extend_from_slice(address.as_slice());
}

fn padded_dynamic_len(length: usize) -> usize {
    32 + length.div_ceil(32) * 32
}

fn push_dynamic_bytes(out: &mut Vec<u8>, value: &[u8]) {
    push_word(out, U256::from(value.len()));
    out.extend_from_slice(value);
    out.resize(out.len() + (32 - value.len() % 32) % 32, 0);
}

fn push_word(out: &mut Vec<u8>, value: U256) {
    out.extend_from_slice(&value.to_be_bytes::<32>());
}

fn rlp_u256(value: U256) -> Vec<u8> {
    if value.is_zero() {
        return vec![0x80];
    }
    let bytes = value.to_be_bytes::<32>();
    rlp_bytes(trim_zeros(&bytes))
}

fn trim_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    &bytes[first..]
}

fn rlp_bytes(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() == 1 && bytes[0] < 0x80 {
        return bytes.to_vec();
    }
    let mut out = rlp_header(bytes.len(), 0x80);
    out.extend_from_slice(bytes);
    out
}

fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let length = items.iter().map(Vec::len).sum();
    let mut out = rlp_header(length, 0xc0);
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

fn rlp_header(length: usize, offset: u8) -> Vec<u8> {
    if length < 56 {
        return vec![offset + u8::try_from(length).unwrap()];
    }
    let bytes = length.to_be_bytes();
    let body = trim_zeros(&bytes);
    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(offset + 55 + u8::try_from(body.len()).unwrap());
    out.extend_from_slice(body);
    out
}

pub fn decode_hex_quantity(value: &str) -> Result<U256> {
    let value = value.strip_prefix("0x").unwrap_or(value);
    if value.is_empty() {
        return Ok(U256::ZERO);
    }
    U256::from_str_radix(value, 16).context("invalid RPC hex quantity")
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;

    use super::*;

    fn call() -> SnipeCall {
        let key = PoolKey {
            currency0: Address::ZERO,
            currency1: Address::with_last_byte(1),
            fee: 3000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        };
        SnipeCall {
            expected_pool_id: key.id(),
            pool_key: key,
            zero_for_one: true,
            amount_in: U256::from(1000),
            min_amount_out: U256::from(900),
            sqrt_price_limit_x96: U256::from(100),
            max_block_number: 10,
            max_spend: U256::from(1000),
            expected_hook_codehash: B256::ZERO,
            expected_buy_hook_data_hash: keccak256([]),
            expected_sell_hook_data_hash: keccak256([]),
            enable_sell_probe: false,
            sell_probe_bps: 50,
            min_probe_return_bps: 9000,
            buy_hook_data: vec![],
            sell_hook_data: vec![],
        }
    }

    #[test]
    fn executor_dynamic_encoding_has_valid_offsets() {
        let mut call = call();
        call.buy_hook_data = vec![0x12, 0x34];
        call.sell_hook_data = vec![0x56; 33];
        let encoded = encode_snipe(&call);
        assert_eq!(&encoded[..4], &[0xa6, 0x52, 0xb5, 0x3a]);
        let argument_start = 4;
        let tuple_start = argument_start + 32;
        assert_eq!(
            U256::from_be_slice(&encoded[argument_start..tuple_start]),
            U256::from(32)
        );

        let buy_offset_word = tuple_start + 18 * 32;
        let sell_offset_word = tuple_start + 19 * 32;
        let buy_offset = usize::try_from(U256::from_be_slice(
            &encoded[buy_offset_word..buy_offset_word + 32],
        ))
        .unwrap();
        let sell_offset = usize::try_from(U256::from_be_slice(
            &encoded[sell_offset_word..sell_offset_word + 32],
        ))
        .unwrap();
        assert_eq!(buy_offset, 20 * 32);
        assert_eq!(sell_offset, 20 * 32 + 64);
        assert_eq!(
            U256::from_be_slice(&encoded[tuple_start + buy_offset..tuple_start + buy_offset + 32]),
            U256::from(2)
        );
        assert_eq!(
            U256::from_be_slice(
                &encoded[tuple_start + sell_offset..tuple_start + sell_offset + 32]
            ),
            U256::from(33)
        );
        assert_eq!(encoded.len(), 4 + 32 + 20 * 32 + 64 + 96);
    }

    #[test]
    fn locally_signs_eip1559() {
        let signer = LocalSigner::from_hex(format!("{:064x}", 1)).unwrap();
        let template = TransactionTemplate {
            chain_id: 4663,
            to: Address::with_last_byte(2),
            gas_limit: 500_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
        };
        let signed = template.sign_snipe(&signer, 7, &call()).unwrap();
        assert_eq!(signed.raw[0], 2);
        assert_eq!(signed.hash, keccak256(&signed.raw));
    }

    #[test]
    fn locally_signs_arbitrary_contract_call() {
        let signer = LocalSigner::from_hex(format!("{:064x}", 1)).unwrap();
        let template = TransactionTemplate {
            chain_id: 8453,
            to: Address::with_last_byte(3),
            gas_limit: 500_000,
            max_fee_per_gas: 2_000_000,
            max_priority_fee_per_gas: 1_000_000,
        };
        let signed = template
            .sign_call(&signer, 9, U256::from(123), &[0x16, 0x1a, 0xc2, 0x1f])
            .unwrap();
        assert_eq!(signed.raw[0], 2);
        assert_eq!(signed.nonce, 9);
        assert_eq!(signed.hash, keccak256(&signed.raw));
    }

    #[test]
    fn locally_signs_v3_snipe() {
        let signer = LocalSigner::from_hex(format!("{:064x}", 1)).unwrap();
        let template = TransactionTemplate {
            chain_id: 8453,
            to: Address::with_last_byte(4),
            gas_limit: 500_000,
            max_fee_per_gas: 2_000_000,
            max_priority_fee_per_gas: 1_000_000,
        };
        let call = V3SnipeCall {
            pool: Address::with_last_byte(5),
            expected_token_out: Address::with_last_byte(6),
            amount_in: U256::from(1_000_000_000_000_000_u64),
            min_amount_out: U256::from(1),
            sqrt_price_limit_x96: U256::from(4_295_128_740_u64),
            max_block_number: 99,
            enable_sell_probe: true,
            sell_probe_bps: 50,
            min_probe_return_bps: 9000,
        };
        let encoded = encode_v3_snipe(&call);
        assert_eq!(encoded.len(), 4 + 7 * 32);
        let signed = template.sign_v3_snipe(&signer, 1, &call).unwrap();
        assert_eq!(signed.raw[0], 2);
        assert_eq!(signed.hash, keccak256(&signed.raw));
    }

    #[test]
    fn parses_rpc_quantity() {
        assert_eq!(decode_hex_quantity("0x10").unwrap(), U256::from(16));
    }
}
