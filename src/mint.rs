use std::{env, path::PathBuf, str::FromStr, time::Duration};

use alloy_primitives::{Address, B256, U256, keccak256, utils::parse_ether};
use anyhow::{Context, Result, anyhow, bail};

use crate::{decoder::DecodedTx, submit::RpcClient};

pub const SEADROP: Address = Address::new(hex_literal("00005ea00ac477b1030ce78506496e8c2de24bf5"));
pub const OPENSEA_FEE_RECIPIENT: Address =
    Address::new(hex_literal("0000a26b00c1f0df003000390027140000faa719"));
pub const OPENSEA_COLLECTION_IMPLEMENTATION: Address =
    Address::new(hex_literal("09a26fc8fcef18192e267d7a6da9dfb4be81dd6a"));

const RH_CHAIN_ID: u64 = 4663;
const BASE_CHAIN_ID: u64 = 8453;
const SHAPE_CHAIN_ID: u64 = 360;

const RH_RPC: &str = "https://rpc.mainnet.chain.robinhood.com";
const RH_SUBMIT: &str = "https://sequencer.mainnet.chain.robinhood.com";
const RH_FEED: &str = "wss://feed.mainnet.chain.robinhood.com";
const BASE_RPC: &str = "https://mainnet-preconf.base.org";
const SHAPE_RPC: &str = "https://mainnet.shape.network";

const RH_SEADROP_CODEHASH: &str =
    "53e4b9339cf624803c9a7d0195576cca5b917920813508d86b3eb93dcbabeb5c";
const BASE_SEADROP_CODEHASH: &str =
    "2151e8d092f04e5cf00576bf5e6b92a0fc15b0013dc8c08b68934048d39ac1fc";
const SHAPE_SEADROP_CODEHASH: &str =
    "c160fdadca929721dff2d930142088d260cc86290e7be92a35a11eaf48299423";
const OPENSEA_COLLECTION_PROXY_CODEHASH: &str =
    "e3e252831cdd0c11e1327d04a57ddd9bfa11ef49d50edb524040d98bfb228bc4";
const OPENSEA_COLLECTION_IMPLEMENTATION_CODEHASH: &str =
    "da60742d810ae5de9c087af2e82b05fb84e9112cfade927fca0db6490ea52519";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MintChain {
    Robinhood,
    Base,
    Shape,
}

impl MintChain {
    #[must_use]
    pub const fn chain_id(self) -> u64 {
        match self {
            Self::Robinhood => RH_CHAIN_ID,
            Self::Base => BASE_CHAIN_ID,
            Self::Shape => SHAPE_CHAIN_ID,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Robinhood => "robinhood",
            Self::Base => "base",
            Self::Shape => "shape",
        }
    }

    #[must_use]
    pub const fn default_rpc(self) -> &'static str {
        match self {
            Self::Robinhood => RH_RPC,
            Self::Base => BASE_RPC,
            Self::Shape => SHAPE_RPC,
        }
    }

    #[must_use]
    pub const fn default_submit_rpc(self) -> &'static str {
        match self {
            Self::Robinhood => RH_SUBMIT,
            Self::Base => BASE_RPC,
            Self::Shape => SHAPE_RPC,
        }
    }

    #[must_use]
    pub const fn default_feed(self) -> Option<&'static str> {
        match self {
            Self::Robinhood => Some(RH_FEED),
            // Base's public preconf HTTP endpoint accepts submissions, but its
            // documented public WSS currently responds 405 from some regions.
            // Require an explicit Flashblocks-aware provider for activation
            // transaction sniping instead of silently falling back to blocks.
            Self::Base => None,
            Self::Shape => None,
        }
    }

    #[must_use]
    pub fn expected_seadrop_codehash(self) -> B256 {
        let value = match self {
            Self::Robinhood => RH_SEADROP_CODEHASH,
            Self::Base => BASE_SEADROP_CODEHASH,
            Self::Shape => SHAPE_SEADROP_CODEHASH,
        };
        B256::from_str(value).expect("hardcoded SeaDrop codehash")
    }
}

impl FromStr for MintChain {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rh" | "robinhood" | "robinhood-chain" => Ok(Self::Robinhood),
            "base" => Ok(Self::Base),
            "shape" => Ok(Self::Shape),
            _ => bail!("unsupported mint chain {value}; use robinhood, base or shape"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MintConfig {
    pub chain: MintChain,
    pub rpc_url: String,
    pub submit_rpc: String,
    pub fallback_submit_rpc: Option<String>,
    pub feed_url: Option<String>,
    pub quantity: u64,
    pub max_unit_price: Option<U256>,
    pub gas_limit: u64,
    pub max_fee_per_gas: Option<u128>,
    pub priority_fee_per_gas: Option<u128>,
    pub fee_recipient: Option<Address>,
    pub allow_unknown_collection: bool,
    pub trigger_offset: Duration,
    pub warmup_lead: Duration,
    pub keepalive_interval: Duration,
    pub request_timeout: Duration,
    pub telemetry_file: PathBuf,
    pub telemetry_capacity: usize,
    pub telemetry_flush_interval: Duration,
    pub telemetry_max_bytes: u64,
}

impl MintConfig {
    pub fn load(
        chain_override: Option<&str>,
        quantity_override: Option<u64>,
        max_price_override: Option<&str>,
    ) -> Result<Self> {
        dotenvy::dotenv().ok();
        let chain = chain_override
            .map(str::to_owned)
            .or_else(|| optional("MINT_CHAIN"))
            .unwrap_or_else(|| "robinhood".into())
            .parse()?;
        let quantity = quantity_override
            .or(optional_parse("MINT_QUANTITY")?)
            .unwrap_or(1);
        if quantity == 0 {
            bail!("mint quantity must be greater than zero");
        }
        let max_price = max_price_override
            .map(str::to_owned)
            .or_else(|| optional("MINT_MAX_UNIT_PRICE_ETH"));
        let max_unit_price = max_price
            .map(|value| parse_ether(&value).context("invalid MINT_MAX_UNIT_PRICE_ETH"))
            .transpose()?;
        let gas_limit = optional_parse("MINT_GAS_LIMIT")?.unwrap_or(500_000);
        if gas_limit == 0 {
            bail!("MINT_GAS_LIMIT must be greater than zero");
        }
        let trigger_offset_ms = optional_parse("MINT_TRIGGER_OFFSET_MS")?.unwrap_or(0_u64);
        let warmup_lead_ms = optional_parse("MINT_WARMUP_LEAD_MS")?.unwrap_or(5_000_u64);
        let keepalive_interval_ms = optional_parse("MINT_KEEPALIVE_MS")?.unwrap_or(30_000_u64);
        if warmup_lead_ms == 0 {
            bail!("MINT_WARMUP_LEAD_MS must be greater than zero");
        }
        if keepalive_interval_ms < 1_000 {
            bail!("MINT_KEEPALIVE_MS must be at least 1000");
        }
        Ok(Self {
            chain,
            rpc_url: optional("MINT_RPC_URL").unwrap_or_else(|| chain.default_rpc().into()),
            submit_rpc: optional("MINT_SUBMIT_RPC")
                .unwrap_or_else(|| chain.default_submit_rpc().into()),
            fallback_submit_rpc: optional("MINT_FALLBACK_RPC"),
            feed_url: optional("MINT_FEED").or_else(|| chain.default_feed().map(str::to_owned)),
            quantity,
            max_unit_price,
            gas_limit,
            max_fee_per_gas: optional_parse("MINT_MAX_FEE_PER_GAS_WEI")?,
            priority_fee_per_gas: optional_parse("MINT_PRIORITY_FEE_PER_GAS_WEI")?,
            fee_recipient: optional("MINT_FEE_RECIPIENT")
                .map(|value| value.parse().context("invalid MINT_FEE_RECIPIENT"))
                .transpose()?,
            allow_unknown_collection: optional_parse("MINT_ALLOW_UNKNOWN_COLLECTION")?
                .unwrap_or(false),
            trigger_offset: Duration::from_millis(trigger_offset_ms),
            warmup_lead: Duration::from_millis(warmup_lead_ms),
            keepalive_interval: Duration::from_millis(keepalive_interval_ms),
            request_timeout: Duration::from_millis(
                optional_parse("MINT_RPC_TIMEOUT_MS")?.unwrap_or(5_000),
            ),
            telemetry_file: PathBuf::from(
                optional("MINT_TELEMETRY_FILE")
                    .unwrap_or_else(|| "logs/open-sniper-mint.jsonl".into()),
            ),
            telemetry_capacity: optional_parse("TELEMETRY_CAPACITY")?.unwrap_or(4_096),
            telemetry_flush_interval: Duration::from_millis(
                optional_parse("TELEMETRY_FLUSH_MS")?.unwrap_or(250),
            ),
            telemetry_max_bytes: optional_parse("TELEMETRY_MAX_BYTES")?.unwrap_or(67_108_864),
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PublicDrop {
    pub mint_price: U256,
    pub start_time: u64,
    pub end_time: u64,
    pub max_total_mintable_by_wallet: u16,
    pub fee_bps: u16,
    pub restrict_fee_recipients: bool,
}

impl PublicDrop {
    #[must_use]
    pub fn configured(&self) -> bool {
        self.start_time != 0 && self.end_time != 0
    }

    #[must_use]
    pub fn active_at(&self, unix_seconds: u64) -> bool {
        self.configured() && unix_seconds >= self.start_time && unix_seconds <= self.end_time
    }

    pub fn total_value(&self, quantity: u64) -> Result<U256> {
        self.mint_price
            .checked_mul(U256::from(quantity))
            .ok_or_else(|| anyhow!("mint payment overflow"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MintStats {
    pub wallet_minted: U256,
    pub total_supply: U256,
    pub max_supply: U256,
}

#[derive(Clone, Debug)]
pub struct MintState {
    pub drop: PublicDrop,
    pub stats: MintStats,
    pub allowed_fee_recipients: Vec<Address>,
    pub fee_recipient: Address,
}

#[derive(Clone, Debug)]
pub struct DetectedDrop {
    pub drop: PublicDrop,
    pub fee_recipient: Address,
    pub transaction_hash: B256,
}

pub async fn load_state(
    rpc: &RpcClient,
    chain: MintChain,
    collection: Address,
    wallet: Address,
    configured_fee_recipient: Option<Address>,
    allow_unknown_collection: bool,
) -> Result<MintState> {
    let get_drop = encode_single_address_call("getPublicDrop(address)", collection);
    let get_stats = encode_single_address_call("getMintStats(address)", wallet);
    let get_recipients = encode_single_address_call("getAllowedFeeRecipients(address)", collection);
    let (
        collection_code,
        collection_implementation_code,
        seadrop_code,
        drop_data,
        stats_data,
        recipients_data,
    ) = tokio::try_join!(
        rpc.code(collection),
        rpc.code(OPENSEA_COLLECTION_IMPLEMENTATION),
        rpc.code(SEADROP),
        rpc.eth_call(SEADROP, &get_drop),
        rpc.eth_call(collection, &get_stats),
        rpc.eth_call(SEADROP, &get_recipients),
    )?;
    if collection_code.is_empty() {
        bail!("collection has no deployed bytecode");
    }
    let collection_codehash = keccak256(&collection_code);
    let expected_collection_codehash =
        B256::from_str(OPENSEA_COLLECTION_PROXY_CODEHASH).expect("hardcoded collection codehash");
    if collection_codehash == expected_collection_codehash {
        let expected_implementation_codehash =
            B256::from_str(OPENSEA_COLLECTION_IMPLEMENTATION_CODEHASH)
                .expect("hardcoded collection implementation codehash");
        let actual_implementation_codehash = keccak256(&collection_implementation_code);
        if actual_implementation_codehash != expected_implementation_codehash {
            bail!(
                "OpenSea collection implementation bytecode mismatch: expected {expected_implementation_codehash}, got {actual_implementation_codehash}"
            );
        }
    } else if !allow_unknown_collection {
        bail!(
            "collection codehash {collection_codehash} is not the pinned OpenSea SeaDrop proxy; set MINT_ALLOW_UNKNOWN_COLLECTION=true only after auditing custom collection code"
        );
    }
    let actual_codehash = keccak256(&seadrop_code);
    if actual_codehash != chain.expected_seadrop_codehash() {
        bail!(
            "SeaDrop bytecode mismatch on {}: expected {}, got {}",
            chain.name(),
            chain.expected_seadrop_codehash(),
            actual_codehash
        );
    }
    let drop = decode_public_drop_return(&drop_data)?;
    let stats = decode_mint_stats(&stats_data)?;
    let allowed_fee_recipients = decode_address_array(&recipients_data)?;
    let fee_recipient =
        choose_fee_recipient(&drop, configured_fee_recipient, &allowed_fee_recipients)?;
    Ok(MintState {
        drop,
        stats,
        allowed_fee_recipients,
        fee_recipient,
    })
}

pub fn validate_mint(state: &MintState, quantity: u64, max_unit_price: Option<U256>) -> Result<()> {
    if !state.drop.configured() {
        bail!("public drop is not configured yet");
    }
    if let Some(max_price) = max_unit_price
        && state.drop.mint_price > max_price
    {
        bail!(
            "mint price {} wei exceeds hard maximum {} wei",
            state.drop.mint_price,
            max_price
        );
    }
    let next_wallet_total = state
        .stats
        .wallet_minted
        .checked_add(U256::from(quantity))
        .context("wallet mint count overflow")?;
    if next_wallet_total > U256::from(state.drop.max_total_mintable_by_wallet) {
        bail!("quantity exceeds public-drop per-wallet limit");
    }
    let next_supply = state
        .stats
        .total_supply
        .checked_add(U256::from(quantity))
        .context("collection supply overflow")?;
    if next_supply > state.stats.max_supply {
        bail!("quantity exceeds collection max supply");
    }
    Ok(())
}

#[must_use]
pub fn encode_mint_public(collection: Address, fee_recipient: Address, quantity: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 4 * 32);
    out.extend_from_slice(&selector("mintPublic(address,address,address,uint256)"));
    push_address(&mut out, collection);
    push_address(&mut out, fee_recipient);
    push_address(&mut out, Address::ZERO);
    push_word(&mut out, U256::from(quantity));
    out
}

pub fn detect_public_drop_update(
    transaction: &DecodedTx,
    collection: Address,
    configured_fee_recipient: Option<Address>,
    previously_allowed: &[Address],
) -> Result<Option<DetectedDrop>> {
    let direct_selector =
        selector("updatePublicDrop(address,(uint80,uint48,uint48,uint16,uint16,bool))");
    let multi_selector = selector(
        "multiConfigure((uint256,string,string,address,(uint80,uint48,uint48,uint16,uint16,bool),string,(bytes32,string[],string),address,bytes32,address[],address[],address[],address[],address[],(uint80,uint16,uint48,uint48,uint8,uint32,uint16,bool)[],address[],address[],(uint80,uint24,uint40,uint40,uint40,uint16,uint16)[],address[]))",
    );
    let mut search_from = 0;
    while search_from + 4 <= transaction.data.len() {
        let Some(relative) = transaction.data[search_from..]
            .windows(4)
            .position(|window| window == direct_selector || window == multi_selector)
        else {
            return Ok(None);
        };
        let position = search_from + relative;
        let direct_target = transaction.to == Some(collection) && position == 0;
        let wrapped_target = contains_abi_address(&transaction.data[..position], collection);
        if direct_target || wrapped_target {
            let call = &transaction.data[position..];
            let decoded = if call.starts_with(&direct_selector) {
                decode_direct_update(call).map(|drop| (drop, Vec::new()))
            } else {
                decode_multi_configure(call)
            };
            if let Ok((drop, newly_allowed)) = decoded {
                let mut allowed = previously_allowed.to_vec();
                for recipient in newly_allowed {
                    if !allowed.contains(&recipient) {
                        allowed.push(recipient);
                    }
                }
                let fee_recipient =
                    choose_fee_recipient(&drop, configured_fee_recipient, &allowed)?;
                return Ok(Some(DetectedDrop {
                    drop,
                    fee_recipient,
                    transaction_hash: transaction.hash,
                }));
            }
        }
        search_from = position + 4;
    }
    Ok(None)
}

fn decode_direct_update(call: &[u8]) -> Result<PublicDrop> {
    if call.len() < 4 + 7 * 32 {
        bail!("truncated updatePublicDrop calldata");
    }
    if abi_address(word(call, 0)?)? != SEADROP {
        bail!("public drop update uses a non-canonical SeaDrop");
    }
    decode_public_drop_words(call, 1)
}

fn decode_multi_configure(call: &[u8]) -> Result<(PublicDrop, Vec<Address>)> {
    let tuple_offset = usize_from_word(word(call, 0)?)?;
    let body = 4_usize
        .checked_add(tuple_offset)
        .context("multiConfigure tuple offset overflow")?;
    if body < 4 || body + 24 * 32 > call.len() {
        bail!("truncated multiConfigure tuple");
    }
    if abi_address(word_at(call, body + 3 * 32)?)? != SEADROP {
        bail!("multiConfigure uses a non-canonical SeaDrop");
    }
    let drop = decode_public_drop_at(call, body + 4 * 32)?;
    let recipients_offset = usize_from_word(word_at(call, body + 14 * 32)?)?;
    let recipients_start = body
        .checked_add(recipients_offset)
        .context("fee-recipient offset overflow")?;
    let recipients = decode_address_array_at(call, recipients_start)?;
    Ok((drop, recipients))
}

fn choose_fee_recipient(
    drop: &PublicDrop,
    configured: Option<Address>,
    allowed: &[Address],
) -> Result<Address> {
    if !drop.restrict_fee_recipients {
        return Ok(configured.unwrap_or(OPENSEA_FEE_RECIPIENT));
    }
    if let Some(recipient) = configured {
        if allowed.contains(&recipient) {
            return Ok(recipient);
        }
        bail!("configured mint fee recipient is not allowed by this drop");
    }
    if allowed.contains(&OPENSEA_FEE_RECIPIENT) {
        return Ok(OPENSEA_FEE_RECIPIENT);
    }
    allowed
        .first()
        .copied()
        .context("drop restricts fee recipients but none are known")
}

fn decode_public_drop_return(data: &[u8]) -> Result<PublicDrop> {
    decode_public_drop_at(data, 0)
}

fn decode_public_drop_words(call: &[u8], first_word: usize) -> Result<PublicDrop> {
    decode_public_drop_at(call, 4 + first_word * 32)
}

fn decode_public_drop_at(data: &[u8], offset: usize) -> Result<PublicDrop> {
    let mint_price = U256::from_be_slice(word_at(data, offset)?);
    if mint_price >= (U256::from(1_u8) << 80) {
        bail!("mint price exceeds uint80");
    }
    Ok(PublicDrop {
        mint_price,
        start_time: narrow_u64(word_at(data, offset + 32)?, 48)?,
        end_time: narrow_u64(word_at(data, offset + 64)?, 48)?,
        max_total_mintable_by_wallet: narrow_u16(word_at(data, offset + 96)?)?,
        fee_bps: narrow_u16(word_at(data, offset + 128)?)?,
        restrict_fee_recipients: abi_bool(word_at(data, offset + 160)?)?,
    })
}

fn decode_mint_stats(data: &[u8]) -> Result<MintStats> {
    if data.len() < 96 {
        bail!("getMintStats returned truncated data");
    }
    Ok(MintStats {
        wallet_minted: U256::from_be_slice(&data[..32]),
        total_supply: U256::from_be_slice(&data[32..64]),
        max_supply: U256::from_be_slice(&data[64..96]),
    })
}

fn decode_address_array(data: &[u8]) -> Result<Vec<Address>> {
    if data.len() < 32 {
        bail!("address array result is truncated");
    }
    let offset = usize_from_word(&data[..32])?;
    decode_address_array_at(data, offset)
}

fn decode_address_array_at(data: &[u8], start: usize) -> Result<Vec<Address>> {
    let length = usize_from_word(word_at(data, start)?)?;
    if length > 256 {
        bail!("address array exceeds safety limit");
    }
    let end = start
        .checked_add(32)
        .and_then(|value| value.checked_add(length.checked_mul(32)?))
        .context("address array length overflow")?;
    if end > data.len() {
        bail!("address array is truncated");
    }
    (0..length)
        .map(|index| abi_address(&data[start + 32 + index * 32..start + 64 + index * 32]))
        .collect()
}

fn encode_single_address_call(signature: &str, address: Address) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&selector(signature));
    push_address(&mut out, address);
    out
}

fn selector(signature: &str) -> [u8; 4] {
    keccak256(signature.as_bytes())[..4]
        .try_into()
        .expect("four-byte selector")
}

fn word(call: &[u8], index: usize) -> Result<&[u8]> {
    word_at(call, 4 + index * 32)
}

fn word_at(data: &[u8], offset: usize) -> Result<&[u8]> {
    data.get(offset..offset + 32)
        .context("ABI word is truncated")
}

fn abi_address(word: &[u8]) -> Result<Address> {
    if word.len() != 32 || word[..12].iter().any(|byte| *byte != 0) {
        bail!("invalid ABI address");
    }
    Ok(Address::from_slice(&word[12..]))
}

fn abi_bool(word: &[u8]) -> Result<bool> {
    match U256::from_be_slice(word) {
        value if value.is_zero() => Ok(false),
        value if value == U256::from(1_u8) => Ok(true),
        _ => bail!("invalid ABI bool"),
    }
}

fn narrow_u64(word: &[u8], bits: usize) -> Result<u64> {
    let value = U256::from_be_slice(word);
    if value >= (U256::from(1_u8) << bits) {
        bail!("ABI integer exceeds uint{bits}");
    }
    u64::try_from(value).context("ABI integer exceeds u64")
}

fn narrow_u16(word: &[u8]) -> Result<u16> {
    u16::try_from(U256::from_be_slice(word)).context("ABI integer exceeds uint16")
}

fn usize_from_word(word: &[u8]) -> Result<usize> {
    usize::try_from(U256::from_be_slice(word)).context("ABI offset exceeds usize")
}

fn contains_abi_address(data: &[u8], address: Address) -> bool {
    data.windows(32)
        .any(|word| word[..12].iter().all(|byte| *byte == 0) && word[12..] == *address)
}

fn push_address(out: &mut Vec<u8>, address: Address) {
    out.extend_from_slice(&[0_u8; 12]);
    out.extend_from_slice(address.as_slice());
}

fn push_word(out: &mut Vec<u8>, value: U256) {
    out.extend_from_slice(&value.to_be_bytes::<32>());
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn optional_parse<T>(name: &str) -> Result<Option<T>>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    optional(name)
        .map(|value| value.parse().with_context(|| format!("invalid {name}")))
        .transpose()
}

const fn hex_literal(value: &str) -> [u8; 20] {
    let bytes = value.as_bytes();
    let mut out = [0_u8; 20];
    let mut index = 0;
    while index < 20 {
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

    fn word_u256(value: U256) -> [u8; 32] {
        value.to_be_bytes()
    }

    fn public_drop_words(drop: &PublicDrop) -> Vec<u8> {
        let mut out = Vec::new();
        for value in [
            drop.mint_price,
            U256::from(drop.start_time),
            U256::from(drop.end_time),
            U256::from(drop.max_total_mintable_by_wallet),
            U256::from(drop.fee_bps),
            U256::from(drop.restrict_fee_recipients),
        ] {
            out.extend_from_slice(&word_u256(value));
        }
        out
    }

    #[test]
    fn encodes_public_mint_without_external_api_data() {
        let collection = Address::with_last_byte(7);
        let data = encode_mint_public(collection, OPENSEA_FEE_RECIPIENT, 2);
        assert_eq!(
            &data[..4],
            &selector("mintPublic(address,address,address,uint256)")
        );
        assert_eq!(abi_address(&data[4..36]).unwrap(), collection);
        assert_eq!(abi_address(&data[36..68]).unwrap(), OPENSEA_FEE_RECIPIENT);
        assert_eq!(abi_address(&data[68..100]).unwrap(), Address::ZERO);
        assert_eq!(U256::from_be_slice(&data[100..132]), U256::from(2));
    }

    #[test]
    fn detects_direct_public_drop_update() {
        let collection = Address::with_last_byte(9);
        let drop = PublicDrop {
            mint_price: U256::from(10_u8),
            start_time: 100,
            end_time: 200,
            max_total_mintable_by_wallet: 3,
            fee_bps: 1_000,
            restrict_fee_recipients: false,
        };
        let mut data =
            selector("updatePublicDrop(address,(uint80,uint48,uint48,uint16,uint16,bool))")
                .to_vec();
        push_address(&mut data, SEADROP);
        data.extend_from_slice(&public_drop_words(&drop));
        let tx = DecodedTx {
            tx_type: 2,
            hash: B256::repeat_byte(1),
            to: Some(collection),
            nonce: 1,
            gas_limit: 1,
            value: U256::ZERO,
            data,
            raw: Vec::new(),
        };
        let found = detect_public_drop_update(&tx, collection, None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(found.drop, drop);
        assert_eq!(found.fee_recipient, OPENSEA_FEE_RECIPIENT);
    }

    #[test]
    fn detects_multiconfigure_and_same_tx_allowed_recipient() {
        let collection = Address::with_last_byte(8);
        let allowed = Address::with_last_byte(0xaa);
        let drop = PublicDrop {
            mint_price: U256::from(20_u8),
            start_time: 300,
            end_time: 400,
            max_total_mintable_by_wallet: 2,
            fee_bps: 500,
            restrict_fee_recipients: true,
        };
        let body_words = 24;
        let recipients_offset = body_words * 32;
        let mut body = vec![0_u8; body_words * 32];
        body[3 * 32 + 12..4 * 32].copy_from_slice(SEADROP.as_slice());
        body[4 * 32..10 * 32].copy_from_slice(&public_drop_words(&drop));
        body[14 * 32..15 * 32].copy_from_slice(&U256::from(recipients_offset).to_be_bytes::<32>());
        body.extend_from_slice(&U256::from(1).to_be_bytes::<32>());
        body.extend_from_slice(&[0_u8; 12]);
        body.extend_from_slice(allowed.as_slice());
        let mut data = selector("multiConfigure((uint256,string,string,address,(uint80,uint48,uint48,uint16,uint16,bool),string,(bytes32,string[],string),address,bytes32,address[],address[],address[],address[],address[],(uint80,uint16,uint48,uint48,uint8,uint32,uint16,bool)[],address[],address[],(uint80,uint24,uint40,uint40,uint40,uint16,uint16)[],address[]))").to_vec();
        data.extend_from_slice(&U256::from(32).to_be_bytes::<32>());
        data.extend_from_slice(&body);
        let tx = DecodedTx {
            tx_type: 0,
            hash: B256::repeat_byte(2),
            to: Some(collection),
            nonce: 1,
            gas_limit: 1,
            value: U256::ZERO,
            data,
            raw: Vec::new(),
        };
        let found = detect_public_drop_update(&tx, collection, Some(allowed), &[])
            .unwrap()
            .unwrap();
        assert_eq!(found.drop, drop);
        assert_eq!(found.fee_recipient, allowed);
    }

    #[test]
    fn hard_price_and_supply_guards_reject() {
        let state = MintState {
            drop: PublicDrop {
                mint_price: U256::from(11_u8),
                start_time: 1,
                end_time: 2,
                max_total_mintable_by_wallet: 1,
                fee_bps: 0,
                restrict_fee_recipients: false,
            },
            stats: MintStats {
                wallet_minted: U256::ZERO,
                total_supply: U256::from(9_u8),
                max_supply: U256::from(10_u8),
            },
            allowed_fee_recipients: Vec::new(),
            fee_recipient: OPENSEA_FEE_RECIPIENT,
        };
        assert!(validate_mint(&state, 1, Some(U256::from(10_u8))).is_err());
        assert!(validate_mint(&state, 2, Some(U256::from(11_u8))).is_err());
        assert!(validate_mint(&state, 1, Some(U256::from(11_u8))).is_ok());
    }
}
