use std::ops::Bound::{Excluded, Unbounded};

use alloy_primitives::U256;
use anyhow::{Result, bail};

use super::{
    math::{
        MAX_SQRT_PRICE_DECIMAL, MIN_SQRT_PRICE, amount0_delta, amount1_delta,
        get_sqrt_price_at_tick, next_sqrt_price_from_input,
    },
    state::PoolState,
};

const FEE_DENOMINATOR: u32 = 1_000_000;

#[derive(Clone, Debug)]
pub struct SimulationResult {
    pub amount_in: U256,
    pub amount_out: U256,
    pub fee_amount: U256,
    pub final_sqrt_price_x96: U256,
    pub final_tick: i32,
    pub final_liquidity: u128,
    pub ticks_crossed: u32,
    pub state: PoolState,
}

#[derive(Clone, Debug)]
pub struct ProbeSimulation {
    pub probe_in: U256,
    pub probe_token_out: U256,
    pub probe_quote_returned: U256,
    pub main: SimulationResult,
    pub net_quote_spend: U256,
}

pub fn simulate_exact_input(
    initial: &PoolState,
    zero_for_one: bool,
    amount_in: U256,
    sqrt_price_limit_x96: U256,
) -> Result<SimulationResult> {
    if amount_in.is_zero() {
        bail!("exact-input amount is zero");
    }
    if zero_for_one {
        if sqrt_price_limit_x96 >= initial.sqrt_price_x96
            || sqrt_price_limit_x96 <= U256::from(MIN_SQRT_PRICE)
        {
            bail!("invalid zeroForOne sqrt price limit");
        }
    } else {
        let max = MAX_SQRT_PRICE_DECIMAL.parse::<U256>()?;
        if sqrt_price_limit_x96 <= initial.sqrt_price_x96 || sqrt_price_limit_x96 >= max {
            bail!("invalid oneForZero sqrt price limit");
        }
    }
    if initial.liquidity == 0 {
        bail!("pool has no active liquidity");
    }

    let mut state = initial.clone();
    let mut remaining = amount_in;
    let mut output = U256::ZERO;
    let mut fees = U256::ZERO;
    let mut crossed = 0_u32;

    while !remaining.is_zero() && state.sqrt_price_x96 != sqrt_price_limit_x96 {
        if state.liquidity == 0 {
            bail!("swap reached a zero-liquidity range");
        }
        let next_tick = if zero_for_one {
            state
                .ticks
                .range(..=state.tick)
                .next_back()
                .map(|(tick, _)| *tick)
                .unwrap_or(super::math::MIN_TICK)
        } else {
            state
                .ticks
                .range((Excluded(state.tick), Unbounded))
                .next()
                .map(|(tick, _)| *tick)
                .unwrap_or(super::math::MAX_TICK)
        };
        let tick_sqrt = get_sqrt_price_at_tick(next_tick)?;
        let target_sqrt = if zero_for_one {
            tick_sqrt.max(sqrt_price_limit_x96)
        } else {
            tick_sqrt.min(sqrt_price_limit_x96)
        };

        let fee = state.total_fee(zero_for_one);
        if fee >= FEE_DENOMINATOR {
            bail!("swap fee consumes all input");
        }
        let after_fee = remaining * U256::from(FEE_DENOMINATOR - fee) / U256::from(FEE_DENOMINATOR);
        let max_amount_in = if zero_for_one {
            amount0_delta(target_sqrt, state.sqrt_price_x96, state.liquidity, true)?
        } else {
            amount1_delta(state.sqrt_price_x96, target_sqrt, state.liquidity, true)?
        };
        let reached_target = after_fee >= max_amount_in;
        let next_sqrt = if reached_target {
            target_sqrt
        } else {
            next_sqrt_price_from_input(
                state.sqrt_price_x96,
                state.liquidity,
                after_fee,
                zero_for_one,
            )?
        };
        let step_in = if zero_for_one {
            amount0_delta(next_sqrt, state.sqrt_price_x96, state.liquidity, true)?
        } else {
            amount1_delta(state.sqrt_price_x96, next_sqrt, state.liquidity, true)?
        };
        let step_out = if zero_for_one {
            amount1_delta(next_sqrt, state.sqrt_price_x96, state.liquidity, false)?
        } else {
            amount0_delta(state.sqrt_price_x96, next_sqrt, state.liquidity, false)?
        };
        let step_fee = if reached_target {
            div_ceil(step_in * U256::from(fee), U256::from(FEE_DENOMINATOR - fee))
        } else {
            remaining
                .checked_sub(step_in)
                .ok_or_else(|| anyhow::anyhow!("swap fee underflow"))?
        };
        let consumed = step_in
            .checked_add(step_fee)
            .ok_or_else(|| anyhow::anyhow!("swap input overflow"))?;
        if consumed > remaining {
            bail!("swap step consumed more than the remaining exact input");
        }
        remaining = remaining
            .checked_sub(consumed)
            .ok_or_else(|| anyhow::anyhow!("swap input underflow"))?;
        output = output
            .checked_add(step_out)
            .ok_or_else(|| anyhow::anyhow!("swap output overflow"))?;
        fees = fees
            .checked_add(step_fee)
            .ok_or_else(|| anyhow::anyhow!("swap fee overflow"))?;
        state.sqrt_price_x96 = next_sqrt;

        if reached_target && next_sqrt == tick_sqrt {
            if let Some(info) = state.ticks.get(&next_tick) {
                state.liquidity =
                    cross_liquidity(state.liquidity, info.liquidity_net, zero_for_one)?;
                crossed = crossed.saturating_add(1);
            }
            state.tick = if zero_for_one {
                next_tick - 1
            } else {
                next_tick
            };
        } else {
            state.tick = super::math::get_tick_at_sqrt_price(next_sqrt)?;
        }
    }

    let consumed = amount_in - remaining;
    if !remaining.is_zero() {
        bail!("price limit reached before consuming exact input");
    }
    Ok(SimulationResult {
        amount_in: consumed,
        amount_out: output,
        fee_amount: fees,
        final_sqrt_price_x96: state.sqrt_price_x96,
        final_tick: state.tick,
        final_liquidity: state.liquidity,
        ticks_crossed: crossed,
        state,
    })
}

pub fn simulate_sell_probe_then_buy(
    initial: &PoolState,
    buy_zero_for_one: bool,
    probe_in: U256,
    main_in: U256,
    buy_limit: U256,
    output_fee_bps: u16,
) -> Result<ProbeSimulation> {
    let mut probe_buy = simulate_exact_input(initial, buy_zero_for_one, probe_in, buy_limit)?;
    apply_output_fee(&mut probe_buy, output_fee_bps)?;
    let sell_limit = if buy_zero_for_one {
        MAX_SQRT_PRICE_DECIMAL.parse::<U256>()? - U256::from(1)
    } else {
        U256::from(MIN_SQRT_PRICE + 1)
    };
    let mut probe_sell = simulate_exact_input(
        &probe_buy.state,
        !buy_zero_for_one,
        probe_buy.amount_out,
        sell_limit,
    )?;
    apply_output_fee(&mut probe_sell, output_fee_bps)?;
    let mut main = simulate_exact_input(&probe_sell.state, buy_zero_for_one, main_in, buy_limit)?;
    apply_output_fee(&mut main, output_fee_bps)?;
    let gross = probe_in
        .checked_add(main_in)
        .ok_or_else(|| anyhow::anyhow!("probe spend overflow"))?;
    let net_quote_spend = gross.saturating_sub(probe_sell.amount_out);
    Ok(ProbeSimulation {
        probe_in,
        probe_token_out: probe_buy.amount_out,
        probe_quote_returned: probe_sell.amount_out,
        main,
        net_quote_spend,
    })
}

pub fn apply_output_fee(result: &mut SimulationResult, fee_bps: u16) -> Result<()> {
    if fee_bps > 10_000 {
        bail!("hook output fee exceeds 10000 bps");
    }
    result.amount_out =
        result.amount_out * U256::from(10_000_u16 - fee_bps) / U256::from(10_000_u16);
    Ok(())
}

fn cross_liquidity(current: u128, net: i128, zero_for_one: bool) -> Result<u128> {
    let signed = i128::try_from(current)?;
    let next = if zero_for_one {
        signed.checked_sub(net)
    } else {
        signed.checked_add(net)
    }
    .ok_or_else(|| anyhow::anyhow!("liquidity crossing overflow"))?;
    u128::try_from(next).map_err(Into::into)
}

fn div_ceil(numerator: U256, denominator: U256) -> U256 {
    let quotient = numerator / denominator;
    if numerator % denominator == U256::ZERO {
        quotient
    } else {
        quotient + U256::from(1)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;

    use super::*;
    use crate::v4::{math::q96, state::PoolKey};

    fn pool(liquidity: u128) -> PoolState {
        let mut pool = PoolState::initialized(
            PoolKey {
                currency0: Address::ZERO,
                currency1: Address::with_last_byte(1),
                fee: 3000,
                tick_spacing: 60,
                hooks: Address::ZERO,
            },
            q96(),
        )
        .unwrap();
        pool.add_position(-600, 600, liquidity).unwrap();
        pool
    }

    #[test]
    fn exact_input_moves_price_and_returns_output() {
        let pool = pool(1_000_000_000_000_000_000);
        let result = simulate_exact_input(
            &pool,
            true,
            U256::from(1_000_000_000_000_u64),
            U256::from(MIN_SQRT_PRICE + 1),
        )
        .unwrap();
        assert!(result.amount_out > U256::ZERO);
        assert!(result.final_sqrt_price_x96 < q96());
    }

    #[test]
    fn no_liquidity_rejects() {
        let mut pool = pool(1);
        pool.liquidity = 0;
        assert!(
            simulate_exact_input(&pool, true, U256::from(1), U256::from(MIN_SQRT_PRICE + 1))
                .is_err()
        );
    }

    #[test]
    fn thin_liquidity_hits_limit() {
        let pool = pool(1_000);
        assert!(
            simulate_exact_input(
                &pool,
                true,
                U256::from(1_000_000),
                get_sqrt_price_at_tick(-300).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn known_return_delta_hook_fee_reduces_real_output_only() {
        let mut result = SimulationResult {
            amount_in: U256::from(100),
            amount_out: U256::from(1_000),
            fee_amount: U256::ZERO,
            final_sqrt_price_x96: q96(),
            final_tick: 0,
            final_liquidity: 1,
            ticks_crossed: 0,
            state: pool(1),
        };
        apply_output_fee(&mut result, 150).unwrap();
        assert_eq!(result.amount_out, U256::from(985));
        assert_eq!(result.final_sqrt_price_x96, q96());
    }
}
