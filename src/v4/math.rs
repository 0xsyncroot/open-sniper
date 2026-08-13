use std::{cmp::Ordering, str::FromStr};

use alloy_primitives::U256;
use anyhow::{Context, Result, anyhow, bail};
use num_bigint::BigUint;
use num_traits::{One, Zero};

pub const MIN_TICK: i32 = -887_272;
pub const MAX_TICK: i32 = 887_272;
pub const MIN_SQRT_PRICE: u64 = 4_295_128_739;
pub const MAX_SQRT_PRICE_DECIMAL: &str = "1461446703485210103287273052203988822378723970342";

#[must_use]
pub fn q96() -> U256 {
    U256::from(1_u8) << 96
}

pub fn get_sqrt_price_at_tick(tick: i32) -> Result<U256> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        bail!("tick outside Uniswap V4 bounds");
    }
    let abs_tick = tick.unsigned_abs();
    let constants = [
        "fffcb933bd6fad37aa2d162d1a594001",
        "fff97272373d413259a46990580e213a",
        "fff2e50f5f656932ef12357cf3c7fdcc",
        "ffe5caca7e10e4e61c3624eaa0941cd0",
        "ffcb9843d60f6159c9db58835c926644",
        "ff973b41fa98c081472e6896dfb254c0",
        "ff2ea16466c96a3843ec78b326b52861",
        "fe5dee046a99a2a811c461f1969c3053",
        "fcbe86c7900a88aedcffc83b479aa3a4",
        "f987a7253ac413176f2b074cf7815e54",
        "f3392b0822b70005940c7a398e4b70f3",
        "e7159475a2c29b7443b29c7fa6e889d9",
        "d097f3bdfd2022b8845ad8f792aa5825",
        "a9f746462d870fdf8a65dc1f90e061e5",
        "70d869a156d2a1b890bb3df62baf32f7",
        "31be135f97d08fd981231505542fcfa6",
        "9aa508b5b7a84e1c677de54f3e99bc9",
        "5d6af8dedb81196699c329225ee604",
        "2216e584f5fa1ea926041bedfe98",
        "48a170391f7dc42444e8fa2",
    ];
    let mut ratio = if abs_tick & 1 == 0 {
        BigUint::one() << 128
    } else {
        BigUint::parse_bytes(constants[0].as_bytes(), 16).unwrap()
    };
    for (bit, constant) in constants.iter().enumerate().skip(1) {
        if abs_tick & (1_u32 << bit) != 0 {
            ratio = (ratio * BigUint::parse_bytes(constant.as_bytes(), 16).unwrap()) >> 128;
        }
    }
    if tick > 0 {
        ratio = ((BigUint::one() << 256) - BigUint::one()) / ratio;
    }
    let remainder_mask = (BigUint::one() << 32) - BigUint::one();
    let remainder: BigUint = &ratio & &remainder_mask;
    let round_up = !remainder.is_zero();
    let mut sqrt = ratio >> 32;
    if round_up {
        sqrt += BigUint::one();
    }
    big_to_u256(&sqrt)
}

pub fn get_tick_at_sqrt_price(sqrt_price_x96: U256) -> Result<i32> {
    let min = U256::from(MIN_SQRT_PRICE);
    let max = U256::from_str(MAX_SQRT_PRICE_DECIMAL)?;
    if sqrt_price_x96 < min || sqrt_price_x96 >= max {
        bail!("sqrtPriceX96 outside Uniswap V4 bounds");
    }
    let mut low = MIN_TICK;
    let mut high = MAX_TICK;
    while low <= high {
        let mid = low + (high - low) / 2;
        let price = get_sqrt_price_at_tick(mid)?;
        match price.cmp(&sqrt_price_x96) {
            Ordering::Greater => high = mid - 1,
            Ordering::Less | Ordering::Equal => low = mid + 1,
        }
    }
    Ok(high)
}

pub fn amount0_delta(sqrt_a: U256, sqrt_b: U256, liquidity: u128, round_up: bool) -> Result<U256> {
    let (a, b) = ordered(sqrt_a, sqrt_b);
    if a.is_zero() {
        bail!("sqrt price is zero");
    }
    let numerator = (BigUint::from(liquidity) << 96) * (u256_to_big(b) - u256_to_big(a));
    let denominator = u256_to_big(b) * u256_to_big(a);
    big_to_u256(&div_round(numerator, denominator, round_up))
}

pub fn amount1_delta(sqrt_a: U256, sqrt_b: U256, liquidity: u128, round_up: bool) -> Result<U256> {
    let (a, b) = ordered(sqrt_a, sqrt_b);
    let numerator = BigUint::from(liquidity) * (u256_to_big(b) - u256_to_big(a));
    big_to_u256(&div_round(numerator, BigUint::one() << 96, round_up))
}

pub fn next_sqrt_price_from_input(
    current: U256,
    liquidity: u128,
    amount_in: U256,
    zero_for_one: bool,
) -> Result<U256> {
    if liquidity == 0 {
        bail!("cannot swap with zero active liquidity");
    }
    if amount_in.is_zero() {
        return Ok(current);
    }
    let current_big = u256_to_big(current);
    let amount = u256_to_big(amount_in);
    let liquidity_x96 = BigUint::from(liquidity) << 96;
    let next = if zero_for_one {
        let numerator = &liquidity_x96 * &current_big;
        let denominator = liquidity_x96 + amount * current_big;
        div_round(numerator, denominator, true)
    } else {
        current_big + ((amount << 96) / BigUint::from(liquidity))
    };
    big_to_u256(&next)
}

pub fn absolute_min_amount_out(
    amount_in: U256,
    launch_sqrt_price_x96: U256,
    target_is_currency0: bool,
    max_premium_bps: u32,
) -> Result<U256> {
    let amount = u256_to_big(amount_in);
    let sqrt = u256_to_big(launch_sqrt_price_x96);
    let premium = BigUint::from(10_000_u32 + max_premium_bps);
    let base = BigUint::from(10_000_u32);
    let q192 = BigUint::one() << 192;
    let (numerator, denominator) = if target_is_currency0 {
        (amount * q192 * base, sqrt.pow(2) * premium)
    } else {
        (amount * sqrt.pow(2) * base, q192 * premium)
    };
    big_to_u256(&div_round(numerator, denominator, true))
}

pub fn sqrt_price_limit(
    launch_sqrt_price_x96: U256,
    target_is_currency0: bool,
    max_premium_bps: u32,
) -> Result<U256> {
    let sqrt = u256_to_big(launch_sqrt_price_x96);
    let base = BigUint::from(10_000_u32);
    let premium = BigUint::from(10_000_u32 + max_premium_bps);
    let rational = if target_is_currency0 {
        sqrt.pow(2) * premium / base
    } else {
        sqrt.pow(2) * base / premium
    };
    let root = rational.sqrt();
    let root = if !target_is_currency0 && root.pow(2) < rational {
        root + BigUint::one()
    } else {
        root
    };
    let value = big_to_u256(&root)?;
    let min = U256::from(MIN_SQRT_PRICE + 1);
    let max = U256::from_str(MAX_SQRT_PRICE_DECIMAL)? - U256::from(1);
    Ok(value.max(min).min(max))
}

pub fn sqrt_price_from_amounts(amount0: U256, amount1: U256) -> Result<U256> {
    if amount0.is_zero() || amount1.is_zero() {
        bail!("pool seed amounts must be non-zero");
    }
    let ratio_x192: BigUint =
        u256_to_big(amount1) * (BigUint::one() << 192_u32) / u256_to_big(amount0);
    big_to_u256(&ratio_x192.sqrt())
}

pub fn liquidity_for_amounts(
    sqrt_price_x96: U256,
    sqrt_lower_x96: U256,
    sqrt_upper_x96: U256,
    amount0: U256,
    amount1: U256,
) -> Result<u128> {
    let (lower, upper) = ordered(sqrt_lower_x96, sqrt_upper_x96);
    if lower.is_zero() || lower == upper {
        bail!("invalid liquidity price range");
    }
    let current = sqrt_price_x96.max(lower).min(upper);
    let q96: BigUint = BigUint::one() << 96_u32;
    let lower_big = u256_to_big(lower);
    let upper_big = u256_to_big(upper);
    let current_big = u256_to_big(current);
    let liquidity = if current == lower {
        u256_to_big(amount0) * &lower_big * &upper_big / (&q96 * (&upper_big - &lower_big))
    } else if current == upper {
        u256_to_big(amount1) * &q96 / (&upper_big - &lower_big)
    } else {
        let liquidity0: BigUint =
            u256_to_big(amount0) * &current_big * &upper_big / (&q96 * (&upper_big - &current_big));
        let liquidity1 = u256_to_big(amount1) * &q96 / (&current_big - &lower_big);
        liquidity0.min(liquidity1)
    };
    let value = big_to_u256(&liquidity)?;
    u128::try_from(value).context("position liquidity exceeds uint128")
}

pub fn sqrt_price_deviation_bps(actual: U256, reference: U256) -> Result<u32> {
    if actual.is_zero() || reference.is_zero() {
        bail!("price deviation has a zero price");
    }
    let actual_sq = u256_to_big(actual).pow(2);
    let reference_sq = u256_to_big(reference).pow(2);
    let (high, low) = if actual_sq >= reference_sq {
        (actual_sq, reference_sq)
    } else {
        (reference_sq, actual_sq)
    };
    big_to_u32((high - &low) * BigUint::from(10_000_u32) / low)
}

pub fn simulation_min_amount_out(simulated: U256, tolerance_bps: u32) -> Result<U256> {
    if tolerance_bps > 10_000 {
        bail!("simulation tolerance exceeds 10000 bps");
    }
    Ok(simulated * U256::from(10_000 - tolerance_bps) / U256::from(10_000))
}

pub fn price_impact_bps(
    initial_sqrt: U256,
    final_sqrt: U256,
    target_is_currency0: bool,
) -> Result<u32> {
    let initial_sq = u256_to_big(initial_sqrt).pow(2);
    let final_sq = u256_to_big(final_sqrt).pow(2);
    let (worse, base) = if target_is_currency0 {
        (final_sq, initial_sq)
    } else {
        (initial_sq, final_sq)
    };
    if worse <= base {
        return Ok(0);
    }
    big_to_u32(((worse - &base) * BigUint::from(10_000_u32)) / base)
}

pub fn average_price_premium_bps(
    amount_in: U256,
    amount_out: U256,
    launch_sqrt: U256,
    target_is_currency0: bool,
) -> Result<u32> {
    if amount_out.is_zero() {
        bail!("zero simulated output");
    }
    let input = u256_to_big(amount_in);
    let output = u256_to_big(amount_out);
    let sqrt_sq = u256_to_big(launch_sqrt).pow(2);
    let q192 = BigUint::one() << 192;
    let (average_num, launch_num) = if target_is_currency0 {
        (input * q192, output * sqrt_sq)
    } else {
        (input * sqrt_sq, output * q192)
    };
    if average_num <= launch_num {
        return Ok(0);
    }
    big_to_u32(((average_num - &launch_num) * BigUint::from(10_000_u32)) / launch_num)
}

fn ordered(a: U256, b: U256) -> (U256, U256) {
    if a <= b { (a, b) } else { (b, a) }
}

fn div_round(numerator: BigUint, denominator: BigUint, round_up: bool) -> BigUint {
    let quotient = &numerator / &denominator;
    if round_up && numerator % denominator != BigUint::zero() {
        quotient + BigUint::one()
    } else {
        quotient
    }
}

fn u256_to_big(value: U256) -> BigUint {
    BigUint::from_bytes_be(&value.to_be_bytes::<32>())
}

fn big_to_u256(value: &BigUint) -> Result<U256> {
    let bytes = value.to_bytes_be();
    if bytes.len() > 32 {
        return Err(anyhow!("U256 overflow"));
    }
    Ok(U256::from_be_slice(&bytes))
}

fn big_to_u32(value: BigUint) -> Result<u32> {
    let digits = value.to_u32_digits();
    match digits.as_slice() {
        [] => Ok(0),
        [value] => Ok(*value),
        _ => bail!("basis-point result overflow"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_math_round_trips() {
        for tick in [MIN_TICK, -60, -1, 0, 1, 60, MAX_TICK - 1] {
            let sqrt = get_sqrt_price_at_tick(tick).unwrap();
            assert_eq!(get_tick_at_sqrt_price(sqrt).unwrap(), tick);
        }
    }

    #[test]
    fn known_tick_zero_price() {
        assert_eq!(get_sqrt_price_at_tick(0).unwrap(), q96());
    }

    #[test]
    fn absolute_guard_at_one_to_one() {
        let min = absolute_min_amount_out(U256::from(1_000_000), q96(), true, 1000).unwrap();
        assert_eq!(min, U256::from(909_091));
    }

    #[test]
    fn simulation_guard_rounds_down() {
        assert_eq!(
            simulation_min_amount_out(U256::from(1000), 200).unwrap(),
            U256::from(980)
        );
    }

    #[test]
    fn price_impact_and_average_price_are_normalized() {
        let initial = q96();
        let final_price = get_sqrt_price_at_tick(100).unwrap();
        assert!(price_impact_bps(initial, final_price, true).unwrap() >= 100);
        assert_eq!(
            average_price_premium_bps(U256::from(1_000), U256::from(1_000), initial, true).unwrap(),
            0
        );
    }

    #[test]
    fn decimal_normalization_cancels_in_raw_guard() {
        let min =
            absolute_min_amount_out(U256::from(1_000_000_000_000_000_000_u128), q96(), true, 0)
                .unwrap();
        assert_eq!(min, U256::from(1_000_000_000_000_000_000_u128));
    }
}
