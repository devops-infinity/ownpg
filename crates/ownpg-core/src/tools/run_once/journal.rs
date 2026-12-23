use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ring::hmac;
use serde::{Deserialize, Serialize};

use super::{Slot, TTL_SECONDS};
use crate::config::profile::{create_private_directory, write_private};
use crate::notices::{MovedAside, NoticeBoard, RUN_ONCE_DAMAGED, RUN_ONCE_FILE, move_aside};

const FOLDER: &str = "run-once";
const KEY_BYTES: usize = 32;
const LOCK_STEP: Duration = Duration::from_millis(5);
const CLAIM_LOCK_WAIT: Duration = Duration::from_secs(2);
const SETTLE_LOCK_WAIT: Duration = Duration::from_millis(500);
const SPARE_LINES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    Running,
    Answered,
    Unknown,
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JournalLine {
    pub(super) caller: String,
    pub(super) tool: String,
    pub(super) key: String,
    pub(super) fingerprint: String,
    pub(super) state: Stage,
    pub(super) recorded_at_seconds: u64,
}

impl JournalLine {
    fn slot(&self) -> Slot {
        (self.caller.clone(), self.tool.clone(), self.key.clone())
    }
}

#[derive(Debug)]
pub(super) struct Journal {
    folder: PathBuf,
    path: PathBuf,
    key_path: PathBuf,
    lock_path: PathBuf,
    key: OnceLock<hmac::Key>,
    notices: Arc<NoticeBoard>,
}

#[derive(Default)]
struct JournalContent {
    lines: BTreeMap<Slot, JournalLine>,
    line_count: usize,
    is_torn: bool,
    is_damaged: bool,
}

fn read_lines(bytes: &[u8], now: u64) -> JournalContent {
    let mut journal_content = JournalContent {
        is_torn: !bytes.is_empty() && !bytes.ends_with(b"\n"),
        ..JournalContent::default()
    };
    let mut pieces: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    let last = pieces.pop().unwrap_or_default();
    if let Ok(line) = serde_json::from_slice::<JournalLine>(last) {
        journal_content.lines.insert(line.slot(), line);
    }
    for piece in pieces {
        if piece.is_empty() {
            continue;
        }
        journal_content.line_count += 1;
        match serde_json::from_slice::<JournalLine>(piece) {
            Ok(line) if line.state == Stage::Released => {
                journal_content.lines.remove(&line.slot());
            }
            Ok(line) => {
                journal_content.lines.insert(line.slot(), line);
            }
            Err(_) => journal_content.is_damaged = true,
        }
    }
    journal_content
        .lines
        .retain(|_, line| now.saturating_sub(line.recorded_at_seconds) < TTL_SECONDS);
    journal_content
}

fn owner_only(options: &mut std::fs::OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = options;
}

impl Journal {
    pub(super) fn new(data_dir: &Path, target: &str, notices: Arc<NoticeBoard>) -> Self {
        let folder = data_dir.join(FOLDER);
        let named = |ending: &str| folder.join(format!("{target}.{ending}"));
        Self {
            path: named("jsonl"),
            key_path: named("key"),
            lock_path: named("lock"),
            folder,
            key: OnceLock::new(),
            notices,
        }
    }

    fn note_unwritten(&self, error: &std::io::Error) {
        self.notices.failing(
            RUN_ONCE_FILE
                .report(
                    "the run_once_key values cannot be kept on the disk, so a restart forgets them",
                )
                .because(&error.to_string()),
        );
    }

    fn note_written(&self) {
        self.notices.recovered(
            &RUN_ONCE_FILE,
            "the run_once_key values are kept on the disk again",
        );
    }

    fn lock(&self, wait: Duration) -> std::io::Result<std::fs::File> {
        create_private_directory(&self.folder)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        owner_only(&mut options);
        let file = options.open(&self.lock_path)?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() >= wait => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "another server holds the file",
                    ));
                }
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(LOCK_STEP),
            }
        }
    }

    fn move_aside(&self, now: u64) {
        let moved = move_aside(&self.path, now);
        if moved != MovedAside::Gone {
            self.notices.happened(RUN_ONCE_DAMAGED.report(&format!(
                "the file of the run_once_key values was damaged and {}; every line that could be read still counts",
                moved.describe(&self.path)
            )));
        }
    }

    fn signing_key(&self, now: u64) -> std::io::Result<&hmac::Key> {
        if let Some(key) = self.key.get() {
            return Ok(key);
        }
        let stored = match std::fs::read(&self.key_path) {
            Ok(bytes) => Some(bytes).filter(|bytes| bytes.len() == KEY_BYTES),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let bytes = match stored {
            Some(bytes) => bytes,
            None => {
                self.move_aside(now);
                let new_key_bytes: [u8; KEY_BYTES] = rand::random();
                write_private(&self.key_path, &new_key_bytes).map_err(std::io::Error::other)?;
                new_key_bytes.to_vec()
            }
        };
        Ok(self
            .key
            .get_or_init(|| hmac::Key::new(hmac::HMAC_SHA256, &bytes)))
    }

    fn signed(&self, canonical: &str, now: u64) -> std::io::Result<String> {
        let tag = hmac::sign(self.signing_key(now)?, canonical.as_bytes());
        Ok(tag
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }

    fn append(&self, line: &JournalLine, should_sync: bool) -> std::io::Result<()> {
        let mut text = serde_json::to_vec(line)?;
        text.push(b'\n');
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        owner_only(&mut options);
        let mut file = options.open(&self.path)?;
        file.write_all(&text)?;
        if should_sync {
            file.sync_data()?;
        }
        Ok(())
    }

    fn rewrite(&self, lines: &BTreeMap<Slot, JournalLine>) -> std::io::Result<()> {
        let mut journal_bytes = Vec::new();
        for line in lines.values() {
            serde_json::to_writer(&mut journal_bytes, line)?;
            journal_bytes.push(b'\n');
        }
        write_private(&self.path, &journal_bytes).map_err(std::io::Error::other)
    }

    fn try_claim(
        &self,
        slot: &Slot,
        canonical: &str,
        now: u64,
    ) -> std::io::Result<Option<(JournalLine, bool)>> {
        let _lock = self.lock(CLAIM_LOCK_WAIT)?;
        let fingerprint = self.signed(canonical, now)?;
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let journal_content = read_lines(&bytes, now);
        if journal_content.is_damaged {
            self.move_aside(now);
        }
        let is_long =
            journal_content.line_count > journal_content.lines.len().saturating_add(SPARE_LINES);
        if journal_content.is_damaged || journal_content.is_torn || is_long {
            self.rewrite(&journal_content.lines)?;
        }
        if let Some(known) = journal_content.lines.get(slot) {
            let is_same = known.fingerprint == fingerprint;
            return Ok(Some((known.clone(), is_same)));
        }
        self.append(
            &JournalLine {
                caller: slot.0.clone(),
                tool: slot.1.clone(),
                key: slot.2.clone(),
                fingerprint,
                state: Stage::Running,
                recorded_at_seconds: now,
            },
            true,
        )?;
        Ok(None)
    }

    pub(super) fn claim(
        &self,
        slot: &Slot,
        canonical: &str,
        now: u64,
    ) -> Option<(JournalLine, bool)> {
        match self.try_claim(slot, canonical, now) {
            Ok(known) => {
                self.note_written();
                known
            }
            Err(error) => {
                self.note_unwritten(&error);
                None
            }
        }
    }

    pub(super) fn settle(
        &self,
        slot: &Slot,
        canonical: &str,
        state: Stage,
        recorded_at_seconds: u64,
    ) {
        let written = self.lock(SETTLE_LOCK_WAIT).and_then(|_lock| {
            let line = JournalLine {
                caller: slot.0.clone(),
                tool: slot.1.clone(),
                key: slot.2.clone(),
                fingerprint: self.signed(canonical, recorded_at_seconds)?,
                state,
                recorded_at_seconds,
            };
            self.append(&line, false)
        });
        if let Err(error) = written {
            self.note_unwritten(&error);
        }
    }
}
