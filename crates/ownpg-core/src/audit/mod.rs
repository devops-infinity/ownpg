mod export;
mod verify;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::config::{AuditFailure, AuditSettings, Mode};
use crate::error::{Error, Result};
use crate::hash::sha256_hex;
use crate::identity::PrincipalKind;
use crate::notices::file_name_of;

pub use export::{Exported, TimeRange, export_records, export_to_file};
pub use verify::{Verified, verify_chain};

pub const FORMAT_VERSION: u32 = 1;
const CHAIN_START: &str = "chain-start";
const GAP: &str = "gap";
const PRUNED: &str = "pruned";
const TAIL_SCAN_BYTES: u64 = 65_536;
const SECONDS_PER_DAY: u64 = 86_400;
const SECONDS_PER_DAY_SIGNED: i64 = 86_400;
const HEAD_SUFFIX: &str = ".head";
const DEFAULT_LABEL: &str = "default";
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const READONLY_FILE_MODE: u32 = 0o400;
const LABEL_DIGEST_HEX_CHARS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allowed,
    Refused,
    DryRun,
    ConfirmedArgument,
    ConfirmedElicitation,
    Unparsed,
}

impl Decision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Refused => "refused",
            Self::DryRun => "dry_run",
            Self::ConfirmedArgument => "confirmed_argument",
            Self::ConfirmedElicitation => "confirmed_elicitation",
            Self::Unparsed => "unparsed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Stdio,
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<u64>,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    pub mode: Mode,
    pub transport: Transport,
    pub principal: String,
    pub principal_kind: PrincipalKind,
    pub database: String,
    pub schema: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<String>,
    pub decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_id: Option<String>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_affected: Option<u64>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub superuser: bool,
    #[serde(skip)]
    pub is_change: bool,
}

#[derive(Serialize)]
struct Line<'a> {
    #[serde(rename = "v")]
    format_version: u32,
    timestamp: String,
    #[serde(flatten)]
    entry: &'a Entry,
    #[serde(rename = "prev")]
    previous: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PrunedFile {
    name: String,
    last_hash: String,
}

#[derive(Serialize)]
struct Marker<'a> {
    #[serde(rename = "v")]
    format_version: u32,
    timestamp: String,
    marker: &'static str,
    #[serde(rename = "process")]
    process_id: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_failure: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rotated_from: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    resumed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped_changes: Option<u64>,
    #[serde(rename = "pruned", skip_serializing_if = "<[PrunedFile]>::is_empty")]
    pruned_files: &'a [PrunedFile],
    #[serde(skip_serializing_if = "Option::is_none")]
    cut_off: Option<&'a str>,
    #[serde(rename = "prev")]
    previous: &'a str,
}

impl<'a> Marker<'a> {
    fn new(marker: &'static str, previous: &'a str) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            timestamp: now_rfc3339(),
            marker,
            process_id: std::process::id(),
            on_failure: None,
            rotated_from: None,
            resumed: false,
            dropped: None,
            dropped_changes: None,
            pruned_files: &[],
            cut_off: None,
            previous,
        }
    }
}

pub const SHORT_STATEMENT_CAP: usize = 200;

#[derive(Debug)]
struct OpenLog {
    file: File,
    path: PathBuf,
    written: u64,
    previous: String,
    rotated_to: Option<String>,
    first_line_at: Option<i64>,
    head_trouble: Option<String>,
}

#[derive(Debug, Default)]
struct LogState {
    open: Option<OpenLog>,
    unrecorded_pruned: Vec<PrunedFile>,
    prune_trouble: Option<String>,
    rotation_trouble: Option<String>,
    loss: Option<String>,
}

impl OpenLog {
    fn is_cut_short(&self) -> bool {
        self.file
            .metadata()
            .is_ok_and(|metadata| metadata.len() < self.written)
    }

    fn is_a_day_old(&self, now: i64) -> bool {
        self.first_line_at
            .is_some_and(|started| now.saturating_sub(started) >= SECONDS_PER_DAY_SIGNED)
    }

    #[cfg(unix)]
    fn still_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (self.file.metadata(), fs::symlink_metadata(path)) {
            (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
            _ => false,
        }
    }

    #[cfg(not(unix))]
    fn still_at(&self, path: &Path) -> bool {
        path.exists()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Family {
    PerProcess { prefix: String },
    Fixed { file_name: String },
}

impl Family {
    fn owns(&self, name: &str) -> bool {
        match self {
            Self::PerProcess { prefix } => name
                .strip_prefix(prefix.as_str())
                .and_then(|rest| rest.split_once(".jsonl"))
                .is_some_and(|(process, suffix)| is_digits(process) && is_rotation_suffix(suffix)),
            Self::Fixed { file_name } => name
                .strip_prefix(file_name.as_str())
                .is_some_and(|suffix| !suffix.is_empty() && is_rotation_suffix(suffix)),
        }
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_rotation_suffix(suffix: &str) -> bool {
    if suffix.is_empty() {
        return true;
    }
    let Some(rest) = suffix.strip_prefix('.') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    (1..=2).contains(&parts.len()) && parts.iter().all(|part| is_digits(part))
}

#[derive(Debug)]
pub struct Sink {
    inner: Mutex<LogState>,
    max_bytes: u64,
    keep_file_count: u32,
    keep_days: u32,
    on_failure: AuditFailure,
    base: PathBuf,
    family: Family,
    is_enabled: bool,
    dropped: AtomicU64,
    unreported: AtomicU64,
    unreported_changes: AtomicU64,
    degraded: AtomicBool,
    last_failure: Mutex<Option<String>>,
}

#[must_use]
pub fn rfc3339_instant(text: &str) -> Option<i128> {
    time::OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|moment| moment.unix_timestamp_nanos())
}

pub fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

#[must_use]
fn family_label(profile: Option<&str>) -> String {
    let Some(name) = profile.filter(|name| !name.is_empty()) else {
        return DEFAULT_LABEL.to_owned();
    };
    let label: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect();
    if label == name {
        return label;
    }
    let digest: String = sha256_hex(name.as_bytes())
        .chars()
        .take(LABEL_DIGEST_HEX_CHARS)
        .collect();
    format!("{label}~{digest}")
}

#[must_use]
pub fn default_file_name(profile: Option<&str>, process_id: u32) -> String {
    format!("audit-{}-{process_id}.jsonl", family_label(profile))
}

impl Sink {
    pub fn disabled() -> Self {
        Self {
            inner: Mutex::default(),
            max_bytes: 0,
            keep_file_count: 0,
            keep_days: 0,
            on_failure: AuditFailure::Continue,
            base: PathBuf::new(),
            family: Family::Fixed {
                file_name: String::new(),
            },
            is_enabled: false,
            dropped: AtomicU64::new(0),
            unreported: AtomicU64::new(0),
            unreported_changes: AtomicU64::new(0),
            degraded: AtomicBool::new(false),
            last_failure: Mutex::new(None),
        }
    }

    fn location(
        settings: &AuditSettings,
        data_dir: &Path,
        profile: Option<&str>,
    ) -> (PathBuf, Family) {
        match settings.path.as_ref() {
            Some(path) => {
                let file_name = path
                    .value
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (path.value.clone(), Family::Fixed { file_name })
            }
            None => (
                data_dir.join(default_file_name(profile, std::process::id())),
                Family::PerProcess {
                    prefix: format!("audit-{}-", family_label(profile)),
                },
            ),
        }
    }

    pub fn open(settings: &AuditSettings, data_dir: &Path, profile: Option<&str>) -> Result<Self> {
        if !settings.enabled.value {
            return Ok(Self::disabled());
        }
        let (base, family) = Self::location(settings, data_dir, profile);
        let on_failure = settings.on_failure.value;
        let sink = Self {
            inner: Mutex::default(),
            max_bytes: settings.max_bytes.value,
            keep_file_count: settings.keep_file_count.value,
            keep_days: settings.keep_days.value,
            on_failure,
            base,
            family,
            is_enabled: true,
            dropped: AtomicU64::new(0),
            unreported: AtomicU64::new(0),
            unreported_changes: AtomicU64::new(0),
            degraded: AtomicBool::new(false),
            last_failure: Mutex::new(None),
        };
        if let Err(error) = sink.tend() {
            if on_failure != AuditFailure::Continue {
                return Err(error);
            }
            sink.remember(&error);
            sink.degraded.store(true, Ordering::Release);
        }
        Ok(sink)
    }

    pub fn tend(&self) -> Result<()> {
        if !self.is_enabled {
            return Ok(());
        }
        let mut state = self.lock()?;
        self.prune(&mut state);
        self.make_ready(&mut state)?;
        self.record_pruned(&mut state);
        match state.open.as_mut() {
            Some(open) => self.close_gap(open),
            None => Ok(()),
        }
    }

    fn make_ready(&self, state: &mut LogState) -> Result<()> {
        if state.open.is_none() {
            state.open = Some(open_file(
                &self.base,
                Start::Fresh {
                    on_failure: self.on_failure,
                },
                "",
            )?);
        }
        self.keep_current(state)
    }

    pub fn probe(
        settings: &AuditSettings,
        data_dir: &Path,
        profile: Option<&str>,
    ) -> Result<Option<PathBuf>> {
        if !settings.enabled.value {
            return Ok(None);
        }
        let (base, _) = Self::location(settings, data_dir, profile);
        let unwritable = |source: std::io::Error| Error::AuditUnwritable {
            path: base.clone(),
            source,
        };
        let parent = base
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        crate::config::profile::create_private_directory(parent).map_err(unwritable)?;
        match OpenOptions::new().read(true).append(true).open(&base) {
            Ok(file) => file.try_lock().map_err(|error| match error {
                std::fs::TryLockError::WouldBlock => unwritable(std::io::Error::other(
                    "another process holds this audit file; give each server its own audit_path",
                )),
                std::fs::TryLockError::Error(source) => unwritable(source),
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tempfile::Builder::new()
                    .prefix(".ownpg-probe-")
                    .tempfile_in(parent)
                    .map_err(unwritable)?;
            }
            Err(error) => return Err(unwritable(error)),
        }
        Ok(Some(base))
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.is_enabled
    }

    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.is_enabled.then_some(self.base.as_path())
    }

    #[must_use]
    pub fn on_failure(&self) -> AuditFailure {
        self.on_failure
    }

    #[must_use]
    pub fn upkeep_trouble(&self) -> Option<String> {
        let state = self.inner.lock().ok()?;
        let head_trouble = state
            .open
            .as_ref()
            .and_then(|open| open.head_trouble.clone());
        let troubles: Vec<String> = [
            state.prune_trouble.clone(),
            state.rotation_trouble.clone(),
            head_trouble,
        ]
        .into_iter()
        .flatten()
        .collect();
        (!troubles.is_empty()).then(|| troubles.join("; "))
    }

    #[must_use]
    pub fn take_loss(&self) -> Option<String> {
        self.inner.lock().ok()?.loss.take()
    }

    #[must_use]
    pub fn is_degraded(&self) -> bool {
        self.is_enabled && self.degraded.load(Ordering::Acquire)
    }

    pub fn record(&self, audit_entry: &Entry) -> Result<()> {
        self.write(audit_entry)
            .inspect_err(|error| self.note_failure(error, audit_entry.is_change))
    }

    pub fn admit(&self, is_read_only: bool) -> Result<()> {
        if !self.is_degraded() {
            return Ok(());
        }
        let recovered = self.with_log(|sink, open| sink.close_gap(open));
        match recovered {
            Ok(()) => Ok(()),
            Err(error) => {
                self.remember(&error);
                if self.on_failure.refuses(is_read_only) {
                    Err(Error::AuditDegraded {
                        policy: self.on_failure.as_str().to_owned(),
                        detail: reason_of(&error),
                    })
                } else {
                    Ok(())
                }
            }
        }
    }

    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn warning(&self) -> Option<String> {
        let dropped = self.dropped();
        if dropped == 0 && !self.is_degraded() {
            return None;
        }
        let last = self
            .last_failure
            .lock()
            .ok()
            .and_then(|held| held.clone())
            .unwrap_or_else(|| "the reason was not kept".to_owned());
        let entry_noun = if dropped == 1 { "entry" } else { "entries" };
        let state = if self.is_degraded() {
            format!(
                "it is still failing, and audit_on_failure = {} applies",
                self.on_failure
            )
        } else {
            "writing has resumed".to_owned()
        };
        Some(format!(
            "the audit log is degraded: {dropped} {entry_noun} could not be written since this server started; {state}; the last failure was: {last}"
        ))
    }

    fn remember(&self, error: &Error) {
        if let Ok(mut held) = self.last_failure.lock() {
            *held = Some(reason_of(error));
        }
    }

    pub fn expect_missing(&self, lines: u64, changes: u64) {
        if !self.is_enabled || lines == 0 {
            return;
        }
        self.unreported.fetch_add(lines, Ordering::AcqRel);
        self.unreported_changes.fetch_add(changes, Ordering::AcqRel);
        self.degraded.store(true, Ordering::Release);
    }

    fn note_failure(&self, error: &Error, is_change: bool) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        self.unreported.fetch_add(1, Ordering::AcqRel);
        self.unreported_changes
            .fetch_add(u64::from(is_change), Ordering::AcqRel);
        self.degraded.store(true, Ordering::Release);
        self.remember(error);
    }

    fn lock(&self) -> Result<MutexGuard<'_, LogState>> {
        self.inner.lock().map_err(|_| Error::AuditUnwritable {
            path: self.base.clone(),
            source: std::io::Error::other("the audit lock is poisoned"),
        })
    }

    fn with_log(&self, work: impl FnOnce(&Self, &mut OpenLog) -> Result<()>) -> Result<()> {
        if !self.is_enabled {
            return Ok(());
        }
        let mut state = self.lock()?;
        self.make_ready(&mut state)?;
        self.record_pruned(&mut state);
        match state.open.as_mut() {
            Some(open) => work(self, open),
            None => Ok(()),
        }
    }

    fn write(&self, audit_entry: &Entry) -> Result<()> {
        self.with_log(|sink, open| {
            sink.close_gap(open)?;
            let line = Line {
                format_version: FORMAT_VERSION,
                timestamp: now_rfc3339(),
                entry: audit_entry,
                previous: &open.previous,
            };
            let text = serde_json::to_string(&line).map_err(|error| Error::AuditUnwritable {
                path: open.path.clone(),
                source: std::io::Error::other(error.to_string()),
            })?;
            write_line(open, &text)?;
            open.first_line_at.get_or_insert_with(unix_now);
            Ok(())
        })
    }

    fn close_gap(&self, open: &mut OpenLog) -> Result<()> {
        if !self.degraded.load(Ordering::Acquire) {
            return Ok(());
        }
        let dropped = self.unreported.load(Ordering::Acquire);
        if dropped == 0 {
            self.degraded.store(false, Ordering::Release);
            return Ok(());
        }
        let dropped_changes = self.unreported_changes.load(Ordering::Acquire);
        let mut marker = Marker::new(GAP, &open.previous);
        marker.dropped = Some(dropped);
        marker.dropped_changes = Some(dropped_changes);
        let text = marker_text(&marker, &open.path)?;
        write_line(open, &text)?;
        self.unreported.fetch_sub(dropped, Ordering::AcqRel);
        self.unreported_changes
            .fetch_sub(dropped_changes, Ordering::AcqRel);
        self.degraded.store(false, Ordering::Release);
        tracing::warn!(
            dropped,
            dropped_changes,
            "the audit log is writable again; a gap marker records the lost entries"
        );
        Ok(())
    }

    fn keep_current(&self, state: &mut LogState) -> Result<()> {
        let Some(open) = state.open.as_mut() else {
            return Ok(());
        };
        if open.rotated_to.is_none() && !open.still_at(&self.base) {
            let fresh = open_file(
                &self.base,
                Start::Resumed {
                    on_failure: self.on_failure,
                },
                &open.previous,
            )?;
            state.loss = Some(format!(
                "the audit file {} was removed or moved while the server wrote to it",
                file_name_of(&open.path)
            ));
            *open = fresh;
        } else if open.is_cut_short() {
            let file = open
                .file
                .try_clone()
                .map_err(|source| Error::AuditUnwritable {
                    path: open.path.clone(),
                    source,
                })?;
            let mut fresh = begin(
                file,
                &open.path,
                Start::CutShort {
                    on_failure: self.on_failure,
                },
                &open.previous,
            )?;
            state.loss = Some(format!(
                "the audit file {} was emptied or cut short while the server wrote to it",
                file_name_of(&open.path)
            ));
            fresh.rotated_to = open.rotated_to.take();
            *open = fresh;
        }
        let is_too_large = self.max_bytes > 0 && open.written >= self.max_bytes;
        let is_too_old = self.keep_days > 0 && open.is_a_day_old(unix_now());
        if is_too_large || is_too_old {
            if open.rotated_to.is_none() {
                match rotate(open) {
                    Ok(rotated) => open.rotated_to = Some(rotated),
                    Err(error) => {
                        state.rotation_trouble = Some(format!(
                            "the open file cannot be closed, so it still grows: {}",
                            reason_of(&error)
                        ));
                        return Ok(());
                    }
                }
            }
            let rotated_from = open.rotated_to.clone().unwrap_or_default();
            match open_file(
                &self.base,
                Start::Rotated {
                    on_failure: self.on_failure,
                    from: &rotated_from,
                },
                &open.previous,
            ) {
                Ok(fresh) => {
                    *open = fresh;
                    state.rotation_trouble = None;
                    self.prune(state);
                }
                Err(error) => {
                    state.rotation_trouble = Some(format!(
                        "no new file could be opened, so the closed one still grows: {}",
                        reason_of(&error)
                    ));
                }
            }
        }
        Ok(())
    }

    fn prune(&self, state: &mut LogState) {
        if self.keep_days == 0 && self.keep_file_count == 0 {
            return;
        }
        let parent = self
            .base
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let active_paths: Vec<String> = std::iter::once(self.base.as_path())
            .chain(state.open.as_ref().map(|open| open.path.as_path()))
            .filter_map(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        state.prune_trouble = None;
        let directory_entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                state.prune_trouble = Some(format!("the folder cannot be listed: {error}"));
                return;
            }
        };
        let mut closed_files: Vec<(SystemTime, String)> = directory_entries
            .filter_map(std::result::Result::ok)
            .filter_map(|directory_entry| {
                let name = directory_entry.file_name().to_str()?.to_owned();
                if active_paths.contains(&name) || !self.family.owns(&name) {
                    return None;
                }
                let metadata = directory_entry.metadata().ok()?;
                metadata
                    .file_type()
                    .is_file()
                    .then(|| metadata.modified().ok())
                    .flatten()
                    .map(|modified| (modified, name))
            })
            .collect();
        closed_files.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| rotation_order(&left.1).cmp(&rotation_order(&right.1)))
        });
        let cutoff = (self.keep_days > 0)
            .then(|| {
                SystemTime::now().checked_sub(Duration::from_secs(
                    u64::from(self.keep_days).saturating_mul(SECONDS_PER_DAY),
                ))
            })
            .flatten();
        let over_count = if self.keep_file_count > 0 {
            closed_files
                .len()
                .saturating_sub(self.keep_file_count as usize)
        } else {
            0
        };
        for (position, (modified, name)) in closed_files.iter().enumerate() {
            let expired = cutoff.is_some_and(|cutoff| *modified < cutoff);
            if !expired && position >= over_count {
                continue;
            }
            match remove_closed(&parent.join(name)) {
                Ok(Some(last_hash)) => state.unrecorded_pruned.push(PrunedFile {
                    name: name.clone(),
                    last_hash,
                }),
                Ok(None) => {}
                Err(error) => {
                    state.prune_trouble =
                        Some(format!("the old file {name} cannot be removed: {error}"));
                }
            }
        }
        self.remove_stray_heads(parent);
    }

    fn remove_stray_heads(&self, directory: &Path) {
        for directory_entry in fs::read_dir(directory)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
        {
            let name = directory_entry.file_name().to_string_lossy().into_owned();
            let log_name = name
                .strip_prefix('.')
                .and_then(|rest| rest.strip_suffix(HEAD_SUFFIX));
            if let Some(log_name) = log_name
                && self.family.owns(log_name)
                && !directory.join(log_name).exists()
                && let Err(error) = fs::remove_file(directory_entry.path())
            {
                tracing::debug!(%error, file = %name, "the checkpoint of a removed audit file is still there");
            }
        }
    }

    fn record_pruned(&self, state: &mut LogState) {
        let Some(open) = state.open.as_mut() else {
            return;
        };
        if state.unrecorded_pruned.is_empty() {
            return;
        }
        let mut marker = Marker::new(PRUNED, &open.previous);
        marker.pruned_files = &state.unrecorded_pruned;
        let written = marker_text(&marker, &open.path).and_then(|text| write_line(open, &text));
        match written {
            Ok(()) => state.unrecorded_pruned.clear(),
            Err(error) => {
                tracing::warn!(%error, "the pruned audit files are recorded in the chain once it can be written");
            }
        }
    }

    pub fn flush(&self) -> Result<()> {
        if let Ok(mut state) = self.inner.lock()
            && let Some(open) = state.open.as_mut()
        {
            open.file
                .flush()
                .and_then(|()| open.file.sync_data())
                .map_err(|source| Error::AuditUnwritable {
                    path: open.path.clone(),
                    source,
                })?;
        }
        Ok(())
    }
}

#[must_use]
pub fn reason_of(error: &Error) -> String {
    match error {
        Error::AuditUnwritable { source, .. } => source.to_string(),
        other => other.to_string(),
    }
}

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn rotation_order(name: &str) -> Vec<u64> {
    name.rsplit(".jsonl")
        .next()
        .unwrap_or_default()
        .split('.')
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

fn remove_closed(path: &Path) -> std::io::Result<Option<String>> {
    let mut file = File::open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    let last_hash = last_line_hash(&mut file)?;
    drop(file);
    fs::remove_file(path)?;
    let _ = fs::remove_file(head_path(path));
    Ok(Some(last_hash))
}

fn last_line_hash(file: &mut File) -> std::io::Result<String> {
    let length = file.metadata()?.len();
    if length == 0 {
        return Ok(String::new());
    }
    let tail = last_two_lines(file, length)?;
    let last_line = tail
        .strip_suffix(b"\n")
        .unwrap_or(tail.as_slice())
        .rsplit(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    Ok(sha256_hex(last_line))
}

fn last_two_lines(file: &mut File, length: u64) -> std::io::Result<Vec<u8>> {
    let mut window = TAIL_SCAN_BYTES;
    loop {
        let start = length.saturating_sub(window);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        let line_ends = tail.iter().filter(|byte| **byte == b'\n').count();
        if start == 0 || line_ends > 2 {
            return Ok(tail);
        }
        window = window.saturating_mul(2);
    }
}

#[derive(Debug, Clone, Copy)]
enum Start<'a> {
    Fresh {
        on_failure: AuditFailure,
    },
    Resumed {
        on_failure: AuditFailure,
    },
    Rotated {
        on_failure: AuditFailure,
        from: &'a str,
    },
    CutShort {
        on_failure: AuditFailure,
    },
}

fn marker_text(marker: &Marker<'_>, path: &Path) -> Result<String> {
    serde_json::to_string(marker).map_err(|error| Error::AuditUnwritable {
        path: path.to_path_buf(),
        source: std::io::Error::other(error.to_string()),
    })
}

fn open_file(path: &Path, start: Start<'_>, carried: &str) -> Result<OpenLog> {
    let unwritable = |source: std::io::Error| Error::AuditUnwritable {
        path: path.to_path_buf(),
        source,
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        crate::config::profile::create_private_directory(parent).map_err(unwritable)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_FILE_MODE);
    }
    let file = options.open(path).map_err(unwritable)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => unwritable(std::io::Error::other(
            "another process holds this audit file; give each server its own audit_path",
        )),
        std::fs::TryLockError::Error(source) => unwritable(source),
    })?;
    begin(file, path, start, carried)
}

fn begin(mut file: File, path: &Path, start: Start<'_>, carried: &str) -> Result<OpenLog> {
    let unwritable = |source: std::io::Error| Error::AuditUnwritable {
        path: path.to_path_buf(),
        source,
    };
    let Tail {
        written,
        last_hash,
        cut_off,
    } = recover_tail(&mut file).map_err(unwritable)?;
    let first_line_at = first_line_time(&mut file, written).map_err(unwritable)?;
    let is_new_file = written == 0;
    let is_cut_short = matches!(start, Start::CutShort { .. });
    let previous_hash = if is_new_file || is_cut_short {
        carried.to_owned()
    } else {
        last_hash
    };
    let mut open = OpenLog {
        file,
        path: path.to_path_buf(),
        written,
        previous: previous_hash,
        rotated_to: None,
        first_line_at,
        head_trouble: None,
    };
    let mut marker = Marker::new(CHAIN_START, &open.previous);
    marker.cut_off = cut_off.as_deref();
    match start {
        Start::Fresh { on_failure } => marker.on_failure = Some(on_failure.as_str()),
        Start::Resumed { on_failure } => {
            marker.on_failure = Some(on_failure.as_str());
            marker.resumed = is_new_file && !carried.is_empty();
        }
        Start::Rotated { on_failure, from } => {
            marker.on_failure = Some(on_failure.as_str());
            marker.rotated_from = Some(from);
        }
        Start::CutShort { on_failure } => {
            marker.on_failure = Some(on_failure.as_str());
            marker.resumed = true;
        }
    }
    if !is_new_file && !is_cut_short {
        marker.rotated_from = None;
        marker.resumed = false;
    }
    let text = marker_text(&marker, path)?;
    write_line(&mut open, &text)?;
    Ok(open)
}

fn first_line_time(file: &mut File, written: u64) -> std::io::Result<Option<i64>> {
    if written == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut start = Vec::new();
    Read::by_ref(file)
        .take(TAIL_SCAN_BYTES)
        .read_to_end(&mut start)?;
    let mut oldest_marker = None;
    for line in start.split(|byte| *byte == b'\n') {
        let Ok(line) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        let written_at = line
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .and_then(|text| {
                time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .map(time::OffsetDateTime::unix_timestamp);
        if line.get("marker").is_none() {
            return Ok(written_at);
        }
        oldest_marker = oldest_marker.or(written_at);
    }
    Ok(oldest_marker.filter(|_| written > TAIL_SCAN_BYTES))
}

#[derive(Debug, Default)]
struct Tail {
    written: u64,
    last_hash: String,
    cut_off: Option<String>,
}

fn recover_tail(file: &mut File) -> std::io::Result<Tail> {
    let mut written = file.metadata()?.len();
    if written == 0 {
        return Ok(Tail::default());
    }
    let tail = last_two_lines(file, written)?;
    if tail.last() != Some(&b'\n') {
        file.write_all(b"\n")?;
        written += 1;
    }
    let mut lines = tail
        .strip_suffix(b"\n")
        .unwrap_or(tail.as_slice())
        .rsplit(|byte| *byte == b'\n');
    let last_line = lines.next().unwrap_or_default();
    if serde_json::from_slice::<serde_json::Value>(last_line).is_ok() {
        return Ok(Tail {
            written,
            last_hash: sha256_hex(last_line),
            cut_off: None,
        });
    }
    Ok(Tail {
        written,
        last_hash: lines.next().map(sha256_hex).unwrap_or_default(),
        cut_off: Some(sha256_hex(last_line)),
    })
}

fn head_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}{HEAD_SUFFIX}"))
}

fn write_head(open: &OpenLog) -> std::io::Result<()> {
    let path = head_path(&open.path);
    let temporary = path.with_extension("head.tmp");
    let body = format!("{{\"v\":1,\"last\":\"{}\"}}", open.previous);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_FILE_MODE);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(body.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, &path)
}

fn write_line(open: &mut OpenLog, text: &str) -> Result<()> {
    let mut bytes = Vec::with_capacity(text.len() + 1);
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(b'\n');
    if let Err(source) = open.file.write_all(&bytes).and_then(|()| open.file.flush()) {
        let is_longer = open
            .file
            .metadata()
            .is_ok_and(|metadata| metadata.len() > open.written);
        if is_longer && let Err(error) = open.file.set_len(open.written) {
            tracing::warn!(%error, "a partly written audit line could not be cut back");
        }
        return Err(Error::AuditUnwritable {
            path: open.path.clone(),
            source,
        });
    }
    open.written += bytes.len() as u64;
    open.previous = sha256_hex(text.as_bytes());
    open.head_trouble = write_head(open).err().map(|error| {
        format!("the checkpoint beside the log cannot be written, so a cut of the lines after the last checkpoint would not be noticed: {error}")
    });
    Ok(())
}

fn rotate(open: &mut OpenLog) -> Result<String> {
    let stamp = time::OffsetDateTime::now_utc().unix_timestamp();
    let file_name = open
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("audit.jsonl")
        .to_owned();
    let mut rotated_name = format!("{file_name}.{stamp}");
    let mut counter = 1u32;
    while open.path.with_file_name(&rotated_name).exists() {
        rotated_name = format!("{file_name}.{stamp}.{counter}");
        counter += 1;
    }
    let rotated = open.path.with_file_name(&rotated_name);
    fs::rename(&open.path, &rotated).map_err(|source| Error::AuditUnwritable {
        path: open.path.clone(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) =
            fs::set_permissions(&rotated, fs::Permissions::from_mode(READONLY_FILE_MODE))
        {
            tracing::warn!(%error, file = %rotated_name, "a rotated audit file could not be made read-only");
        }
    }
    open.path = rotated;
    Ok(rotated_name)
}

fn recorded_head(path: &Path) -> Option<String> {
    let body = std::fs::read_to_string(head_path(path)).ok()?;
    let recorded: serde_json::Value = serde_json::from_str(&body).ok()?;
    recorded
        .get("last")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[must_use]
pub fn short_statement(normalized: &str) -> Option<String> {
    (normalized.len() <= SHORT_STATEMENT_CAP).then(|| normalized.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Origin, Resolved};

    fn audit_entry(tool: &str) -> Entry {
        Entry {
            request_id: "r1".to_owned(),
            call_id: Some(7),
            tool: tool.to_owned(),
            operation: None,
            mode: Mode::ReadOnly,
            transport: Transport::Stdio,
            principal: "local".to_owned(),
            principal_kind: PrincipalKind::Local,
            database: "app".to_owned(),
            schema: "public".to_owned(),
            statement_class: Some("read".to_owned()),
            statement_hash: Some("abc".to_owned()),
            statement: Some("SELECT $1".to_owned()),
            relations: vec!["public.notes".to_owned()],
            decision: Decision::Allowed,
            rule: None,
            handle_id: None,
            cursor_id: None,
            duration_ms: 3,
            row_count: Some(1),
            rows_affected: None,
            truncated: false,
            outcome: None,
            superuser: false,
            is_change: false,
        }
    }

    fn settings(directory: &Path, max_bytes: u64) -> AuditSettings {
        AuditSettings {
            enabled: Resolved::preset(true),
            path: Some(Resolved::new(directory.join("audit.jsonl"), Origin::Flag)),
            max_bytes: Resolved::preset(max_bytes),
            keep_file_count: Resolved::preset(0),
            keep_days: Resolved::preset(0),
            on_failure: Resolved::preset(AuditFailure::RefuseWrites),
        }
    }

    fn settings_for_one_writer(directory: &Path, keep_days: u32) -> AuditSettings {
        AuditSettings {
            path: None,
            keep_days: Resolved::preset(keep_days),
            ..settings(directory, 0)
        }
    }

    fn age(path: &Path, days: u64) {
        let file = File::open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(days * SECONDS_PER_DAY))
            .unwrap();
    }

    fn lines(path: &Path) -> Vec<serde_json::Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn entries(path: &Path) -> usize {
        verify_chain(path).unwrap().entry_count
    }

    fn broken(path: &Path) -> String {
        verify_chain(path).unwrap_err().to_string()
    }

    #[cfg(unix)]
    fn break_directory(nested: &Path) {
        fs::remove_dir_all(nested).unwrap();
        fs::write(nested, "").unwrap();
    }

    #[cfg(unix)]
    fn repair_directory(nested: &Path) {
        fs::remove_file(nested).unwrap();
    }

    #[test]
    fn the_chain_links_across_restarts_and_a_spliced_marker_is_caught() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.jsonl");
        {
            let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
            sink.record(&audit_entry("pg_run_query")).unwrap();
        }
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        drop(sink);
        assert_eq!(entries(&path), 2);
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let second_marker: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(second_marker["prev"], sha256_hex(lines[1].as_bytes()));
        let spliced = format!(
            "{}\n{}\n{{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}}\n{}\n",
            lines[0], lines[1], lines[3]
        );
        fs::write(&path, spliced).unwrap();
        assert!(broken(&path).contains("line 3"));
    }

    #[test]
    fn a_cut_tail_is_caught_by_the_recorded_head() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.jsonl");
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        sink.record(&audit_entry("pg_run_query")).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        drop(sink);
        assert_eq!(entries(&path), 2);
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let cut = format!("{}\n{}\n", lines[0], lines[1]);
        fs::write(&path, cut).unwrap();
        let error = broken(&path);
        assert!(error.contains("removed from the end"), "{error}");
    }

    #[test]
    fn a_torn_last_line_is_terminated_before_the_next_marker() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.jsonl");
        {
            let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
            sink.record(&audit_entry("pg_run_query")).unwrap();
        }
        let mut torn = fs::read_to_string(&path).unwrap();
        torn.push_str("{\"v\":1,\"tool\":\"cut");
        fs::write(&path, torn).unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        drop(sink);
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[2].ends_with("cut"));
        assert!(lines[3].contains("chain-start"));
        let marker: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(marker["cut_off"], sha256_hex(lines[2].as_bytes()));
        assert_eq!(marker["prev"], sha256_hex(lines[1].as_bytes()));
        let verified = verify_chain(&path).unwrap();
        assert_eq!((verified.entry_count, verified.cut_off_count), (2, 1));
        fs::write(&path, text.replace(":\"cut", ":\"CUT")).unwrap();
        assert!(broken(&path).contains("line 3"), "{}", broken(&path));
    }

    #[test]
    fn a_long_line_before_a_cut_one_is_still_linked() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.jsonl");
        let long = Entry {
            relations: vec!["x".repeat(200_000)],
            ..audit_entry("pg_run_query")
        };
        {
            let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
            sink.record(&long).unwrap();
        }
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"v\":1,").unwrap();
        drop(file);
        drop(Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap());
        let verified = verify_chain(&path).unwrap();
        assert_eq!((verified.entry_count, verified.cut_off_count), (1, 1));
    }

    #[test]
    fn a_second_writer_on_the_same_file_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let first = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        let second =
            Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap_err();
        assert_eq!(second.id().as_str(), "audit.unwritable");
        drop(first);
        Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
    }

    #[test]
    fn rotated_files_are_pruned_to_the_keep_count() {
        let directory = tempfile::tempdir().unwrap();
        let mut settings = settings(directory.path(), 300);
        settings.keep_file_count = Resolved::preset(1);
        let sink = Sink::open(&settings, directory.path(), None).unwrap();
        for _ in 0..12 {
            sink.record(&audit_entry("pg_run_query")).unwrap();
        }
        let rotated = fs::read_dir(directory.path())
            .unwrap()
            .filter(|directory_entry| {
                directory_entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("audit.jsonl.")
            })
            .count();
        assert_eq!(rotated, 1);
    }

    #[test]
    fn every_line_chains_to_the_previous_one_and_verifies() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        sink.record(&audit_entry("pg_run_query")).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        let path = sink.path().unwrap().to_path_buf();
        assert_eq!(entries(&path), 2);
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("chain-start"));
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["v"], 1);
        let keys: Vec<&str> = second
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for expected in [
            "v",
            "request_id",
            "timestamp",
            "tool",
            "mode",
            "transport",
            "principal",
            "principal_kind",
            "database",
            "schema",
            "decision",
            "duration_ms",
            "truncated",
            "superuser",
            "prev",
        ] {
            assert!(keys.contains(&expected), "{expected} missing from {keys:?}");
        }
        assert_eq!(second["tool"], "pg_run_query");
        assert_eq!(second["decision"], "allowed");
        assert_eq!(second["principal_kind"], "local");
        assert_eq!(second["prev"], sha256_hex(lines[0].as_bytes()));
        let mut tampered = text.clone();
        tampered = tampered.replace("pg_run_query", "pg_run_write");
        fs::write(&path, tampered).unwrap();
        assert!(broken(&path).contains("line 3"));
    }

    #[test]
    fn rotation_moves_the_full_file_aside_and_starts_a_new_chain() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 300), directory.path(), None).unwrap();
        for _ in 0..4 {
            sink.record(&audit_entry("pg_run_query")).unwrap();
        }
        let files: Vec<String> = fs::read_dir(directory.path())
            .unwrap()
            .map(|directory_entry| {
                directory_entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(files.len() >= 2, "{files:?}");
        assert!(files.iter().any(|name| name.starts_with("audit.jsonl.")));
        assert!(verify_chain(sink.path().unwrap()).is_ok());
        let current = fs::read_to_string(sink.path().unwrap()).unwrap();
        assert!(current.lines().next().unwrap().contains("rotated_from"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_its_directory_belong_to_the_owner_only() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("data");
        let sink = Sink::open(&settings(&nested, 0), &nested, None).unwrap();
        sink.record(&audit_entry("x")).unwrap();
        assert_eq!(
            fs::metadata(sink.path().unwrap()).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::metadata(&nested).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_disabled_sink_writes_nothing_and_reports_no_path() {
        let sink = Sink::disabled();
        assert!(!sink.is_enabled());
        assert!(sink.path().is_none());
        sink.record(&audit_entry("x")).unwrap();
        assert_eq!(sink.dropped(), 0);
        assert!(sink.warning().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_that_cannot_be_written_is_counted_and_surfaced_as_a_warning() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("data");
        let sink = Sink::open(&settings(&nested, 1), &nested, None).unwrap();
        sink.record(&audit_entry("pg_run_query")).unwrap();
        assert_eq!(sink.dropped(), 0);
        assert!(sink.warning().is_none());
        break_directory(&nested);
        for expected in 1..=2 {
            let error = sink.record(&audit_entry("pg_run_query")).unwrap_err();
            assert_eq!(error.id().as_str(), "audit.unwritable");
            assert_eq!(sink.dropped(), expected);
        }
        let warning = sink.warning().unwrap();
        assert!(warning.contains("2 entries"), "{warning}");
        assert!(warning.contains("the audit log is degraded"), "{warning}");
    }

    #[test]
    fn the_default_file_name_carries_the_profile_and_the_writer() {
        assert_eq!(
            default_file_name(Some("staging"), 42),
            "audit-staging-42.jsonl"
        );
        let unsafe_name = default_file_name(Some("../x y"), 42);
        assert!(unsafe_name.starts_with("audit-___x_y~"), "{unsafe_name}");
        assert!(unsafe_name.ends_with("-42.jsonl"), "{unsafe_name}");
        assert_ne!(unsafe_name, default_file_name(Some("__.x_y"), 42));
        assert_ne!(
            default_file_name(Some("a b"), 1),
            default_file_name(Some("a_b"), 1)
        );
        assert_eq!(default_file_name(None, 7), "audit-default-7.jsonl");
        assert_eq!(default_file_name(Some(""), 7), "audit-default-7.jsonl");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_log_refuses_writes_until_it_recovers_and_a_gap_marker_counts_the_loss() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("data");
        let sink = Sink::open(&settings(&nested, 0), &nested, None).unwrap();
        sink.admit(false).unwrap();
        break_directory(&nested);
        sink.record(&audit_entry("pg_run_query")).unwrap_err();
        let change = Entry {
            is_change: true,
            ..audit_entry("pg_run_write")
        };
        sink.record(&change).unwrap_err();
        assert!(sink.is_degraded());
        let refused = sink.admit(false).unwrap_err();
        assert_eq!(refused.id().as_str(), "audit.degraded");
        assert!(refused.to_string().contains("refuse-writes"), "{refused}");
        sink.admit(true).unwrap();
        assert!(sink.warning().unwrap().contains("still failing"));
        repair_directory(&nested);
        sink.admit(false).unwrap();
        assert!(!sink.is_degraded());
        assert!(sink.warning().unwrap().contains("writing has resumed"));
        sink.record(&audit_entry("pg_run_write")).unwrap();
        let path = nested.join("audit.jsonl");
        let written = lines(&path);
        let gap_line = written.iter().find(|line| line["marker"] == "gap").unwrap();
        assert_eq!(gap_line["dropped"], 2);
        assert_eq!(gap_line["dropped_changes"], 1);
        assert_eq!(written.first().unwrap()["resumed"], true);
        assert_eq!(entries(&path), 1);
    }

    #[cfg(unix)]
    #[test]
    fn refuse_all_blocks_reads_and_continue_blocks_nothing() {
        for (policy, read_refused, write_refused) in [
            (AuditFailure::RefuseAll, true, true),
            (AuditFailure::Continue, false, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let nested = directory.path().join("data");
            let mut chosen = settings(&nested, 0);
            chosen.on_failure = Resolved::preset(policy);
            let sink = Sink::open(&chosen, &nested, None).unwrap();
            break_directory(&nested);
            sink.record(&audit_entry("pg_run_query")).unwrap_err();
            assert_eq!(sink.admit(true).is_err(), read_refused, "{policy}");
            assert_eq!(sink.admit(false).is_err(), write_refused, "{policy}");
        }
    }

    #[test]
    fn the_first_line_must_open_the_chain_so_a_cut_head_is_caught() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        sink.record(&audit_entry("pg_run_query")).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        let path = sink.path().unwrap().to_path_buf();
        drop(sink);
        let text = fs::read_to_string(&path).unwrap();
        let cut: String = text
            .lines()
            .skip(1)
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, cut).unwrap();
        assert!(broken(&path).contains("line 1:"));
        let later_marker: String = text
            .lines()
            .skip(1)
            .take(1)
            .map(|line| line.replace("\"tool\"", "\"marker\":\"chain-start\",\"tool\""))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, later_marker).unwrap();
        assert!(broken(&path).contains("line 1"));
    }

    #[test]
    fn a_newer_format_or_a_missing_version_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.jsonl");
        fs::write(
            &path,
            "{\"v\":9,\"marker\":\"chain-start\",\"prev\":\"\"}\n",
        )
        .unwrap();
        assert!(broken(&path).contains("is format 9"));
        fs::write(&path, "{\"marker\":\"chain-start\",\"prev\":\"\"}\n").unwrap();
        assert!(broken(&path).contains("`v` is missing"));
        fs::write(&path, "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}").unwrap();
        assert!(broken(&path).contains("no newline"));
    }

    #[test]
    fn a_rotated_file_links_to_the_file_before_it() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 300), directory.path(), None).unwrap();
        for _ in 0..3 {
            sink.record(&audit_entry("pg_run_query")).unwrap();
        }
        let current = sink.path().unwrap().to_path_buf();
        let first = lines(&current).into_iter().next().unwrap();
        let rotated_name = first["rotated_from"].as_str().unwrap().to_owned();
        let rotated = directory.path().join(&rotated_name);
        let rotated_text = fs::read_to_string(&rotated).unwrap();
        let last = rotated_text.lines().last().unwrap();
        assert_eq!(first["prev"], sha256_hex(last.as_bytes()));
        assert!(verify_chain(&rotated).is_ok());
        assert!(verify_chain(&current).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&rotated).unwrap().mode() & 0o777, 0o400);
        }
    }

    #[test]
    fn old_files_of_this_profile_are_pruned_and_recorded_but_live_and_foreign_files_stay() {
        let directory = tempfile::tempdir().unwrap();
        let previous = directory.path().join("audit-staging-11.jsonl");
        let old_rotated = directory.path().join("audit-staging-11.jsonl.1700000000");
        let recent = directory.path().join("audit-staging-12.jsonl");
        let live = directory.path().join("audit-staging-13.jsonl");
        let foreign = directory.path().join("audit-staging-x-14.jsonl");
        let unrelated = directory.path().join("audit-staging-15.jsonl.bak");
        for path in [
            &previous,
            &old_rotated,
            &recent,
            &live,
            &foreign,
            &unrelated,
        ] {
            fs::write(path, "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n").unwrap();
            age(path, 400);
        }
        age(&recent, 3);
        let holder = OpenOptions::new().append(true).open(&live).unwrap();
        holder.try_lock().unwrap();
        let sink = Sink::open(
            &settings_for_one_writer(directory.path(), 366),
            directory.path(),
            Some("staging"),
        )
        .unwrap();
        assert!(!previous.exists());
        assert!(!old_rotated.exists());
        for kept in [&recent, &live, &foreign, &unrelated] {
            assert!(kept.exists(), "{}", kept.display());
        }
        let written = lines(sink.path().unwrap());
        let pruned = written
            .iter()
            .find(|line| line["marker"] == "pruned")
            .unwrap();
        let names: Vec<&str> = pruned["pruned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "audit-staging-11.jsonl",
                "audit-staging-11.jsonl.1700000000"
            ]
        );
        assert_eq!(
            pruned["pruned"][0]["last_hash"],
            sha256_hex(b"{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}")
        );
        assert!(verify_chain(sink.path().unwrap()).is_ok());
        drop(holder);
    }

    #[test]
    fn a_count_cap_keeps_only_the_newest_closed_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut chosen = settings_for_one_writer(directory.path(), 0);
        chosen.keep_file_count = Resolved::preset(1);
        for (process_id, days) in [(21, 30), (22, 20), (23, 10)] {
            let path = directory
                .path()
                .join(format!("audit-default-{process_id}.jsonl"));
            fs::write(
                &path,
                "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n",
            )
            .unwrap();
            age(&path, days);
        }
        let _sink = Sink::open(&chosen, directory.path(), None).unwrap();
        assert!(!directory.path().join("audit-default-21.jsonl").exists());
        assert!(!directory.path().join("audit-default-22.jsonl").exists());
        assert!(directory.path().join("audit-default-23.jsonl").exists());
    }

    #[test]
    fn the_default_file_cap_keeps_only_the_newest_closed_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut chosen = settings_for_one_writer(directory.path(), 0);
        let keep = crate::config::DEFAULT_AUDIT_KEEP_FILE_COUNT;
        assert!(keep > 0);
        chosen.keep_file_count = Resolved::preset(keep);
        let total = keep.saturating_add(3);
        for index in 0..total {
            let path = directory
                .path()
                .join(format!("audit-default-{}.jsonl", 1000 + index));
            fs::write(
                &path,
                "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n",
            )
            .unwrap();
            age(&path, u64::from(total.saturating_sub(index)));
        }
        let _sink = Sink::open(&chosen, directory.path(), None).unwrap();
        for index in 0..3 {
            let removed = directory
                .path()
                .join(format!("audit-default-{}.jsonl", 1000 + index));
            assert!(!removed.exists(), "{}", removed.display());
        }
        for index in 3..total {
            let kept = directory
                .path()
                .join(format!("audit-default-{}.jsonl", 1000 + index));
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    #[test]
    fn keep_days_zero_and_keep_files_zero_prune_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let previous = directory.path().join("audit-default-31.jsonl");
        fs::write(
            &previous,
            "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n",
        )
        .unwrap();
        age(&previous, 4000);
        let _sink = Sink::open(
            &settings_for_one_writer(directory.path(), 0),
            directory.path(),
            None,
        )
        .unwrap();
        assert!(previous.exists());
    }

    #[test]
    fn a_removed_log_file_is_replaced_and_the_chain_continues() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        sink.record(&audit_entry("pg_run_query")).unwrap();
        let path = sink.path().unwrap().to_path_buf();
        let before = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        let after = lines(&path);
        assert_eq!(after.first().unwrap()["resumed"], true);
        assert_eq!(
            after.first().unwrap()["prev"],
            sha256_hex(before.lines().last().unwrap().as_bytes())
        );
        assert_eq!(entries(&path), 1);
    }

    #[test]
    fn the_probe_checks_the_directory_without_leaving_an_audit_file() {
        let directory = tempfile::tempdir().unwrap();
        let chosen = settings(directory.path(), 0);
        let probed = Sink::probe(&chosen, directory.path(), None)
            .unwrap()
            .unwrap();
        assert!(!probed.exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        let held = Sink::open(&chosen, directory.path(), None).unwrap();
        let refused = Sink::probe(&chosen, directory.path(), None).unwrap_err();
        assert_eq!(refused.id().as_str(), "audit.unwritable");
        drop(held);
        Sink::probe(&chosen, directory.path(), None).unwrap();
    }

    #[test]
    fn the_chain_start_records_the_failure_policy() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        let first = lines(sink.path().unwrap()).into_iter().next().unwrap();
        assert_eq!(first["on_failure"], "refuse-writes");
        sink.record(&audit_entry("pg_run_query")).unwrap();
        let second = lines(sink.path().unwrap()).into_iter().nth(1).unwrap();
        assert_eq!(second["relations"][0], "public.notes");
        assert_eq!(second["call_id"], 7);
    }

    #[cfg(unix)]
    #[test]
    fn a_log_that_cannot_be_opened_stops_only_the_start_of_a_server_that_asked_for_it() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("data");
        fs::write(&nested, "").unwrap();
        let mut chosen = settings(&nested, 0);
        assert!(Sink::open(&chosen, &nested, None).is_err());
        chosen.on_failure = Resolved::preset(AuditFailure::Continue);
        let sink = Sink::open(&chosen, &nested, None).unwrap();
        assert!(sink.is_degraded());
        sink.admit(false).unwrap();
        sink.record(&audit_entry("pg_run_write")).unwrap_err();
        repair_directory(&nested);
        sink.record(&audit_entry("pg_run_write")).unwrap();
        let path = nested.join("audit.jsonl");
        assert!(lines(&path).iter().any(|line| line["dropped"] == 1));
        assert_eq!(entries(&path), 1);
    }

    fn write_day_old_log(path: &Path) {
        let yesterday = (time::OffsetDateTime::now_utc() - time::Duration::hours(25))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let start = format!(
            "{{\"v\":1,\"timestamp\":\"{yesterday}\",\"marker\":\"chain-start\",\"prev\":\"\"}}"
        );
        let entry = format!(
            "{{\"v\":1,\"timestamp\":\"{yesterday}\",\"tool\":\"pg_health\",\"prev\":\"{}\"}}",
            sha256_hex(start.as_bytes())
        );
        fs::write(path, format!("{start}\n{entry}\n")).unwrap();
    }

    #[test]
    fn a_file_whose_first_line_is_a_day_old_is_closed_also_without_a_call() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.jsonl");
        write_day_old_log(&path);
        let mut chosen = settings(directory.path(), 0);
        let rotated = || {
            fs::read_dir(directory.path())
                .unwrap()
                .filter_map(std::result::Result::ok)
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("audit.jsonl."))
                })
        };
        drop(Sink::open(&chosen, directory.path(), None).unwrap());
        assert!(
            rotated().is_none(),
            "without a limit in days nothing closes by age"
        );
        chosen.keep_days = Resolved::preset(7);
        let sink = Sink::open(&chosen, directory.path(), None).unwrap();
        let closed = rotated().unwrap();
        assert!(fs::read_to_string(&closed).unwrap().contains("pg_health"));
        assert!(verify_chain(&closed).is_ok());
        assert_eq!(lines(&path).len(), 1);
        sink.tend().unwrap();
        assert_eq!(lines(&path).len(), 1, "a file without a call stays open");
        age(&closed, 8);
        sink.tend().unwrap();
        assert!(!closed.exists(), "the old file goes while the server runs");
        assert_eq!(lines(&path)[1]["marker"], "pruned");
        assert_eq!(entries(&path), 0);
    }

    #[test]
    fn an_old_log_goes_with_its_checkpoint_also_while_nothing_can_be_written() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("audit-default-11.jsonl");
        fs::write(&old, "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n").unwrap();
        age(&old, 8);
        fs::write(head_path(&old), "{}").unwrap();
        let stray = head_path(&directory.path().join("audit-default-10.jsonl"));
        fs::write(&stray, "{}").unwrap();
        let mut chosen = settings_for_one_writer(directory.path(), 7);
        chosen.on_failure = Resolved::preset(AuditFailure::Continue);
        let own = directory
            .path()
            .join(default_file_name(None, std::process::id()));
        fs::create_dir(&own).unwrap();
        let sink = Sink::open(&chosen, directory.path(), None).unwrap();
        assert!(sink.is_degraded());
        for gone in [&old, &head_path(&old), &stray] {
            assert!(!gone.exists(), "{}", gone.display());
        }
        fs::remove_dir(&own).unwrap();
        sink.record(&audit_entry("pg_health")).unwrap();
        let pruned = lines(&own)
            .into_iter()
            .find(|line| line["marker"] == "pruned")
            .unwrap();
        assert_eq!(pruned["pruned"][0]["name"], "audit-default-11.jsonl");
        assert_eq!(entries(&own), 1);
    }

    #[test]
    fn only_a_short_normalized_statement_is_kept_in_the_clear() {
        assert!(short_statement("SELECT $1").is_some());
        assert!(short_statement(&"x".repeat(SHORT_STATEMENT_CAP + 1)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_removed_log_and_a_checkpoint_that_cannot_be_written_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        let log = directory.path().join("audit.jsonl");
        sink.record(&audit_entry("pg_health")).unwrap();
        assert_eq!(sink.upkeep_trouble(), None);
        assert_eq!(sink.take_loss(), None);
        fs::remove_file(&log).unwrap();
        fs::remove_file(head_path(&log)).unwrap();
        fs::create_dir(head_path(&log)).unwrap();
        sink.record(&audit_entry("pg_health")).unwrap();
        let loss = sink.take_loss().unwrap();
        assert!(loss.contains("audit.jsonl was removed or moved"), "{loss}");
        assert_eq!(sink.take_loss(), None);
        assert!(sink.upkeep_trouble().unwrap().contains("checkpoint"));
        fs::remove_dir(head_path(&log)).unwrap();
        sink.record(&audit_entry("pg_health")).unwrap();
        assert_eq!(sink.upkeep_trouble(), None);
    }
    #[test]
    fn a_log_that_is_emptied_in_place_is_a_loss_and_goes_on_without_a_hole() {
        let directory = tempfile::tempdir().unwrap();
        let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
        let log = directory.path().join("audit.jsonl");
        sink.record(&audit_entry("pg_health")).unwrap();
        let before = fs::read_to_string(&log).unwrap();
        let file = OpenOptions::new().write(true).open(&log).unwrap();
        file.set_len(0).unwrap();
        sink.record(&audit_entry("pg_describe")).unwrap();
        let loss = sink.take_loss().unwrap();
        assert!(loss.contains("audit.jsonl was emptied or cut short"));
        let after = lines(&log);
        assert_eq!(after[0]["resumed"], true);
        assert_eq!(
            after[0]["prev"],
            sha256_hex(before.lines().last().unwrap().as_bytes())
        );
        assert_eq!(after[1]["tool"], "pg_describe");
        assert_eq!(entries(&log), 1);
        sink.record(&audit_entry("pg_health")).unwrap();
        assert_eq!(sink.take_loss(), None, "one loss is told once");
        let second = Sink::open(&settings(directory.path(), 0), directory.path(), None);
        assert!(second.is_err(), "the server still holds its file");
    }

    #[test]
    fn a_log_that_is_cut_in_part_is_a_loss_and_does_not_verify_as_whole() {
        for rest in [0_usize, 9] {
            let directory = tempfile::tempdir().unwrap();
            let sink = Sink::open(&settings(directory.path(), 0), directory.path(), None).unwrap();
            let log = directory.path().join("audit.jsonl");
            sink.record(&audit_entry("pg_health")).unwrap();
            let first = fs::read_to_string(&log).unwrap().find('\n').unwrap() + 1;
            let file = OpenOptions::new().write(true).open(&log).unwrap();
            file.set_len((first + rest) as u64).unwrap();
            sink.tend().unwrap();
            assert!(sink.take_loss().unwrap().contains("cut short"));
            sink.record(&audit_entry("pg_describe")).unwrap();
            let text = fs::read(&log).unwrap();
            assert!(!text.contains(&0), "no hole of zero bytes");
            assert!(broken(&log).contains("in the middle"), "{}", broken(&log));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_closed_still_takes_its_lines() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("data");
        let sink = Sink::open(&settings(&nested, 300), &nested, None).unwrap();
        sink.record(&audit_entry("pg_health")).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o500)).unwrap();
        if fs::write(nested.join("probe"), "").is_ok() {
            return;
        }
        sink.record(&audit_entry("pg_describe")).unwrap();
        assert!(!sink.is_degraded());
        let trouble = sink.upkeep_trouble().unwrap();
        assert!(trouble.contains("cannot be closed"), "{trouble}");
        assert_eq!(entries(&nested.join("audit.jsonl")), 2);
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
        sink.record(&audit_entry("pg_health")).unwrap();
        assert_eq!(sink.upkeep_trouble(), None);
        assert_eq!(entries(&nested.join("audit.jsonl")), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_cause_of_a_failing_log_is_named_without_its_folder() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("data");
        let sink = Sink::open(&settings(&nested, 0), &nested, None).unwrap();
        break_directory(&nested);
        sink.record(&audit_entry("pg_run_write")).unwrap_err();
        let refused = sink.admit(false).unwrap_err();
        let folder = directory.path().to_str().unwrap();
        for text in [refused.remedy(), sink.warning().unwrap()] {
            assert!(!text.contains("the audit log at"), "{text}");
            assert!(!text.contains(folder), "{text}");
        }
    }
}
