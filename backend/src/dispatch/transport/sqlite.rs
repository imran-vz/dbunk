//! Connection-scoped settings only. Never pass arbitrary PRAGMA fragments
//! from profiles to SQLx or change a file's journal or encryption format.
use crate::AdapterOptions;
use std::collections::BTreeMap;

type Settings = BTreeMap<&'static str, String>;
const INVALID: &str =
    "Use comma-separated SQLite settings such as temp_store=memory,recursive_triggers=on";
const UNSUPPORTED: &str = "Unsupported SQLite connection setting";
const VALUE: &str = "Invalid SQLite setting value";
const DUPLICATE: &str = "Specify each SQLite setting only once";

fn choice(value: &str, allowed: &[&str]) -> Result<String, String> {
    allowed
        .iter()
        .find(|s| s.eq_ignore_ascii_case(value))
        .map(|s| s.to_string())
        .ok_or_else(|| VALUE.to_string())
}
fn unsigned(value: &str, max: u32) -> Result<String, String> {
    value
        .parse::<u32>()
        .ok()
        .filter(|n| *n <= max)
        .map(|n| n.to_string())
        .ok_or_else(|| VALUE.into())
}
fn pair(key: &str, value: &str) -> Result<(&'static str, String), String> {
    let value = value.trim();
    let name = match key
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '-'], "")
        .as_str()
    {
        "synchronous" => {
            return Ok((
                "synchronous",
                choice(
                    value,
                    &["OFF", "NORMAL", "FULL", "EXTRA", "0", "1", "2", "3"],
                )?,
            ))
        }
        "tempstore" => {
            return Ok((
                "temp_store",
                choice(value, &["DEFAULT", "FILE", "MEMORY", "0", "1", "2"])?,
            ))
        }
        "threads" => return Ok(("threads", unsigned(value, 8)?)),
        "walautocheckpoint" => {
            return Ok(("wal_autocheckpoint", unsigned(value, i32::MAX as u32)?))
        }
        "analysislimit" => return Ok(("analysis_limit", unsigned(value, i32::MAX as u32)?)),
        "automaticindex" => "automatic_index",
        "cachespill" => "cache_spill",
        "recursivetriggers" => "recursive_triggers",
        "trustedschema" => "trusted_schema",
        "reverseunorderedselects" => "reverse_unordered_selects",
        "cellsizecheck" => "cell_size_check",
        _ => return Err(UNSUPPORTED.into()),
    };
    let setting = match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => "ON",
        "0" | "false" | "off" | "no" => "OFF",
        _ => return Err(VALUE.into()),
    };
    Ok((name, setting.into()))
}

fn parse(text: Option<&str>) -> Result<Settings, String> {
    let mut map = Settings::new();
    if let Some(text) = text {
        if text.len() > 2048 || text.chars().any(char::is_control) {
            return Err(INVALID.into());
        }
        for item in text.split(',') {
            let (key, value) = item.split_once('=').ok_or(INVALID)?;
            let (name, setting) = pair(key, value)?;
            if map.insert(name, setting).is_some() {
                return Err(DUPLICATE.into());
            }
        }
    }
    Ok(map)
}

#[cfg(feature = "isolated-profile")]
pub(crate) fn import(
    params: std::collections::HashMap<String, String>,
) -> Result<Option<String>, String> {
    let mut map = Settings::new();
    for (key, value) in params {
        let (name, setting) = pair(&key, &value)?;
        if map.insert(name, setting).is_some() {
            return Err(DUPLICATE.into());
        }
    }
    Ok((!map.is_empty()).then(|| {
        map.into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    }))
}

/// A negative cache_size requests KiB instead of pages.
pub(crate) fn pragmas(options: &AdapterOptions) -> Result<Settings, String> {
    let mut map = parse(options.sqlite_pragmas.as_deref())?;
    if let Some(kib) = options.sqlite_cache_kib {
        map.insert("cache_size", format!("-{kib}"));
    }
    if let Some(bytes) = options.sqlite_mmap_bytes {
        map.insert("mmap_size", bytes.to_string());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_typed_connection_settings_are_emitted() {
        let values = parse(Some(
            "temp_store=memory, recursiveTriggers=yes,analysis_limit=0008",
        ))
        .unwrap();
        assert_eq!(values["temp_store"], "MEMORY");
        assert_eq!(values["recursive_triggers"], "ON");
        assert_eq!(values["analysis_limit"], "8");
        for text in [
            "threads=-1",
            "threads=9",
            "journal_mode=OFF",
            "user_version=2",
            "key=abc",
            "trustedSchema=true,trusted_schema=false",
            "temp_store=FILE;VACUUM",
            "wal_autocheckpoint=2147483648",
            "automatic_index=ON--",
        ] {
            assert!(parse(Some(text)).is_err(), "{text}");
        }
    }
}
