use alloy_primitives::U256;
use anyhow::{Context, Result, bail};

use crate::{
    v3::{
        detector::V3LaunchCandidate,
        simulator::{SimulationResult, simulate_exact_input, simulate_sell_probe_then_buy},
    },
    v3_config::V3Config,
    v4::math::{
        MAX_SQRT_PRICE_DECIMAL, MIN_SQRT_PRICE, absolute_min_amount_out, average_price_premium_bps,
        price_impact_bps, simulation_min_amount_out, sqrt_price_limit,
    },
};

#[derive(Clone, Debug)]
pub struct V3RiskDecision {
    pub simulation: SimulationResult,
    pub launch_sqrt_price_x96: U256,
    pub sqrt_price_limit_x96: U256,
    pub min_amount_out: U256,
    pub main_amount_in: U256,
    pub probe_amount_in: U256,
    pub probe_quote_returned: U256,
    pub max_spend: U256,
    pub average_price_premium_bps: u32,
    pub final_price_impact_bps: u32,
}

pub fn analyze(config: &V3Config, candidate: &V3LaunchCandidate) -> Result<V3RiskDecision> {
    if candidate.state.lp_fee() >= 1_000_000 {
        bail!("unsupported or excessive V3 LP fee");
    }
    let launch_sqrt = candidate.state.sqrt_price_x96;
    let limit = if config.strict_price_protection {
        sqrt_price_limit(
            launch_sqrt,
            candidate.direction.target_is_token0,
            config.max_price_premium_bps,
        )?
    } else if candidate.direction.zero_for_one {
        U256::from(MIN_SQRT_PRICE + 1)
    } else {
        MAX_SQRT_PRICE_DECIMAL.parse::<U256>()? - U256::from(1)
    };

    if config.strict_price_protection {
        let capacity = simulate_exact_input(
            &candidate.state,
            candidate.direction.zero_for_one,
            config.liquidity_probe_amount(),
            limit,
        )
        .context("usable liquidity is below the adaptive buy-amount depth probe")?;
        if capacity.ticks_crossed > config.max_ticks_crossed {
            bail!("usable liquidity crosses too many initialized ticks");
        }
    }

    let (simulation, main_amount_in, probe_amount_in, probe_quote_returned) = if config
        .enable_sell_probe
    {
        let probe = config.buy_amount * U256::from(config.sell_probe_bps) / U256::from(10_000_u32);
        if probe.is_zero() || probe >= config.buy_amount {
            bail!("sell probe amount is invalid for configured buy amount");
        }
        let main = config.buy_amount - probe;
        let probe_sim = simulate_sell_probe_then_buy(
            &candidate.state,
            candidate.direction.zero_for_one,
            probe,
            main,
            limit,
        )?;
        if probe_sim.probe_quote_returned * U256::from(10_000_u16)
            < probe * U256::from(config.min_probe_return_bps)
        {
            bail!("atomic sell probe recovered too little quote");
        }
        (probe_sim.main, main, probe, probe_sim.probe_quote_returned)
    } else {
        let simulation = simulate_exact_input(
            &candidate.state,
            candidate.direction.zero_for_one,
            config.buy_amount,
            limit,
        )?;
        (simulation, config.buy_amount, U256::ZERO, U256::ZERO)
    };

    if simulation.ticks_crossed > config.max_ticks_crossed {
        bail!("main trade crosses too many initialized ticks");
    }

    if simulation.amount_out.is_zero() {
        bail!("full exact-input simulation returns zero target tokens");
    }
    let premium = average_price_premium_bps(
        simulation.amount_in,
        simulation.amount_out,
        launch_sqrt,
        candidate.direction.target_is_token0,
    )
    .unwrap_or(u32::MAX);
    if config.strict_price_protection && premium > config.max_price_premium_bps {
        bail!("average execution premium exceeds configured maximum");
    }
    let impact = price_impact_bps(
        launch_sqrt,
        simulation.final_sqrt_price_x96,
        candidate.direction.target_is_token0,
    )
    .unwrap_or(u32::MAX);
    if config.strict_price_protection && impact > config.max_price_impact_bps {
        bail!("final price impact exceeds configured maximum");
    }

    let from_sim =
        simulation_min_amount_out(simulation.amount_out, config.simulation_tolerance_bps)?;
    let min_amount_out = if config.strict_price_protection {
        absolute_min_amount_out(
            main_amount_in,
            launch_sqrt,
            candidate.direction.target_is_token0,
            config.max_price_premium_bps,
        )?
        .max(from_sim)
    } else {
        from_sim.max(U256::from(1))
    };
    if min_amount_out > simulation.amount_out {
        bail!("minAmountOut exceeds simulated output");
    }

    Ok(V3RiskDecision {
        simulation,
        launch_sqrt_price_x96: launch_sqrt,
        sqrt_price_limit_x96: limit,
        min_amount_out,
        main_amount_in,
        probe_amount_in,
        probe_quote_returned,
        max_spend: config.buy_amount,
        average_price_premium_bps: premium,
        final_price_impact_bps: impact,
    })
}
