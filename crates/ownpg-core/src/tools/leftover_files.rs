use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::DIRECTORY_WALK_DEPTH;
use crate::config::Settings;
use crate::notices::file_name_of;

pub(crate) const PASSWORD_PREFIX: &str = "ownpg-pgpass-";
pub(crate) const RESTORE_PREFIX: &str = "ownpg-restore-";
pub(crate) const INITDB_PREFIX: &str = "ownpg-initdb-";
pub(crate) const COPY_PREFIX: &str = "ownpg-copy-";
pub(crate) const TRANSFER_PREFIX: &str = "ownpg-transfer-";
pub(crate) const SWEEP_AFTER_START: Duration = Duration::from_secs(90);
pub(crate) const SWEEP_AGAIN: Duration = Duration::from_secs(3_600);

const MIN_LEFTOVER_AGE: Duration = Duration::from_secs(60);
const MIN_QUIET_TIME: Duration = Duration::from_secs(2);
#[cfg(not(unix))]
const CERTAIN_LEFTOVER_AGE: Duration = Duration::from_secs(90_000);

#[derive(Debug)]
pub(crate) struct InUse {
    _locked_file: Option<File>,
}

pub(crate) fn mark_in_use(path: &Path) -> InUse {
    let locked_file = File::open(path)
        .ok()
        .filter(|file| cfg!(unix) && file.try_lock().is_ok());
    InUse {
        _locked_file: locked_file,
    }
}

fn newest_change(path: &Path, depth: u32) -> Option<std::time::SystemTime> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let own = metadata.modified().ok()?;
    if !metadata.is_dir() || depth > DIRECTORY_WALK_DEPTH {
        return Some(own);
    }
    let inside = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter_map(|directory_entry| newest_change(&directory_entry.path(), depth + 1))
        .max();
    Some(inside.map_or(own, |inside| own.max(inside)))
}

fn is_older_than(path: &Path, age: Duration) -> bool {
    newest_change(path, 0)
        .and_then(|changed| changed.elapsed().ok())
        .is_some_and(|elapsed| elapsed >= age)
}

#[cfg(unix)]
fn has_no_owner(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| file.try_lock().is_ok())
}

#[cfg(not(unix))]
fn has_no_owner(path: &Path) -> bool {
    is_older_than(path, CERTAIN_LEFTOVER_AGE)
}

pub(crate) fn is_abandoned(path: &Path) -> bool {
    is_older_than(path, MIN_QUIET_TIME) && has_no_owner(path)
}

pub(crate) fn remove(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let removed = if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(error) = removed
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %path.display(), "a file of an earlier run could not be removed");
        return Some(format!("{}: {error}", file_name_of(path)));
    }
    None
}

fn leftovers_in(directory: &Path, is_ours: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|directory_entry| is_ours(&directory_entry.file_name().to_string_lossy()))
        .map(|directory_entry| directory_entry.path())
        .filter(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.file_type().is_symlink())
                && is_older_than(path, MIN_LEFTOVER_AGE)
                && has_no_owner(path)
        })
        .collect()
}

pub(crate) fn is_temporary(name: &str) -> bool {
    [
        PASSWORD_PREFIX,
        RESTORE_PREFIX,
        INITDB_PREFIX,
        COPY_PREFIX,
        TRANSFER_PREFIX,
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

pub(crate) fn sweep_secrets(directory: &Path) -> Vec<String> {
    leftovers_in(directory, is_temporary)
        .iter()
        .filter_map(|path| {
            tracing::info!(path = %path.display(), "removing a temporary file that an earlier run left behind");
            remove(path)
        })
        .collect()
}

pub(crate) fn sweep_partials(directory: &Path) -> Vec<String> {
    let is_partial = |name: &str| name.ends_with(super::host::PARTIAL_SUFFIX);
    leftovers_in(directory, is_partial)
        .iter()
        .filter_map(|path| {
            tracing::info!(path = %path.display(), "removing a partial output left by an earlier run");
            remove(path)
        })
        .collect()
}

pub(crate) fn sweep_everything(settings: &Settings, identity: Option<&str>) -> Vec<String> {
    let mut left = sweep_secrets(&settings.paths.data_dir);
    let earlier = settings
        .output_dir
        .as_ref()
        .map(|folder| folder.value.clone());
    let own = super::backup_place::own_folder(settings, identity);
    let own = own.filter(|own| Some(own) != earlier.as_ref());
    for folder in earlier.iter().chain(&own) {
        left.extend(sweep_secrets(folder));
        left.extend(sweep_partials(folder));
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aged(path: &Path, seconds: u64) {
        let old_time = std::time::SystemTime::now() - Duration::from_secs(seconds);
        File::open(path).unwrap().set_modified(old_time).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secrets_of_a_dead_run_go_at_once_and_those_in_use_stay() {
        let folder = tempfile::tempdir().unwrap();
        let place = |name: &str| folder.path().join(name);
        for prefix in [PASSWORD_PREFIX, RESTORE_PREFIX, INITDB_PREFIX] {
            std::fs::write(place(&format!("{prefix}dead")), "secret").unwrap();
            aged(&place(&format!("{prefix}dead")), 120);
        }
        for prefix in [COPY_PREFIX, TRANSFER_PREFIX] {
            let dead = place(&format!("{prefix}dead"));
            std::fs::create_dir(&dead).unwrap();
            std::fs::write(dead.join("roles.sql"), "hash").unwrap();
            aged(&dead.join("roles.sql"), 120);
            aged(&dead, 120);
        }
        let used = place("ownpg-pgpass-used");
        std::fs::write(&used, "secret").unwrap();
        aged(&used, 120);
        let in_use = mark_in_use(&used);
        std::fs::write(place("ownpg-pgpass-fresh"), "secret").unwrap();
        std::fs::write(place("app.dump"), "mine").unwrap();
        aged(&place("app.dump"), 120);
        sweep_secrets(folder.path());
        let mut remaining: Vec<String> = std::fs::read_dir(folder.path())
            .unwrap()
            .map(|directory_entry| {
                directory_entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        remaining.sort();
        assert_eq!(
            remaining,
            ["app.dump", "ownpg-pgpass-fresh", "ownpg-pgpass-used"]
        );
        drop(in_use);
        sweep_secrets(folder.path());
        assert!(!used.exists());
    }
}
