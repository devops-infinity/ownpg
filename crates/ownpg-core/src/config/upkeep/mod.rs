mod json_edit_in_place;
mod table;
#[cfg(test)]
mod tests;
mod toml_edit_in_place;

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use self::toml_edit_in_place::OldDefault;
pub(super) use self::toml_edit_in_place::set_keys;
use super::AppPaths;
use super::profile::{
    create_private_directory, lock_profiles, open_private, read_capped_handle, sync_directory,
    write_private,
};
use crate::hash::sha256_hex;
use crate::tool_specs::version_triple;

const STATE_FILE: &str = "settings-upkeep.json";
const LOCK_FILE: &str = "settings-upkeep.lock";
const STATE_FORMAT: u64 = 1;
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STEP: Duration = Duration::from_millis(20);
const KEEP_OLD_FILE_DAYS: u64 = 30;
const DAY_SECONDS: u64 = 86_400;
const MAX_NAMES_A_DAY: u32 = 100;
const NEW_FILE_PREFIX: &str = ".ownpg-upkeep-";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Edited {
    text: String,
    changes: Vec<String>,
    reasons: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Reading {
    NotOurs,
    Current,
    Edited(Edited),
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Profiles,
    Callers,
    BackupPolicy,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    v: u64,
    files: BTreeMap<String, Look>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    untold: Vec<Update>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Update {
    pub(crate) file: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Look {
    version: String,
    fingerprint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    old_files: Vec<OldFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OldFile {
    name: String,
    at: u64,
    message: String,
}

impl OldFile {
    const fn is_over(&self, now: u64) -> bool {
        now.saturating_sub(self.at) >= KEEP_OLD_FILE_DAYS.saturating_mul(DAY_SECONDS)
    }
}

struct Done {
    fingerprint: String,
    old_file: Option<OldFile>,
}

fn is_newer(version: &str, than: &str) -> bool {
    matches!(
        (version_triple(version), version_triple(than)),
        (Some(version), Some(than)) if version > than
    )
}

fn seconds_at(text: &str) -> Option<u64> {
    let moment =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(moment.unix_timestamp()).ok()
}

fn is_left_over(old: &OldDefault, look: Option<&Look>, fingerprint: &str, changed_at: u64) -> bool {
    let is_older_than_the_change = seconds_at(old.until.at).is_some_and(|at| changed_at < at);
    match look {
        None => is_older_than_the_change,
        Some(look) if is_newer(old.until.version, &look.version) => true,
        Some(look) => look.fingerprint == fingerprint && is_older_than_the_change,
    }
}

fn read_state(state_dir: &Path) -> Option<State> {
    let state: State = std::fs::read(state_dir.join(STATE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    (state.v <= STATE_FORMAT).then_some(state)
}

fn write_state(state_dir: &Path, state: &State) {
    let written = serde_json::to_vec(state)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            write_private(&state_dir.join(STATE_FILE), &bytes).map_err(|error| error.to_string())
        });
    if let Err(error) = written {
        tracing::debug!(%error, "the upkeep of the settings could not remember its work");
    }
}

fn within_the_wait<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let started = Instant::now();
    loop {
        if let Some(got) = attempt() {
            return Some(got);
        }
        if started.elapsed() >= LOCK_WAIT {
            return None;
        }
        std::thread::sleep(LOCK_STEP);
    }
}

fn state_lock(state_dir: &Path) -> Option<File> {
    create_private_directory(state_dir).ok()?;
    let file = crate::notices::private_file(&state_dir.join(LOCK_FILE)).ok()?;
    within_the_wait(|| file.try_lock().ok())?;
    Some(file)
}

#[cfg(unix)]
fn is_ours_to_write(metadata: &Metadata, state_dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let own_user = std::fs::metadata(state_dir).map(|folder| folder.uid());
    own_user.is_ok_and(|user| user == metadata.uid()) && !metadata.permissions().readonly()
}

#[cfg(not(unix))]
fn is_ours_to_write(metadata: &Metadata, _state_dir: &Path) -> bool {
    !metadata.permissions().readonly()
}

pub(super) fn keep_old_file(file: &Path, text: impl AsRef<[u8]>, now: u64) -> Option<String> {
    let text = text.as_ref();
    let stem = file.file_stem()?.to_string_lossy();
    let extension = file
        .extension()
        .map_or_else(String::new, |found| format!(".{}", found.to_string_lossy()));
    let day = time::OffsetDateTime::from_unix_timestamp(i64::try_from(now).ok()?)
        .ok()?
        .date()
        .to_string();
    for count in 1..=MAX_NAMES_A_DAY {
        let number = if count == 1 {
            String::new()
        } else {
            format!("-{count}")
        };
        let name = format!("{stem}.{day}{number}{extension}");
        let kept = file.with_file_name(&name);
        if super::profile::create_private(&kept, text).is_ok() {
            return Some(name);
        }
        match std::fs::read(&kept) {
            Ok(bytes) if bytes == text => return Some(name),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

pub(super) fn replace(
    file: &Path,
    text: &str,
    like: &Metadata,
    before: &str,
) -> std::io::Result<()> {
    let folder = file.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    super::profile::sweep_stale_temporaries(folder, NEW_FILE_PREFIX);
    let mut fresh = tempfile::Builder::new()
        .prefix(NEW_FILE_PREFIX)
        .tempfile_in(folder)?;
    fresh.write_all(text.as_bytes())?;
    give_access_of(fresh.as_file(), like)?;
    fresh.as_file().sync_all()?;
    if std::fs::read(file)? != before.as_bytes() {
        return Err(std::io::ErrorKind::ResourceBusy.into());
    }
    fresh.persist(file).map_err(|error| error.error)?;
    sync_directory(folder);
    Ok(())
}

#[cfg(unix)]
fn give_access_of(fresh: &File, like: &Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, fchown};
    if fresh.metadata()?.gid() != like.gid() {
        fchown(fresh, None, Some(like.gid()))?;
    }
    fresh.set_permissions(like.permissions())
}

#[cfg(not(unix))]
fn give_access_of(_fresh: &File, _like: &Metadata) -> std::io::Result<()> {
    Ok(())
}

struct Upkeep<'a> {
    version: &'a str,
    state_dir: &'a Path,
    now: u64,
}

impl Upkeep<'_> {
    fn has_work(&self, state: &State, key: &str) -> bool {
        state.files.get(key).is_none_or(|look| {
            !is_newer(&look.version, self.version)
                && (look.version != self.version
                    || look.old_files.iter().any(|old| old.is_over(self.now)))
        })
    }

    fn look_at(&self, kind: Kind, file: &Path, look: Option<&Look>) -> Option<Done> {
        let handle = open_private(file).ok()?;
        let metadata = handle.metadata().ok()?;
        if !metadata.is_file() || !is_ours_to_write(&metadata, self.state_dir) {
            return None;
        }
        let text = read_capped_handle(handle, file).ok()?;
        let fingerprint = sha256_hex(text.as_bytes());
        let changed_at = metadata
            .modified()
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or(self.now, |since| since.as_secs());
        let reading = match kind {
            Kind::Profiles => toml_edit_in_place::read(&text, &table::PROFILES, |old| {
                is_left_over(old, look, &fingerprint, changed_at)
            }),
            Kind::Callers => json_edit_in_place::read_callers(&text),
            Kind::BackupPolicy => json_edit_in_place::read_backup_policy(&text),
        };
        let edited = match reading {
            Reading::NotOurs => return None,
            Reading::Current => {
                return Some(Done {
                    fingerprint,
                    old_file: None,
                });
            }
            Reading::Edited(edited) => edited,
        };
        let name = crate::notices::file_name_of(file);
        let old_name = keep_old_file(file, &text, self.now)?;
        if let Err(error) = replace(file, &edited.text, &metadata, &text) {
            tracing::debug!(%error, file = %file.display(), "a settings file stays as it is");
            let _ = std::fs::remove_file(file.with_file_name(&old_name));
            return None;
        }
        Some(Done {
            fingerprint: sha256_hex(edited.text.as_bytes()),
            old_file: Some(OldFile {
                message: format!(
                    "OwnPG {} brought {name} up to date (the old file is {old_name} for {KEEP_OLD_FILE_DAYS} days): {} ({})",
                    self.version,
                    edited.changes.join(", "),
                    edited.reasons.join("; ")
                ),
                name: old_name,
                at: self.now,
            }),
        })
    }

    fn bring_up_to_date(&self, kind: Kind, path: &Path) {
        let Ok(file) = std::fs::canonicalize(path) else {
            return;
        };
        let key = file.to_string_lossy().into_owned();
        if !read_state(self.state_dir).is_some_and(|state| self.has_work(&state, &key)) {
            return;
        }
        let Some(_held) = state_lock(self.state_dir) else {
            return;
        };
        let _profile_held = match kind {
            Kind::Profiles => {
                let Some(lock) = within_the_wait(|| lock_profiles(path).ok()) else {
                    return;
                };
                Some(lock)
            }
            Kind::Callers | Kind::BackupPolicy => None,
        };
        let Some(mut state) = read_state(self.state_dir).filter(|state| self.has_work(state, &key))
        else {
            return;
        };
        let mut look = state.files.remove(&key).unwrap_or_default();
        if look.version != self.version {
            let known = (!look.version.is_empty()).then_some(&look);
            let Some(done) = self.look_at(kind, &file, known) else {
                return;
            };
            self.version.clone_into(&mut look.version);
            look.fingerprint = done.fingerprint;
            if let Some(old_file) = done.old_file {
                state.untold.push(Update {
                    file: crate::notices::file_name_of(&file),
                    message: old_file.message.clone(),
                });
                look.old_files.push(old_file);
            }
        }
        look.old_files.retain(|old| {
            !old.is_over(self.now)
                || std::fs::remove_file(file.with_file_name(&old.name))
                    .is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
        });
        state.files.retain(|known, _| Path::new(known).exists());
        state.files.insert(key, look);
        state.v = STATE_FORMAT;
        write_state(self.state_dir, &state);
    }
}

pub fn bring_up_to_date(paths: &AppPaths) {
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return;
    };
    let upkeep = Upkeep {
        version: crate::VERSION,
        state_dir: &paths.data_dir,
        now: now.as_secs(),
    };
    for (kind, path) in [
        (Kind::Profiles, paths.config_file.clone()),
        (
            Kind::Callers,
            paths.data_dir.join(crate::error::CALLERS_FILE),
        ),
        (
            Kind::BackupPolicy,
            paths
                .data_dir
                .join(crate::tools::backup_lifecycle::POLICY_FILE),
        ),
    ] {
        upkeep.bring_up_to_date(kind, &path);
    }
}

#[must_use]
pub fn changes(data_dir: &Path) -> Vec<String> {
    read_state(data_dir)
        .map(|state| {
            state
                .files
                .into_values()
                .flat_map(|look| look.old_files)
                .map(|old| old.message)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn take_untold(data_dir: &Path) -> Vec<Update> {
    if read_state(data_dir).is_none_or(|state| state.untold.is_empty()) {
        return Vec::new();
    }
    let Some(_held) = state_lock(data_dir) else {
        return Vec::new();
    };
    let Some(mut state) = read_state(data_dir) else {
        return Vec::new();
    };
    let untold = std::mem::take(&mut state.untold);
    write_state(data_dir, &state);
    untold
}
