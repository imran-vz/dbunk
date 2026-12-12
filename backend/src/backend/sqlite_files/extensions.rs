//! Only load bytes explicitly pinned in a local profile. Keep SQLite's SQL
//! load_extension() function disabled, including while opening a database.
use super::*;
use crate::SqliteExtension;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const BAD_PATH: &str = "Choose an absolute path to a regular SQLite extension file";
const CHANGE: &str =
    "SQLite extension differs from the trusted SHA-256. Check the file before changing the pin";
const STORAGE: &str = "Could not stage the verified SQLite extension in a private directory";

pub(super) fn validate(list: &[SqliteExtension]) -> Result<(), String> {
    if list.len() > 8 {
        return Err("Select up to eight trusted SQLite extensions".into());
    }
    let mut paths = std::collections::HashSet::new();
    for extension in list {
        let path = Path::new(&extension.path);
        if !path.is_absolute()
            || extension.path.len() > 4096
            || extension.path.chars().any(char::is_control)
            || !matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("dylib" | "so" | "dll")
            )
        {
            return Err(BAD_PATH.into());
        }
        if !paths.insert(path) {
            return Err("A SQLite extension can only be loaded once".into());
        }
        if extension.sha256.len() != 64 || !extension.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(
                "Supply the SHA-256 of each trusted SQLite extension as 64 hex digits".into(),
            );
        }
        if extension.entry_point.as_deref().is_some_and(|name| {
            !name.starts_with("sqlite3_")
                || !name.ends_with("_init")
                || name.len() > 128
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }) {
            return Err("Use an SQLite entry point such as sqlite3_extension_init".into());
        }
    }
    Ok(())
}

pub(super) fn stage(
    mut options: SqliteConnectOptions,
    list: Vec<SqliteExtension>,
) -> Result<(SqliteConnectOptions, tempfile::TempDir), String> {
    validate(&list)?;
    let dir = tempfile::Builder::new()
        .prefix("dbunk-extensions-")
        .tempdir()
        .map_err(|_| STORAGE)?;
    let mut remaining = MAX_BYTES;
    for (i, extension) in list.iter().enumerate() {
        let path = Path::new(&extension.path);
        let mut input = std::fs::OpenOptions::new();
        input.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            input.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let input = input.open(path).map_err(|_| BAD_PATH)?;
        let meta = input.metadata().map_err(|_| BAD_PATH)?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(BAD_PATH.into());
        }
        // Use a private snapshot, so replacing the original after hashing
        // cannot change the bytes handed to the dynamic loader.
        let folder = dir.path().join(i.to_string());
        std::fs::create_dir(&folder).map_err(|_| STORAGE)?;
        let target = folder.join(path.file_name().ok_or(BAD_PATH)?);
        let mut output = std::fs::File::create_new(&target).map_err(|_| STORAGE)?;
        let mut digest = Sha256::new();
        let mut buffer = [0u8; 16384];
        let mut input = input.take(remaining + 1);
        loop {
            let n = input.read(&mut buffer).map_err(|_| BAD_PATH)?;
            if n == 0 {
                break;
            }
            remaining = remaining
                .checked_sub(n as u64)
                .ok_or("SQLite extensions exceed 64 MiB combined")?;
            digest.update(&buffer[..n]);
            output.write_all(&buffer[..n]).map_err(|_| STORAGE)?;
        }
        drop(output);
        if !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(&extension.sha256) {
            return Err(CHANGE.into());
        }
        let filename = target.to_str().ok_or(STORAGE)?.to_owned();
        options = match &extension.entry_point {
            Some(symbol) => options.extension_with_entrypoint(filename, symbol.clone()),
            None => options.extension(filename),
        };
    }
    Ok((options, dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verified_snapshot_cannot_be_replaced_via_the_original_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("example.dylib");
        std::fs::write(&file, b"first").unwrap();
        let entry = SqliteExtension {
            path: file.to_string_lossy().into_owned(),
            sha256: format!("{:x}", Sha256::digest(b"first")),
            entry_point: None,
        };
        let (_, staged) = stage(SqliteConnectOptions::new(), vec![entry.clone()]).unwrap();
        std::fs::write(&file, b"second").unwrap();
        assert_eq!(
            std::fs::read(staged.path().join("0/example.dylib")).unwrap(),
            b"first"
        );
        assert!(matches!(stage(SqliteConnectOptions::new(),vec![entry]), Err(e) if e == CHANGE));
    }
}
