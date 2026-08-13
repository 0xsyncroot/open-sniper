use alloy_primitives::{B256, U256};
use anyhow::{Context, Result, bail};

use crate::{
    config::Config,
    detector::{LaunchCandidate, LaunchSource},
    v4::{
        math::{
            absolute_min_amount_out, average_price_premium_bps, price_impact_bps,
            simulation_min_amount_out, sqrt_price_deviation_bps, sqrt_price_limit,
        },
        simulator::{
            SimulationResult, apply_output_fee, simulate_exact_input, simulate_sell_probe_then_buy,
        },
    },
};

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
    pub expected_hook_codehash: B256,
}

pub fn analyze(config: &Config, candidate: &LaunchCandidate) -> Result<RiskDecision> {
    let (reference_sqrt, locked_quote, output_fee_bps, expected_hook_codehash) = match &candidate
        .source
    {
        LaunchSource::DirectV4 => {
            config
                .hook
                .validate_candidate(candidate.pool.key.hooks, candidate.pool.key.fee)?;
            (
                candidate.pool.sqrt_price_x96,
                U256::ZERO,
                0,
                config.hook.executor_codehash(candidate.pool.key.hooks),
            )
        }
        LaunchSource::Verified {
            reference_sqrt_price_x96,
            locked_quote,
            hook_codehash,
            hook_output_fee_bps,
            ..
        } => {
            let deviation =
                sqrt_price_deviation_bps(candidate.pool.sqrt_price_x96, *reference_sqrt_price_x96)?;
            if deviation > config.max_pool_seed_deviation_bps {
                bail!("graduated pool seed price deviates from its verified curve price");
            }
            (
                *reference_sqrt_price_x96,
                *locked_quote,
                *hook_output_fee_bps,
                *hook_codehash,
            )
        }
    };
    if candidate.pool.lp_fee >= 1_000_000 {
        bail!("unsupported dynamic or excessive LP fee");
    }

    let launch_sqrt = reference_sqrt;
    let limit = sqrt_price_limit(
        launch_sqrt,
        candidate.direction.target_is_currency0,
        config.max_price_premium_bps,
    )?;

    let capacity = simulate_exact_input(
        &candidate.pool,
        candidate.direction.zero_for_one,
        config.liquidity_probe_amount(),
        limit,
    )
    .context("usable liquidity is below the adaptive BUY_AMOUNT depth probe")?;
    if capacity.ticks_crossed > config.max_ticks_crossed {
        bail!("usable liquidity crosses too many initialized ticks");
    }
    if !locked_quote.is_zero() && locked_quote < config.liquidity_probe_amount() {
        bail!("verified locked quote reserve is below the adaptive depth probe");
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
            output_fee_bps,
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
            {
                let mut simulation = simulate_exact_input(
                    &candidate.pool,
                    candidate.direction.zero_for_one,
                    config.buy_amount,
                    limit,
                )?;
                apply_output_fee(&mut simulation, output_fee_bps)?;
                simulation
            },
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
        expected_hook_codehash,
    })
}
