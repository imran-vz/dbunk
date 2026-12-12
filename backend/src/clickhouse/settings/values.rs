//! Wire values are shared by HTTP parameters and native string settings.
//! Quotes group a single value in the profile. They are never sent as SQL.
pub(super) fn pair(input: &str) -> Result<(&str, &str, Option<&str>), String> {
    const EXAMPLE: &str =
        "Use ClickHouse settings like max_block_size=8192, join_algorithm='direct,hash'";
    let (key, rest) = input.split_once('=').ok_or(EXAMPLE)?;
    let rest = rest.trim_start();
    let (value, next) = match rest.chars().next() {
        Some(quote @ ('\'' | '"')) => {
            let (value, tail) = rest[1..].split_once(quote).ok_or(EXAMPLE)?;
            let tail = tail.trim_start();
            let next = if tail.is_empty() {
                None
            } else {
                Some(tail.strip_prefix(',').ok_or(EXAMPLE)?)
            };
            (value, next)
        }
        _ => match rest.split_once(',') {
            Some((value, tail)) => (value.trim_end(), Some(tail)),
            None => (rest.trim_end(), None),
        },
    };
    Ok((key.trim(), value, next))
}

pub(super) fn boolean(value: &mut &str) -> bool {
    if value.eq_ignore_ascii_case("true") {
        *value = "1";
    } else if value.eq_ignore_ascii_case("false") {
        *value = "0";
    }
    matches!(*value, "0" | "1")
}

pub(super) fn number(value: &str, min: u64, max: u64) -> bool {
    value.len() <= 20
        && value.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<u64>().is_ok_and(|n| (min..=max).contains(&n))
}

// Restrict settings to positive fixed point values. Do not round a tiny limit
// down to a zero sentinel or accept NaN and infinity.
pub(super) fn decimal(value: &str, max: u64) -> bool {
    let Some((whole, fraction)) = value.split_once('.') else {
        return number(value, 1, max);
    };
    if !number(whole, 0, max) || !number(fraction, 0, 999_999) || fraction.len() > 6 {
        return false;
    }
    if fraction.bytes().any(|b| b != b'0') {
        number(whole, 0, max - 1)
    } else {
        number(whole, 1, max)
    }
}

pub(super) fn join_algorithms(value: &str) -> bool {
    let mut seen = Vec::new();
    for algorithm in value.split(',') {
        if !matches!(
            algorithm,
            "auto"
                | "hash"
                | "parallel_hash"
                | "grace_hash"
                | "partial_merge"
                | "full_sorting_merge"
                | "direct"
                | "prefer_partial_merge"
        ) || seen.contains(&algorithm)
        {
            return false;
        }
        seen.push(algorithm);
    }
    true
}

pub(super) fn check_pairs(entries: &[(&str, &str)]) -> Result<(), String> {
    let get = |name: &str| {
        entries
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    };
    if get("allow_experimental_analyzer").is_some() && get("enable_analyzer").is_some() {
        return Err("Choose one ClickHouse analyzer setting".into());
    }
    if get("select_sequential_consistency") == Some("1")
        && get("insert_quorum_parallel") == Some("1")
    {
        return Err("Sequential reads require insert_quorum_parallel=0".into());
    }
    if get("async_insert") == Some("1") && get("wait_for_async_insert") != Some("1") {
        return Err("Set wait_for_async_insert=1 to confirm asynchronous writes".into());
    }
    if get("async_insert_busy_timeout_ms").is_some()
        && get("async_insert_busy_timeout_max_ms").is_some()
    {
        return Err("Choose one ClickHouse async insert maximum timeout".into());
    }
    for (lower, upper) in [
        (
            "async_insert_busy_timeout_min_ms",
            "async_insert_busy_timeout_ms",
        ),
        (
            "async_insert_busy_timeout_min_ms",
            "async_insert_busy_timeout_max_ms",
        ),
        (
            "grace_hash_join_initial_buckets",
            "grace_hash_join_max_buckets",
        ),
        ("min_joined_block_size_rows", "max_joined_block_size_rows"),
        ("min_joined_block_size_bytes", "max_joined_block_size_bytes"),
        ("min_execution_speed", "max_execution_speed"),
        ("min_execution_speed_bytes", "max_execution_speed_bytes"),
    ] {
        let number = |name| get(name).and_then(|value| value.parse::<u64>().ok());
        if matches!((number(lower), number(upper)), (Some(min), Some(max)) if min > max) {
            return Err(format!("ClickHouse {lower} cannot exceed {upper}"));
        }
    }
    Ok(())
}
