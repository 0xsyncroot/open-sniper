use std::{env, path::PathBuf, str::FromStr, time::Duration};

use alloy_primitives::{
    Address, U256,
    utils::{parse_ether, parse_units},
};
use anyhow::{Context, Result, bail};

/// Canonical Uniswap V3 deployments on Base mainnet.
pub const BASE_CHAIN_ID: u64 = 8453;
pub const BASE_V3_FACTORY: &str = "0x33128a8fC17869897dcE68Ed026d694621f6FDfD";
pub const BASE_V3_POSITION_MANAGER: &str = "0x03a520b32C04BF3bEEf7BEb72E919cf822Ed34f1";
pub const BASE_USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
pub const BASE_USDC_DECIMALS: u8 = 6;
pub const BASE_PRECONF_RPC: &str = "https://mainnet-preconf.base.org";
pub const BASE_POOL_INIT_CODE_HASH: &str =
    "e34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum V3Protocol {
    UniswapV3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum V3FeeMode {
    Adaptive,
    Fixed,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct V3CliOverrides<'a> {
    pub chain: Option<&'a str>,
    pub protocol: Option<&'a str>,
    pub buy_amount: Option<&'a str>,
    pub executor: Option<&'a str>,
    pub max_fee_eth: Option<&'a str>,
    pub target_rank: Option<usize>,
    pub watch_seconds: Option<u64>,
    pub strict_price_protection: bool,
    pub sell_probe: bool,
}

impl FromStr for V3FeeMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "adaptive" | "auto" => Ok(Self::Adaptive),
            "fixed" | "manual" => Ok(Self::Fixed),
            _ => bail!("unsupported V3 fee mode {value}; use adaptive or fixed"),
        }
    }
}

impl FromStr for V3Protocol {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "v3" | "uniswap-v3" | "uniswapv3" => Ok(Self::UniswapV3),
            "v4" | "uniswap-v4" => bail!("Base Uniswap V4 sniping is reserved; use --protocol v3"),
            _ => bail!("unsupported protocol {value}; use v3"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct V3Config {
    pub chain_id: u64,
    pub protocol: V3Protocol,
    pub rpc_url: String,
    pub submit_rpc: String,
    pub fallback_submit_rpc: Option<String>,
    pub feed_url: String,
    pub shadow_feed_url: String,
    pub factory: Address,
    pub position_manager: Address,
    pub quote_token: Address,
    pub executor: Address,
    pub buy_amount: U256,
    /// When false, self-caused launch price impact cannot reject an otherwise
    /// fully simulatable exact-input buy. The simulation-derived minOut guard
    /// remains active in both modes.
    pub strict_price_protection: bool,
    pub max_price_premium_bps: u32,
    pub max_price_impact_bps: u32,
    pub simulation_tolerance_bps: u32,
    pub max_gas_limit: u64,
    pub max_block_delay: u64,
    pub max_fee_per_gas: Option<u128>,
    pub fee_mode: V3FeeMode,
    pub fixed_priority_fee_per_gas: Option<u128>,
    pub priority_fee_floor: u128,
    pub priority_fee_cap: Option<u128>,
    pub max_transaction_fee: Option<U256>,
    pub competitive_target_rank: usize,
    pub enable_sell_probe: bool,
    pub sell_probe_bps: u16,
    pub min_probe_return_bps: u16,
    pub liquidity_probe_multiplier_bps: u32,
    pub max_ticks_crossed: u32,
    pub allowed_fees: Vec<u32>,
    pub max_feed_lag_blocks: u64,
    pub launch_window_blocks: u64,
    pub watch_timeout: Option<Duration>,
    pub feed_reconnect_initial: Duration,
    pub request_timeout: Duration,
    pub keepalive_interval: Duration,
    pub telemetry_file: PathBuf,
    pub telemetry_capacity: usize,
    pub telemetry_flush_interval: Duration,
    pub telemetry_max_bytes: u64,
}

impl V3Config {
    pub fn load(overrides: V3CliOverrides<'_>) -> Result<Self> {
        dotenvy::dotenv().ok();
        let chain = overrides
            .chain
            .map(str::to_owned)
            .or_else(|| optional("V3_CHAIN"))
            .unwrap_or_else(|| "base".into());
        if !matches!(chain.to_ascii_lowercase().as_str(), "base") {
            bail!("V3 sniper MVP supports --chain base only");
        }
        let protocol = overrides
            .protocol
            .map(str::to_owned)
            .or_else(|| optional("V3_PROTOCOL"))
            .unwrap_or_else(|| "v3".into())
            .parse()?;

        let buy_amount: U256 = parse_units(
            &override_or_default(overrides.buy_amount, "V3_BUY_AMOUNT_USDC", "100"),
            BASE_USDC_DECIMALS,
        )
        .context("--buy-amount/V3_BUY_AMOUNT_USDC must be a USDC decimal")?
        .into();
        if buy_amount.is_zero() {
            bail!("V3 buy amount must be greater than zero");
        }

        let executor = override_address(overrides.executor, "V3_EXECUTOR", "--executor")?;
        let max_transaction_fee = match overrides.max_fee_eth {
            Some(value) => Some(parse_max_fee_eth(value)?),
            None => optional_parse("V3_MAX_TX_FEE_WEI")?,
        };
        let competitive_target_rank = overrides
            .target_rank
            .or(optional_parse("V3_TARGET_RANK")?)
            .unwrap_or(5);
        let watch_timeout = overrides
            .watch_seconds
            .or(optional_parse("V3_WATCH_SECONDS")?)
            .map(Duration::from_secs);
        let shadow_feed_url = optional("V3_SHADOW_FEED")
            .or_else(|| optional("V3_FEED"))
            .context(
                "V3_SHADOW_FEED is required: provider WSS with newFlashblockTransactions(true)",
            )?;
        let feed_url = optional("V3_FEED").unwrap_or_else(|| shadow_feed_url.clone());

        let cfg = Self {
            chain_id: BASE_CHAIN_ID,
            protocol,
            rpc_url: optional("V3_RPC_URL").unwrap_or_else(|| BASE_PRECONF_RPC.into()),
            submit_rpc: optional("V3_SUBMIT_RPC").unwrap_or_else(|| BASE_PRECONF_RPC.into()),
            fallback_submit_rpc: optional("V3_FALLBACK_RPC"),
            feed_url,
            shadow_feed_url,
            factory: address_or("V3_FACTORY", BASE_V3_FACTORY)?,
            position_manager: address_or("V3_POSITION_MANAGER", BASE_V3_POSITION_MANAGER)?,
            quote_token: address_or("V3_USDC", BASE_USDC)?,
            executor,
            buy_amount,
            strict_price_protection: overrides.strict_price_protection
                || bool_or("V3_STRICT_PRICE_PROTECTION", false)?,
            max_price_premium_bps: bps("V3_MAX_PRICE_PREMIUM_BPS", 1000)?,
            max_price_impact_bps: bps("V3_MAX_PRICE_IMPACT_BPS", 1000)?,
            simulation_tolerance_bps: bps("V3_SIMULATION_TOLERANCE_BPS", 200)?,
            max_gas_limit: parse_or("V3_MAX_GAS_LIMIT", 500_000)?,
            max_block_delay: parse_or("V3_MAX_BLOCK_DELAY", 1)?,
            max_fee_per_gas: optional_parse("V3_MAX_FEE_PER_GAS_WEI")?,
            fee_mode: defaulted("V3_FEE_MODE", "adaptive").parse()?,
            fixed_priority_fee_per_gas: optional_parse("V3_PRIORITY_FEE_PER_GAS_WEI")?,
            priority_fee_floor: parse_or("V3_PRIORITY_FEE_FLOOR_WEI", 1_000_000)?,
            priority_fee_cap: optional_parse("V3_PRIORITY_FEE_CAP_WEI")?,
            max_transaction_fee,
            competitive_target_rank,
            enable_sell_probe: overrides.sell_probe || bool_or("V3_ENABLE_SELL_PROBE", false)?,
            sell_probe_bps: u16::try_from(bps("V3_SELL_PROBE_BPS", 50)?)?,
            min_probe_return_bps: u16::try_from(bps("V3_MIN_SELL_PROBE_RETURN_BPS", 9000)?)?,
            liquidity_probe_multiplier_bps: parse_or("V3_LIQUIDITY_PROBE_MULTIPLIER_BPS", 20_000)?,
            max_ticks_crossed: parse_or("V3_MAX_TICKS_CROSSED", 8)?,
            allowed_fees: parse_fee_list(&defaulted("V3_ALLOWED_FEES", "100,500,3000,10000"))?,
            max_feed_lag_blocks: parse_or("V3_MAX_FEED_LAG_BLOCKS", 1)?,
            launch_window_blocks: parse_or("V3_LAUNCH_WINDOW_BLOCKS", 2)?,
            watch_timeout,
            feed_reconnect_initial: Duration::from_millis(parse_or("V3_FEED_RECONNECT_MS", 250)?),
            request_timeout: Duration::from_millis(parse_or("V3_RPC_TIMEOUT_MS", 5_000)?),
            keepalive_interval: Duration::from_millis(parse_or("V3_KEEPALIVE_MS", 30_000)?),
            telemetry_file: PathBuf::from(defaulted(
                "V3_TELEMETRY_FILE",
                "logs/open-sniper-v3.jsonl",
            )),
            telemetry_capacity: parse_or("TELEMETRY_CAPACITY", 4_096)?,
            telemetry_flush_interval: Duration::from_millis(parse_or("TELEMETRY_FLUSH_MS", 250)?),
            telemetry_max_bytes: parse_or("TELEMETRY_MAX_BYTES", 67_108_864)?,
        };
        if cfg.max_gas_limit == 0 {
            bail!("V3_MAX_GAS_LIMIT must be greater than zero");
        }
        if cfg.sell_probe_bps >= 10_000 || cfg.min_probe_return_bps > 10_000 {
            bail!("V3 sell probe basis-point settings are invalid");
        }
        if cfg.liquidity_probe_multiplier_bps < 10_000 {
            bail!("V3_LIQUIDITY_PROBE_MULTIPLIER_BPS must be at least 10000");
        }
        if cfg.allowed_fees.is_empty() {
            bail!("V3_ALLOWED_FEES must contain at least one fee tier");
        }
        if cfg.quote_token != BASE_USDC.parse::<Address>()? {
            bail!("Base V3 sniper only accepts Circle native USDC as the quote token");
        }
        if cfg.max_feed_lag_blocks == 0 || cfg.launch_window_blocks == 0 {
            bail!("V3 feed lag and launch window limits must be greater than zero");
        }
        if cfg.fee_mode == V3FeeMode::Fixed && cfg.fixed_priority_fee_per_gas.is_none() {
            bail!("V3 fixed fee mode requires V3_PRIORITY_FEE_PER_GAS_WEI");
        }
        if let Some(cap) = cfg.priority_fee_cap
            && cap < cfg.priority_fee_floor
        {
            bail!("V3 priority fee cap is below its floor");
        }
        if cfg.max_transaction_fee.is_some_and(|value| value.is_zero()) {
            bail!("--max-fee-eth/V3_MAX_TX_FEE_WEI must be greater than zero");
        }
        if !(1..=512).contains(&cfg.competitive_target_rank) {
            bail!("--target-rank/V3_TARGET_RANK must be between 1 and 512");
        }
        if cfg.watch_timeout.is_some_and(|timeout| timeout.is_zero()) {
            bail!("--watch-seconds/V3_WATCH_SECONDS must be greater than zero");
        }
        Ok(cfg)
    }

    #[must_use]
    pub fn liquidity_probe_amount(&self) -> U256 {
        self.buy_amount * U256::from(self.liquidity_probe_multiplier_bps) / U256::from(10_000_u32)
    }
}

fn parse_fee_list(value: &str) -> Result<Vec<u32>> {
    let mut fees = Vec::new();
    for item in value.split(',') {
        let fee = item
            .trim()
            .parse::<u32>()
            .with_context(|| format!("invalid V3 fee tier {item}"))?;
        if fee >= 1_000_000 {
            bail!("V3 fee tier must be below one million pips");
        }
        if !fees.contains(&fee) {
            fees.push(fee);
        }
    }
    Ok(fees)
}

fn optional(key: &str) -> Option<String> {
    env::var(key).ok().filter(|value| !value.trim().is_empty())
}

fn defaulted(key: &str, fallback: &str) -> String {
    optional(key).unwrap_or_else(|| fallback.into())
}

fn override_or_default(cli: Option<&str>, key: &str, fallback: &str) -> String {
    cli.map(str::to_owned)
        .or_else(|| optional(key))
        .unwrap_or_else(|| fallback.into())
}

fn parse_or<T: FromStr>(key: &str, fallback: T) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match optional(key) {
        Some(value) => value
            .parse()
            .with_context(|| format!("invalid {key}={value}")),
        None => Ok(fallback),
    }
}

fn optional_parse<T: FromStr>(key: &str) -> Result<Option<T>>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    optional(key)
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("invalid {key}={value}"))
        })
        .transpose()
}

fn bool_or(key: &str, fallback: bool) -> Result<bool> {
    match optional(key) {
        None => Ok(fallback),
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => bail!("invalid boolean {key}={value}"),
        },
    }
}

fn bps(key: &str, fallback: u32) -> Result<u32> {
    let value = parse_or(key, fallback)?;
    if value > 10_000 {
        bail!("{key} exceeds 10000 bps");
    }
    Ok(value)
}

fn address_or(key: &str, fallback: &str) -> Result<Address> {
    optional(key)
        .unwrap_or_else(|| fallback.into())
        .parse()
        .with_context(|| format!("invalid address for {key}"))
}

fn override_address(cli: Option<&str>, key: &str, flag: &str) -> Result<Address> {
    cli.map(str::to_owned)
        .or_else(|| optional(key))
        .with_context(|| format!("{flag}/{key} is required for Base V3 sniping"))?
        .parse()
        .with_context(|| format!("invalid executor address for {flag}/{key}"))
}

fn parse_max_fee_eth(value: &str) -> Result<U256> {
    let fee =
        parse_ether(value).context("--max-fee-eth must be a decimal amount denominated in ETH")?;
    if fee.is_zero() {
        bail!("--max-fee-eth must be greater than zero");
    }
    Ok(fee)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_total_transaction_fee_cli_as_eth() {
        assert_eq!(
            parse_max_fee_eth("0.0001").unwrap(),
            U256::from(100_000_000_000_000_u64)
        );
        assert!(parse_max_fee_eth("0").is_err());
        assert!(parse_max_fee_eth("not-eth").is_err());
    }
}
