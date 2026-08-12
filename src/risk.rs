use std::collections::HashSet;

use alloy_primitives::{B256, U256, keccak256};
use anyhow::{Context, Result, bail};

use crate::{
    config::Config,
    detector::LaunchCandidate,
    v4::{
        math::{
            absolute_min_amount_out, average_price_premium_bps, price_impact_bps,
            simulation_min_amount_out, sqrt_price_limit,
        },
        simulator::{SimulationResult, simulate_exact_input, simulate_sell_probe_then_buy},
    },
};

#[derive(Clone, Debug)]
pub struct TokenAssessment {
    pub codehash: B256,
    pub bytecode_len: usize,
    pub proxy_or_delegatecall: bool,
    pub allowlisted: bool,
}

impl TokenAssessment {
    #[must_use]
    pub fn from_bytecode(bytecode: &[u8], known_hashes: &HashSet<B256>) -> Self {
        let codehash = keccak256(bytecode);
        const MINIMAL_PROXY_PREFIX: &[u8] =
            &[0x36, 0x3d, 0x3d, 0x37, 0x3d, 0x3d, 0x3d, 0x36, 0x3d, 0x73];
        const MINIMAL_PROXY_SUFFIX: &[u8] = &[
            0x5a, 0xf4, 0x3d, 0x82, 0x80, 0x3e, 0x90, 0x3d, 0x91, 0x60, 0x2b, 0x57, 0xfd, 0x5b,
            0xf3,
        ];
        let proxy_or_delegatecall = bytecode
            .windows(MINIMAL_PROXY_PREFIX.len())
            .any(|part| part == MINIMAL_PROXY_PREFIX)
            || bytecode
                .windows(MINIMAL_PROXY_SUFFIX.len())
                .any(|part| part == MINIMAL_PROXY_SUFFIX)
            || has_delegatecall_opcode(bytecode);
        Self {
            codehash,
            bytecode_len: bytecode.len(),
            proxy_or_delegatecall,
            allowlisted: known_hashes.contains(&codehash),
        }
    }
}

fn has_delegatecall_opcode(bytecode: &[u8]) -> bool {
    let mut cursor = 0;
    while cursor < bytecode.len() {
        let opcode = bytecode[cursor];
        if opcode == 0xf4 {
            return true;
        }
        cursor += 1;
        if (0x60..=0x7f).contains(&opcode) {
            cursor = cursor.saturating_add(usize::from(opcode - 0x5f));
        }
    }
    false
}

#[derive(Clone, Debug)]
pub struct RiskDecision {
    pub simulation: SimulationResult,
    pub launch_sqrt_price_x96: U256,
    pub sqrt_price_limit_x96: U256,
    pub min_amount_out_absolute: U256,
    pub min_amount_out_simulation: U256,
    pub min_amount_out: U256,
    pub main_amount_in: U256,
    pub probe_amount_in: U256,
    pub probe_quote_returned: U256,
    pub max_spend: U256,
    pub average_price_premium_bps: u32,
    pub final_price_impact_bps: u32,
}

pub fn analyze(
    config: &Config,
    candidate: &LaunchCandidate,
    token: &TokenAssessment,
) -> Result<RiskDecision> {
    if token.bytecode_len == 0 {
        bail!("target token has no deployed bytecode");
    }
    if token.proxy_or_delegatecall {
        bail!("unexpected proxy/delegatecall token implementation");
    }
    if !token.allowlisted {
        bail!("unknown token implementation codehash {}", token.codehash);
    }
    config
        .hook
        .validate_candidate(candidate.pool.key.hooks, candidate.pool.key.fee)?;
    if candidate.pool.lp_fee >= 1_000_000 {
        bail!("unsupported dynamic or excessive LP fee");
    }

    let launch_sqrt = candidate.pool.sqrt_price_x96;
    let limit = sqrt_price_limit(
        launch_sqrt,
        candidate.direction.target_is_currency0,
        config.max_price_premium_bps,
    )?;

    let capacity = simulate_exact_input(
        &candidate.pool,
        candidate.direction.zero_for_one,
        config.min_liquidity_native,
        limit,
    )
    .context("usable liquidity below MIN_LIQUIDITY_NATIVE within hard price limit")?;
    if capacity.ticks_crossed > config.max_ticks_crossed {
        bail!("usable liquidity crosses too many initialized ticks");
    }

    let (simulation, main_amount_in, probe_amount_in, probe_quote_returned) = if config
        .enable_sell_probe
    {
        let probe = config.buy_amount * U256::from(config.sell_probe_bps) / U256::from(10_000_u32);
        if probe.is_zero() || probe >= config.buy_amount {
            bail!("sell probe amount is invalid for configured buy amount");
        }
        let main = config.buy_amount - probe;
        let result = simulate_sell_probe_then_buy(
            &candidate.pool,
            candidate.direction.zero_for_one,
            probe,
            main,
            limit,
        )?;
        let required_return =
            probe * U256::from(config.min_probe_return_bps) / U256::from(10_000_u32);
        if result.probe_quote_returned < required_return {
            bail!("atomic sell probe return is below configured threshold");
        }
        if result.net_quote_spend > config.buy_amount {
            bail!("atomic sell probe would exceed max spend");
        }
        (result.main, main, probe, result.probe_quote_returned)
    } else {
        (
            simulate_exact_input(
                &candidate.pool,
                candidate.direction.zero_for_one,
                config.buy_amount,
                limit,
            )?,
            config.buy_amount,
            U256::ZERO,
            U256::ZERO,
        )
    };

    if simulation.ticks_crossed > config.max_ticks_crossed {
        bail!("trade crosses too many initialized ticks");
    }
    let average_price_premium_bps = average_price_premium_bps(
        main_amount_in,
        simulation.amount_out,
        launch_sqrt,
        candidate.direction.target_is_currency0,
    )?;
    if average_price_premium_bps > config.max_price_premium_bps {
        bail!("average execution price exceeds configured hard maximum");
    }
    let final_price_impact_bps = price_impact_bps(
        launch_sqrt,
        simulation.final_sqrt_price_x96,
        candidate.direction.target_is_currency0,
    )?;
    if final_price_impact_bps > config.max_price_impact_bps {
        bail!("final price impact exceeds configured limit");
    }

    let min_amount_out_absolute = absolute_min_amount_out(
        main_amount_in,
        launch_sqrt,
        candidate.direction.target_is_currency0,
        config.max_price_premium_bps,
    )?;
    let min_amount_out_simulation =
        simulation_min_amount_out(simulation.amount_out, config.simulation_tolerance_bps)?;
    let min_amount_out = min_amount_out_absolute.max(min_amount_out_simulation);
    if min_amount_out > simulation.amount_out {
        bail!("hard output guard exceeds locally simulated output");
    }

    Ok(RiskDecision {
        simulation,
        launch_sqrt_price_x96: launch_sqrt,
        sqrt_price_limit_x96: limit,
        min_amount_out_absolute,
        min_amount_out_simulation,
        min_amount_out,
        main_amount_in,
        probe_amount_in,
        probe_quote_returned,
        max_spend: config.buy_amount,
        average_price_premium_bps,
        final_price_impact_bps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_minimal_proxy() {
        let code = hex::decode(
            "363d3d373d3d3d363d7311111111111111111111111111111111111111115af43d82803e903d91602b57fd5bf3",
        )
        .unwrap();
        let assessment = TokenAssessment::from_bytecode(&code, &HashSet::new());
        assert!(assessment.proxy_or_delegatecall);
    }

    #[test]
    fn codehash_allowlist_works() {
        let code = [0x60, 0x00, 0x56];
        let hash = keccak256(code);
        let assessment = TokenAssessment::from_bytecode(&code, &HashSet::from([hash]));
        assert!(assessment.allowlisted);
    }
}
