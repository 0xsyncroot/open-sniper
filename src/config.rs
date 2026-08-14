use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use alloy_primitives::{Address, U256, utils::parse_ether};
use anyhow::{Context, Result, bail};

use crate::{ROBINHOOD_MAINNET_CHAIN_ID, hook::HookPolicy};

pub const DEFAULT_RPC_URL: &str = "https://rpc.mainnet.chain.robinhood.com";
pub const DEFAULT_FEED_URL: &str = "wss://feed.mainnet.chain.robinhood.com";
pub const DEFAULT_SEQUENCER_RPC: &str = "https://sequencer.mainnet.chain.robinhood.com";
pub const DEFAULT_POOL_MANAGER: &str = "0x8366a39cc670b4001a1121b8f6a443a643e40951";
pub const DEFAULT_POSITION_MANAGER: &str = "0x58daec3116aae6d93017baaea7749052e8a04fa7";
pub const DEFAULT_UNIVERSAL_ROUTER: &str = "0x8876789976decbfcbbbe364623c63652db8c0904";
pub const DEFAULT_WRAPPED_NATIVE: &str = "0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73";
pub const DEFAULT_FEED_SIGNER: &str = "0xDaa526086787d9DEbE1D7F3FFdb1fE50cf8687F4";

#[derive(Clone, Debug)]
pub struct Config {
    pub rpc_url: String,
    pub sequencer_feed: String,
    pub sequencer_rpc: String,
    pub fallback_submit_rpc: Option<String>,
    pub chain_id: u64,
    pub buy_amount: U256,
    pub max_price_premium_bps: u32,
    pub max_price_impact_bps: u32,
    pub simulation_tolerance_bps: u32,
    pub max_gas_limit: u64,
    pub max_block_delay: u64,
    pub max_fee_per_gas: Option<u128>,
    pub max_priority_fee_per_gas: u128,
    pub enable_sell_probe: bool,
    pub sell_probe_bps: u16,
    pub min_probe_return_bps: u16,
    pub executor: Address,
    pub pool_manager: Address,
    pub position_manager: Address,
    pub universal_router: Address,
    pub wrapped_native: Address,
    pub allowed_quotes: HashSet<Address>,
    pub hook: HookPolicy,
    pub feed_signers: HashSet<Address>,
    pub liquidity_probe_multiplier_bps: u32,
    pub max_pool_seed_deviation_bps: u32,
    pub max_ticks_crossed: u32,
    pub feed_reconnect_initial: Duration,
    pub request_timeout: Duration,
    pub telemetry_file: PathBuf,
    pub telemetry_capacity: usize,
    pub telemetry_flush_interval: Duration,
    pub telemetry_max_bytes: u64,
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_with_overrides(None, None)
    }

    /// Load configuration while allowing non-secret command-line values to
    /// override their environment equivalents.
    pub fn load_with_overrides(
        buy_amount_eth: Option<&str>,
        executor_address: Option<&str>,
    ) -> Result<Self> {
        dotenvy::dotenv().ok();

        let chain_id = parse_or("CHAIN_ID", ROBINHOOD_MAINNET_CHAIN_ID)?;
        if chain_id != ROBINHOOD_MAINNET_CHAIN_ID {
            bail!("open-sniper only supports Robinhood Chain Mainnet (chain ID 4663)");
        }

        let wrapped_native = address_or("WRAPPED_NATIVE_TOKEN", DEFAULT_WRAPPED_NATIVE)?;
        let mut allowed_quotes = address_set("ALLOWED_QUOTE_ASSETS")?;
        allowed_quotes.insert(Address::ZERO);
        allowed_quotes.insert(wrapped_native);

        let cfg = Self {
            rpc_url: defaulted("RPC_URL", DEFAULT_RPC_URL),
            sequencer_feed: defaulted("SEQUENCER_FEED", DEFAULT_FEED_URL),
            sequencer_rpc: defaulted("SEQUENCER_RPC", DEFAULT_SEQUENCER_RPC),
            fallback_submit_rpc: optional("FALLBACK_SUBMIT_RPC"),
            chain_id,
            buy_amount: parse_ether(&override_or_default(
                buy_amount_eth,
                "BUY_AMOUNT_ETH",
                "0.10",
            ))
            .context("--buy-amount/BUY_AMOUNT_ETH must be an ETH decimal amount")?,
            max_price_premium_bps: bps("MAX_PRICE_PREMIUM_BPS", 1000)?,
            max_price_impact_bps: bps("MAX_PRICE_IMPACT_BPS", 1000)?,
            simulation_tolerance_bps: bps("SIMULATION_TOLERANCE_BPS", 200)?,
            max_gas_limit: parse_or("MAX_GAS_LIMIT", 900_000)?,
            max_block_delay: parse_or("MAX_BLOCK_DELAY", 1)?,
            max_fee_per_gas: optional_parse("MAX_FEE_PER_GAS_WEI")?,
            max_priority_fee_per_gas: parse_or("MAX_PRIORITY_FEE_PER_GAS_WEI", 0)?,
            enable_sell_probe: bool_or("ENABLE_SELL_PROBE", true)?,
            sell_probe_bps: u16::try_from(bps("SELL_PROBE_BPS", 50)?)?,
            min_probe_return_bps: u16::try_from(bps("MIN_SELL_PROBE_RETURN_BPS", 9000)?)?,
            executor: override_address(executor_address, "EXECUTOR_ADDRESS", "--executor")?,
            pool_manager: address_or("V4_POOL_MANAGER", DEFAULT_POOL_MANAGER)?,
            position_manager: address_or("V4_POSITION_MANAGER", DEFAULT_POSITION_MANAGER)?,
            universal_router: address_or("V4_UNIVERSAL_ROUTER", DEFAULT_UNIVERSAL_ROUTER)?,
            wrapped_native,
            allowed_quotes,
            hook: HookPolicy::load()?,
            feed_signers: address_set_or("FEED_SIGNERS", DEFAULT_FEED_SIGNER)?,
            liquidity_probe_multiplier_bps: parse_or("LIQUIDITY_PROBE_MULTIPLIER_BPS", 20_000)?,
            max_pool_seed_deviation_bps: bps("MAX_POOL_SEED_DEVIATION_BPS", 200)?,
            max_ticks_crossed: parse_or("MAX_TICKS_CROSSED", 8)?,
            feed_reconnect_initial: Duration::from_millis(parse_or("FEED_RECONNECT_MS", 250)?),
            request_timeout: Duration::from_millis(parse_or("RPC_TIMEOUT_MS", 5000)?),
            telemetry_file: PathBuf::from(defaulted("TELEMETRY_FILE", "logs/open-sniper.jsonl")),
            telemetry_capacity: parse_or("TELEMETRY_CAPACITY", 4096)?,
            telemetry_flush_interval: Duration::from_millis(parse_or("TELEMETRY_FLUSH_MS", 250)?),
            telemetry_max_bytes: parse_or("TELEMETRY_MAX_BYTES", 67_108_864)?,
        };

        if cfg.buy_amount.is_zero() {
            bail!("BUY_AMOUNT_ETH must be greater than zero");
        }
        if cfg.max_gas_limit == 0 {
            bail!("MAX_GAS_LIMIT must be configured and greater than zero");
        }
        if cfg.sell_probe_bps >= 10_000 || cfg.min_probe_return_bps > 10_000 {
            bail!("sell probe basis-point settings are invalid");
        }
        if cfg.liquidity_probe_multiplier_bps < 10_000 {
            bail!("LIQUIDITY_PROBE_MULTIPLIER_BPS must be at least 10000 (1x BUY_AMOUNT_ETH)");
        }
        if cfg.feed_signers.is_empty() {
            bail!("FEED_SIGNERS must contain at least one L1-verified sequencer signer");
        }
        if cfg.telemetry_capacity == 0 {
            bail!("TELEMETRY_CAPACITY must be greater than zero");
        }
        if cfg.telemetry_flush_interval.is_zero() {
            bail!("TELEMETRY_FLUSH_MS must be greater than zero");
        }
        if cfg.telemetry_max_bytes < 1_048_576 {
            bail!("TELEMETRY_MAX_BYTES must be at least 1048576");
        }
        Ok(cfg)
    }

    #[must_use]
    pub fn liquidity_probe_amount(&self) -> U256 {
        self.buy_amount * U256::from(self.liquidity_probe_multiplier_bps) / U256::from(10_000_u32)
    }
}

/// Load a private key from a restricted secret file when explicitly provided,
/// otherwise fall back to PRIVATE_KEY from the environment/.env.
///
/// A raw command-line key is deliberately unsupported because command-line
/// values are commonly exposed through process listings, shell history and
/// automation logs.
pub fn load_private_key(private_key_file: Option<&Path>) -> Result<String> {
    if let Some(path) = private_key_file {
        return load_private_key_file(path);
    }

    dotenvy::dotenv().ok();
    required("PRIVATE_KEY")
}

fn load_private_key_file(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect private key file {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("private key file must not be a symbolic link");
    }
    if !metadata.is_file() {
        bail!("private key path must be a regular file");
    }
    if metadata.len() > 1024 {
        bail!("private key file is unexpectedly large");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "private key file permissions are too broad; run: chmod 600 {}",
                path.display()
            );
        }
    }

    let value = fs::read_to_string(path)
        .with_context(|| format!("cannot read private key file {}", path.display()))?;
    if value.trim().is_empty() {
        bail!("private key file must not be empty");
    }
    Ok(value)
}

fn required(name: &str) -> Result<String> {
    let value = env::var(name).with_context(|| format!("missing {name} in environment/.env"))?;
    if value.trim().is_empty() {
        bail!("{name} must not be empty");
    }
    Ok(value)
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn defaulted(name: &str, default: &str) -> String {
    optional(name).unwrap_or_else(|| default.to_owned())
}

fn override_or_default(value: Option<&str>, name: &str, default: &str) -> String {
    value
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| optional(name))
        .unwrap_or_else(|| default.to_owned())
}

fn override_address(value: Option<&str>, name: &str, argument: &str) -> Result<Address> {
    let value = value
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| optional(name))
        .with_context(|| format!("missing {argument} or {name} in environment/.env"))?;
    Address::from_str(&value).with_context(|| format!("invalid {argument}/{name}"))
}

fn address_or(name: &str, default: &str) -> Result<Address> {
    Address::from_str(&defaulted(name, default)).with_context(|| format!("invalid {name}"))
}

fn parse_or<T>(name: &str, default: T) -> Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match optional(name) {
        Some(value) => value.parse().with_context(|| format!("invalid {name}")),
        None => Ok(default),
    }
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

fn bool_or(name: &str, default: bool) -> Result<bool> {
    parse_or(name, default)
}

fn bps(name: &str, default: u32) -> Result<u32> {
    let value = parse_or(name, default)?;
    if value > 10_000 {
        bail!("{name} cannot exceed 10000");
    }
    Ok(value)
}

fn values(name: &str) -> impl Iterator<Item = String> {
    optional(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .into_iter()
}

fn address_set(name: &str) -> Result<HashSet<Address>> {
    values(name)
        .map(|value| Address::from_str(&value).with_context(|| format!("invalid {name}")))
        .collect()
}

fn address_set_or(name: &str, default: &str) -> Result<HashSet<Address>> {
    let values = optional(name).unwrap_or_else(|| default.to_owned());
    values
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| Address::from_str(value).with_context(|| format!("invalid {name}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_values_override_defaults() {
        assert_eq!(
            override_or_default(Some("0.25"), "OPEN_SNIPER_TEST_UNSET", "0.10"),
            "0.25"
        );
        assert_eq!(
            override_address(
                Some("0x0000000000000000000000000000000000000001"),
                "OPEN_SNIPER_TEST_UNSET",
                "--executor"
            )
            .unwrap(),
            Address::with_last_byte(1)
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_key_file_requires_private_permissions() {
        use std::{
            fs::OpenOptions,
            io::Write,
            os::unix::fs::{OpenOptionsExt, PermissionsExt},
        };

        let path = env::temp_dir().join(format!(
            "open-sniper-key-permissions-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(b"01\n").unwrap();
        drop(file);

        assert_eq!(load_private_key(Some(&path)).unwrap(), "01\n");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = load_private_key(Some(&path)).unwrap_err().to_string();
        assert!(error.contains("permissions are too broad"));
        fs::remove_file(path).unwrap();
    }
}
