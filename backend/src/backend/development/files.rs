use super::{canonical_uuid, Marker, MARKER};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

pub(in crate::backend) fn create_directory(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Development profile needs a parent directory")?;
    if !path.is_absolute()
        || parent
            .canonicalize()
            .map_err(|_| "Development profile parent is unavailable")?
            != parent
        || path.file_name().is_none()
        || path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err("Development profile needs an absolute canonical path without symlinks".into());
    }
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|_| "Development profile creation requires a new directory")?;
    validate_directory(path)
}

fn validate_directory(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || path
            .canonicalize()
            .map_err(|_| "Development profile is unavailable")?
            != path
    {
        return Err("Development profile must be canonical without symlinks".into());
    }
    let metadata =
        std::fs::symlink_metadata(path).map_err(|_| "Development profile is unavailable")?;
    if !metadata.is_dir() {
        return Err("Development profile is not a directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o777 != 0o700 || metadata.uid() != unsafe { libc::geteuid() } {
            return Err("Development profile must be owned by this user with mode 0700".into());
        }
    }
    Ok(())
}

fn validate_file(file: &File) -> Result<(), String> {
    validate_open_file(file, None)
}

fn validate_open_file(file: &File, _transient_path: Option<&Path>) -> Result<(), String> {
    let metadata = file
        .metadata()
        .map_err(|_| "Development profile file is unavailable")?;
    if !metadata.is_file() {
        return Err("Development profile contains a foreign file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Closing the SQLite pool may unlink a WAL/SHM after open but
        // before fstat. Only accept a vanished path, never a replacement.
        let unlinked = metadata.nlink() == 0
            && _transient_path.is_some_and(|path| {
                path.symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            });
        if (metadata.nlink() != 1 && !unlinked)
            || metadata.mode() & 0o777 != 0o600
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(
                "Development profile files must be private, owned and not hard-linked".into(),
            );
        }
    }
    Ok(())
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
}

pub(in crate::backend) fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "Development profile file already exists or cannot be created")?;
    validate_file(&file)?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "Development profile file could not be committed".into())
}

pub(in crate::backend) fn lock(path: &Path) -> Result<File, String> {
    let file = options()
        .read(true)
        .write(true)
        .create(true)
        .open(path.join(".dbunk-native-lock"))
        .map_err(|_| "Development profile lock is unavailable")?;
    validate_file(&file)?;
    file.try_lock()
        .map_err(|_| "Development profile is already in use")?;
    Ok(file)
}

/// Shared filesystem primitives; each constructor supplies exactly its own marker name.
pub(in crate::backend) fn validate_files(path: &Path, marker_name: &str) -> Result<File, String> {
    validate_directory(path)?;
    for entry in std::fs::read_dir(path).map_err(|_| "Development profile is unavailable")? {
        let entry = entry.map_err(|_| "Development profile is unavailable")?;
        // SQLite may remove its transient WAL/SHM files between listing and
        // opening; only those names may vanish without refusing the profile.
        let transient = entry
            .file_name()
            .to_str()
            .is_some_and(|name| matches!(name, "dbunk.sqlite-wal" | "dbunk.sqlite-shm"));
        let vanished =
            |error: &std::io::Error| transient && error.kind() == std::io::ErrorKind::NotFound;
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if vanished(&error) => continue,
            Err(_) => return Err("Development profile file is unavailable".into()),
        };
        if !file_type.is_file()
            || !entry.file_name().to_str().is_some_and(|name| {
                [
                    marker_name,
                    ".dbunk-native-lock",
                    "launch.json",
                    "dbunk.sqlite",
                    "dbunk.sqlite-wal",
                    "dbunk.sqlite-shm",
                ]
                .contains(&name)
            })
        {
            return Err("Development profile contains a foreign file or symlink".into());
        }
        let file = match options().read(true).open(entry.path()) {
            Ok(file) => file,
            Err(error) if vanished(&error) => continue,
            Err(_) => return Err("Development profile file is unavailable".into()),
        };
        validate_open_file(&file, transient.then(|| entry.path()).as_deref())?;
    }
    lock(path)
}

pub(in crate::backend) fn read_marker(path: &Path, marker_name: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    options()
        .read(true)
        .open(path.join(marker_name))
        .map_err(|_| "Native ownership marker missing")?
        .take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| "Development marker could not be read")?;
    if bytes.len() > 8192 {
        return Err("Development marker is too large".into());
    }
    Ok(bytes)
}

pub(super) fn validate(path: &Path) -> Result<(Marker, File), String> {
    let lock = validate_files(path, MARKER)?;
    let bytes = read_marker(path, MARKER)?;
    let marker: Marker =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid development marker")?;
    if marker.version != 1 || marker.path != path {
        return Err("Development marker version or path does not match".into());
    }
    canonical_uuid(&marker.profile_id)?;
    canonical_uuid(&marker.credential_namespace)?;
    if marker.profile_id == marker.credential_namespace {
        return Err("Development credential namespace must be independently generated".into());
    }
    marker.fixtures.validate()?;
    Ok((marker, lock))
}

pub(in crate::backend) fn sync_directory(path: &Path) -> Result<(), String> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|_| "Development directory could not be committed".into())
}

#[cfg(all(unix, test))]
#[test]
fn only_vanished_sqlite_sidecars_may_have_zero_links() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dbunk.sqlite-wal");
    write_new(&path, b"").unwrap();
    let file = File::open(&path).unwrap();
    let alias = dir.path().join("held");
    std::fs::hard_link(&path, &alias).unwrap();
    assert!(validate_open_file(&file, Some(&path)).is_err());
    std::fs::remove_file(&alias).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(validate_file(&file).is_err());
    validate_open_file(&file, Some(&path)).unwrap();
    std::os::unix::fs::symlink(&alias, &path).unwrap();
    assert!(validate_open_file(&file, Some(&path)).is_err());
}
