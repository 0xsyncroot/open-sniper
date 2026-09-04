use std::ops::Bound::{Excluded, Unbounded};

use alloy_primitives::U256;
use anyhow::{Context, Result, bail};

use crate::v4::math::{
    MAX_SQRT_PRICE_DECIMAL, MIN_SQRT_PRICE, amount0_delta, amount1_delta, get_sqrt_price_at_tick,
    next_sqrt_price_from_input,
};

use super::state::V3PoolState;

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
    pub state: V3PoolState,
}

#[derive(Clone, Debug)]
pub struct ProbeSimulation {
    pub probe_in: U256,
    pub probe_token_out: U256,
    pub probe_quote_returned: U256,
    pub main: SimulationResult,
    pub net_quote_spend: U256,
}

/// Exact-input swap against a V3 pool.
///
/// Uses `lp_fee = pool.key.fee` and `protocol_fee = 0`. Does **not** apply the
/// V4 `PoolState::total_fee` protocol-nibble packing.
pub fn simulate_exact_input(
    initial: &V3PoolState,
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
    let fee = initial.lp_fee();
    if fee >= FEE_DENOMINATOR {
        bail!("swap fee consumes all input");
    }

    let mut state = initial.clone();
    let mut remaining = amount_in;
    let mut output = U256::ZERO;
    let mut fees = U256::ZERO;
    let mut crossed = 0_u32;

    while !remaining.is_zero() && state.sqrt_price_x96 != sqrt_price_limit_x96 {
        let initialized_tick = if zero_for_one {
            state
                .ticks
                .range(..=state.tick)
                .next_back()
                .map(|(tick, _)| *tick)
        } else {
            state
                .ticks
                .range((Excluded(state.tick), Unbounded))
                .next()
                .map(|(tick, _)| *tick)
        };
        if state.liquidity == 0 && initialized_tick.is_none() {
            bail!("swap has no reachable initialized liquidity");
        }
        let next_tick = initialized_tick.unwrap_or(if zero_for_one {
            crate::v4::math::MIN_TICK
        } else {
            crate::v4::math::MAX_TICK
        });
        let tick_sqrt = get_sqrt_price_at_tick(next_tick)?;
        let target_sqrt = if zero_for_one {
            tick_sqrt.max(sqrt_price_limit_x96)
        } else {
            tick_sqrt.min(sqrt_price_limit_x96)
        };

        // Uniswap V3 can traverse an empty price range without consuming
        // input, then activate liquidity at the next initialized tick. This is
        // a common one-sided launch pattern: liquidity() is zero immediately
        // after Mint, and the first buyer crosses into the position.
        if state.liquidity == 0 {
            if target_sqrt != tick_sqrt {
                bail!("price limit is reached before initialized liquidity");
            }
            let info = state
                .ticks
                .get(&next_tick)
                .context("zero-liquidity traversal lost its initialized tick")?;
            state.sqrt_price_x96 = tick_sqrt;
            state.liquidity = cross_liquidity(state.liquidity, info.liquidity_net, zero_for_one)?;
            state.tick = if zero_for_one {
                next_tick - 1
            } else {
                next_tick
            };
            crossed = crossed.saturating_add(1);
            continue;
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
            state.tick = crate::v4::math::get_tick_at_sqrt_price(next_sqrt)?;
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
    initial: &V3PoolState,
    buy_zero_for_one: bool,
    probe_in: U256,
    main_in: U256,
    buy_limit: U256,
) -> Result<ProbeSimulation> {
    let probe_buy = simulate_exact_input(initial, buy_zero_for_one, probe_in, buy_limit)?;
    let sell_limit = if buy_zero_for_one {
        MAX_SQRT_PRICE_DECIMAL.parse::<U256>()? - U256::from(1)
    } else {
        U256::from(MIN_SQRT_PRICE + 1)
    };
    let probe_sell = simulate_exact_input(
        &probe_buy.state,
        !buy_zero_for_one,
        probe_buy.amount_out,
        sell_limit,
    )?;
    let main = simulate_exact_input(&probe_sell.state, buy_zero_for_one, main_in, buy_limit)?;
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

fn cross_liquidity(current: u128, net: i128, zero_for_one: bool) -> Result<u128> {
    let add = if zero_for_one {
        net.is_negative()
    } else {
        net.is_positive()
    };
    let magnitude = net.unsigned_abs();
    if add {
        current
            .checked_add(magnitude)
            .ok_or_else(|| anyhow::anyhow!("liquidity crossing overflow"))
    } else {
        current
            .checked_sub(magnitude)
            .ok_or_else(|| anyhow::anyhow!("liquidity crossing underflow"))
    }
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
    use num_bigint::BigUint;
    use num_traits::{One, Zero};

    use super::*;
    use crate::v3::state::V3PoolKey;
    use crate::v4::math::q96;

    fn pool(liquidity: u128) -> V3PoolState {
        let mut pool = V3PoolState::initialized(
            V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), 3_000).unwrap(),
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
        assert_eq!(result.state.lp_fee(), 3_000);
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
    fn one_sided_launch_crosses_empty_gap_into_liquidity() {
        let key = V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), 3_000).unwrap();
        let start = get_sqrt_price_at_tick(-60).unwrap();
        let mut pool = V3PoolState::initialized(key, start).unwrap();
        pool.add_position(0, 600, 1_000_000_000_000_000_000)
            .unwrap();
        assert_eq!(pool.liquidity, 0);

        let result = simulate_exact_input(
            &pool,
            false,
            U256::from(1_000_000_000_000_u64),
            get_sqrt_price_at_tick(120).unwrap(),
        )
        .unwrap();
        assert_eq!(result.amount_in, U256::from(1_000_000_000_000_u64));
        assert!(result.amount_out > U256::ZERO);
        assert_eq!(result.ticks_crossed, 1);
        assert_eq!(result.final_liquidity, 1_000_000_000_000_000_000);
        assert!(result.final_sqrt_price_x96 > get_sqrt_price_at_tick(0).unwrap());
    }

    #[test]
    fn one_sided_launch_rejects_when_limit_precedes_liquidity() {
        let key = V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), 3_000).unwrap();
        let mut pool = V3PoolState::initialized(key, get_sqrt_price_at_tick(-60).unwrap()).unwrap();
        pool.add_position(0, 600, 1_000_000_000_000_000_000)
            .unwrap();
        let error = simulate_exact_input(
            &pool,
            false,
            U256::from(1_000_000_u64),
            get_sqrt_price_at_tick(-30).unwrap(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("before initialized liquidity"));
    }

    #[test]
    fn tick_crossing_supports_active_liquidity_above_i128_max() {
        let current = u128::MAX - 10;
        assert_eq!(cross_liquidity(current, -5, false).unwrap(), current - 5);
        assert_eq!(cross_liquidity(current, 5, true).unwrap(), current - 5);
        assert!(cross_liquidity(current, -11, true).is_err());
    }

    #[test]
    fn differential_one_range_matches_independent_reference_in_both_directions() {
        let fees = [100_u32, 500, 3_000, 10_000];
        let mut seed = 0x6a09_e667_f3bc_c909_u64;
        for case in 0..256 {
            // Deterministic pseudo-random vectors keep this regression test
            // reproducible without adding a benchmark-only RNG dependency.
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let amount = 1_000_000_u64 + seed % 1_000_000_000_000;
            let liquidity = 1_000_000_000_000_000_000_u128 + u128::from(seed % 1_000_000_000_000);
            let fee = fees[case % fees.len()];
            let key = V3PoolKey::new(Address::ZERO, Address::with_last_byte(1), fee).unwrap();
            let mut state = V3PoolState::initialized(key, q96()).unwrap();
            state.add_position(-600, 600, liquidity).unwrap();

            for zero_for_one in [false, true] {
                let limit = if zero_for_one {
                    U256::from(MIN_SQRT_PRICE + 1)
                } else {
                    MAX_SQRT_PRICE_DECIMAL.parse::<U256>().unwrap() - U256::from(1)
                };
                let actual =
                    simulate_exact_input(&state, zero_for_one, U256::from(amount), limit).unwrap();
                let expected =
                    reference_single_range(q96(), liquidity, U256::from(amount), fee, zero_for_one);
                assert_eq!(
                    actual.final_sqrt_price_x96, expected.0,
                    "sqrt mismatch at case {case}, direction {zero_for_one}"
                );
                assert_eq!(
                    actual.amount_out, expected.1,
                    "output mismatch at case {case}, direction {zero_for_one}"
                );
                assert_eq!(
                    actual.fee_amount, expected.2,
                    "fee mismatch at case {case}, direction {zero_for_one}"
                );
                assert_eq!(actual.ticks_crossed, 0);
            }
        }
    }

    /// Independent transcription of Uniswap V3's one-range exact-input
    /// arithmetic. This intentionally does not call production math helpers.
    fn reference_single_range(
        sqrt_price_x96: U256,
        liquidity: u128,
        amount_in: U256,
        fee: u32,
        zero_for_one: bool,
    ) -> (U256, U256, U256) {
        let q96 = BigUint::one() << 96_u32;
        let sqrt = to_big(sqrt_price_x96);
        let amount = to_big(amount_in);
        let liquidity = BigUint::from(liquidity);
        let fee_denominator = BigUint::from(1_000_000_u32);
        let after_fee = &amount * BigUint::from(1_000_000_u32 - fee) / &fee_denominator;

        let next = if zero_for_one {
            let liquidity_x96 = &liquidity * &q96;
            ceil_div(&liquidity_x96 * &sqrt, liquidity_x96 + &after_fee * &sqrt)
        } else {
            &sqrt + (&after_fee * &q96 / &liquidity)
        };

        let (step_in, amount_out) = if zero_for_one {
            (
                ceil_div(&liquidity * &q96 * (&sqrt - &next), &sqrt * &next),
                &liquidity * (&sqrt - &next) / &q96,
            )
        } else {
            (
                ceil_div(&liquidity * (&next - &sqrt), q96.clone()),
                &liquidity * &q96 * (&next - &sqrt) / (&next * &sqrt),
            )
        };
        let fee_amount = amount - step_in;
        (
            from_big(&next),
            from_big(&amount_out),
            from_big(&fee_amount),
        )
    }

    fn ceil_div(numerator: BigUint, denominator: BigUint) -> BigUint {
        let quotient = &numerator / &denominator;
        if numerator % denominator == BigUint::zero() {
            quotient
        } else {
            quotient + BigUint::one()
        }
    }

    fn to_big(value: U256) -> BigUint {
        BigUint::from_bytes_be(&value.to_be_bytes::<32>())
    }

    fn from_big(value: &BigUint) -> U256 {
        U256::from_be_slice(&value.to_bytes_be())
    }
}
