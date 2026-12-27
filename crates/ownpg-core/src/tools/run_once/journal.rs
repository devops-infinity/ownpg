use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ring::hmac;
use serde::{Deserialize, Serialize};

use super::{Slot, TTL_SECONDS, unix_seconds};
use crate::config::profile::{create_private_directory, write_private};
use crate::notices::{
    MovedAside, NoticeBoard, RUN_ONCE_DAMAGED, RUN_ONCE_FILE, move_aside, private_file,
};

const FOLDER: &str = "run-once";
const KEY_BYTES: usize = 32;
const LOCK_STEP: Duration = Duration::from_millis(5);
const CLAIM_LOCK_WAIT: Duration = Duration::from_secs(2);
const SETTLE_LOCK_WAIT: Duration = Duration::from_millis(500);
const SPARE_LINES: usize = 256;
const MAX_UNSETTLED: usize = 4_096;
const LIVE_SUFFIX: &str = ".live";
const DAMAGED: &str = "the file of the run_once_key values was damaged, and every line that could be read still counts; the damaged file";
const KEY_LOST: &str = "the file that signs the run_once_key values was lost or damaged, so no key from before counts any more; the list of them";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    Running,
    Answered,
    Unknown,
    Stopped,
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
    #[serde(default)]
    run: String,
}

impl JournalLine {
    fn slot(&self) -> Slot {
        (self.caller.clone(), self.tool.clone(), self.key.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owner {
    ThisServer,
    AnotherServer,
    Gone,
}

#[derive(Debug)]
pub(super) struct Known {
    pub(super) line: JournalLine,
    pub(super) is_same: bool,
    pub(super) owner: Owner,
}

#[derive(Debug)]
pub(super) struct Journal {
    folder: PathBuf,
    path: PathBuf,
    key_path: PathBuf,
    lock_path: PathBuf,
    live_prefix: String,
    run: String,
    live_file: Mutex<Option<File>>,
    unsettled: Mutex<Vec<JournalLine>>,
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

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

fn signature(key: &hmac::Key, canonical: &str) -> String {
    hmac::sign(key, canonical.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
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
            live_prefix: format!("{target}-"),
            run: format!("{:016x}", rand::random::<u64>()),
            live_file: Mutex::default(),
            unsettled: Mutex::default(),
            key: OnceLock::new(),
            notices,
        }
    }

    fn note_unwritten(&self, error: &std::io::Error) {
        self.notices.failing(
            RUN_ONCE_FILE
                .report(
                    "the run_once_key values cannot be kept on the disk, so a restart forgets them and another server does not see them",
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

    fn move_aside(&self, now: u64, what: &str) {
        let moved = move_aside(&self.path, now);
        if moved != MovedAside::Gone {
            self.notices.happened(
                RUN_ONCE_DAMAGED.report(&format!("{what} {}", moved.describe(&self.path))),
            );
        }
    }

    fn live_path(&self, run: &str) -> PathBuf {
        self.folder
            .join(format!("{}{run}{LIVE_SUFFIX}", self.live_prefix))
    }

    fn is_alive(&self, run: &str) -> bool {
        File::open(self.live_path(run))
            .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    }

    fn owner_of(&self, line: &JournalLine) -> Owner {
        if line.run == self.run {
            Owner::ThisServer
        } else if !line.run.is_empty() && self.is_alive(&line.run) {
            Owner::AnotherServer
        } else {
            Owner::Gone
        }
    }

    fn show_that_it_lives(&self) {
        let mut live_file = held(&self.live_file);
        if live_file.is_some() {
            return;
        }
        self.forget_dead_runs();
        let opened = private_file(&self.live_path(&self.run)).and_then(|file| {
            file.try_lock()?;
            Ok(file)
        });
        match opened {
            Ok(file) => *live_file = Some(file),
            Err(error) => {
                tracing::debug!(%error, "another server cannot see that this one still works");
            }
        }
    }

    fn forget_dead_runs(&self) {
        for directory_entry in std::fs::read_dir(&self.folder)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
        {
            let name = directory_entry.file_name().to_string_lossy().into_owned();
            let run = name
                .strip_prefix(&self.live_prefix)
                .and_then(|rest| rest.strip_suffix(LIVE_SUFFIX));
            if run.is_some_and(|run| !self.is_alive(run)) {
                let _ = std::fs::remove_file(directory_entry.path());
            }
        }
    }

    #[cfg(test)]
    pub(super) fn lose_its_process(&self) {
        held(&self.live_file).take();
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
                self.move_aside(now, KEY_LOST);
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
        Ok(signature(self.signing_key(now)?, canonical))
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

    fn read(&self, now: u64) -> std::io::Result<JournalContent> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(read_lines(&bytes, now)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(JournalContent::default())
            }
            Err(error) => Err(error),
        }
    }

    fn write_unsettled(
        &self,
        lines: &mut BTreeMap<Slot, JournalLine>,
        now: u64,
    ) -> std::io::Result<()> {
        let mut unsettled = held(&self.unsettled);
        while let Some(line) = unsettled.last() {
            let slot = line.slot();
            let is_own = lines
                .get(&slot)
                .is_some_and(|known| known.run == self.run && known.state == Stage::Running);
            let counts = now.saturating_sub(line.recorded_at_seconds) < TTL_SECONDS;
            if is_own && counts {
                self.append(line, false)?;
                if line.state == Stage::Released {
                    lines.remove(&slot);
                } else {
                    lines.insert(slot, line.clone());
                }
            }
            unsettled.pop();
        }
        Ok(())
    }

    fn line_of(
        &self,
        slot: &Slot,
        fingerprint: String,
        state: Stage,
        recorded_at_seconds: u64,
    ) -> JournalLine {
        JournalLine {
            caller: slot.0.clone(),
            tool: slot.1.clone(),
            key: slot.2.clone(),
            fingerprint,
            state,
            recorded_at_seconds,
            run: self.run.clone(),
        }
    }

    fn try_claim(&self, slot: &Slot, canonical: &str, now: u64) -> std::io::Result<Option<Known>> {
        let _lock = self.lock(CLAIM_LOCK_WAIT)?;
        self.show_that_it_lives();
        let fingerprint = self.signed(canonical, now)?;
        let mut journal_content = self.read(now)?;
        if journal_content.is_damaged {
            self.move_aside(now, DAMAGED);
        }
        let is_long =
            journal_content.line_count > journal_content.lines.len().saturating_add(SPARE_LINES);
        if journal_content.is_damaged || journal_content.is_torn || is_long {
            self.rewrite(&journal_content.lines)?;
        }
        self.write_unsettled(&mut journal_content.lines, now)?;
        if let Some(line) = journal_content.lines.get(slot) {
            return Ok(Some(Known {
                is_same: line.fingerprint == fingerprint,
                owner: self.owner_of(line),
                line: line.clone(),
            }));
        }
        self.append(&self.line_of(slot, fingerprint, Stage::Running, now), true)?;
        Ok(None)
    }

    pub(super) fn claim(&self, slot: &Slot, canonical: &str, now: u64) -> Option<Known> {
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
        self.settle_within(
            SETTLE_LOCK_WAIT,
            slot,
            canonical,
            state,
            recorded_at_seconds,
        );
    }

    fn settle_within(
        &self,
        wait: Duration,
        slot: &Slot,
        canonical: &str,
        state: Stage,
        recorded_at_seconds: u64,
    ) {
        let written = self.lock(wait).and_then(|_lock| {
            let fingerprint = self.signed(canonical, recorded_at_seconds)?;
            self.append(
                &self.line_of(slot, fingerprint, state, recorded_at_seconds),
                false,
            )?;
            self.settle_the_rest(recorded_at_seconds)
        });
        let Err(error) = written else {
            return;
        };
        self.note_unwritten(&error);
        if let Some(key) = self.key.get() {
            let line = self.line_of(slot, signature(key, canonical), state, recorded_at_seconds);
            let mut unsettled = held(&self.unsettled);
            if unsettled.len() < MAX_UNSETTLED {
                unsettled.push(line);
            }
        }
    }

    fn settle_the_rest(&self, now: u64) -> std::io::Result<()> {
        if held(&self.unsettled).is_empty() {
            return Ok(());
        }
        let mut journal_content = self.read(now)?;
        if journal_content.is_torn {
            return Ok(());
        }
        self.write_unsettled(&mut journal_content.lines, now)
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if !held(&self.unsettled).is_empty() {
            let settled = self
                .lock(SETTLE_LOCK_WAIT)
                .and_then(|_lock| self.settle_the_rest(unix_seconds()));
            if let Err(error) = settled {
                tracing::debug!(%error, "a run_once_key could not be settled at the end");
            }
        }
        if held(&self.live_file).take().is_some() {
            let _ = std::fs::remove_file(self.live_path(&self.run));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_798_000_000;

    fn slot(key: &str) -> Slot {
        ("caller".to_owned(), "tool".to_owned(), key.to_owned())
    }

    fn journal(folder: &Path) -> Journal {
        Journal::new(folder, "target", Arc::new(NoticeBoard::in_memory()))
    }

    #[test]
    fn a_settlement_that_waited_for_the_file_is_written_at_the_next_claim() {
        let folder = tempfile::tempdir().unwrap();
        let first = journal(folder.path());
        let settlements = [("freed", Stage::Released), ("done", Stage::Answered)];
        for (key, _) in settlements {
            assert!(first.claim(&slot(key), "a", NOW).is_none());
        }
        let busy = first.lock(Duration::ZERO).unwrap();
        for (key, state) in settlements {
            first.settle_within(Duration::ZERO, &slot(key), "a", state, NOW);
        }
        drop(busy);
        assert_eq!(held(&first.unsettled).len(), 2);
        assert!(first.claim(&slot("freed"), "a", NOW + 1).is_none());
        assert!(held(&first.unsettled).is_empty());
        let done = first.claim(&slot("done"), "a", NOW + 1).unwrap();
        assert_eq!(done.line.state, Stage::Answered);
        assert!(done.is_same);
    }

    #[test]
    fn a_line_of_an_earlier_release_names_no_server_that_still_works() {
        let folder = tempfile::tempdir().unwrap();
        let first = journal(folder.path());
        assert!(first.claim(&slot("old"), "a", NOW).is_none());
        let text = std::fs::read_to_string(&first.path).unwrap();
        let mut line: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        line.as_object_mut().unwrap().remove("run");
        std::fs::write(&first.path, format!("{line}\n")).unwrap();
        let second = journal(folder.path());
        let known = second.claim(&slot("old"), "a", NOW + 1).unwrap();
        assert_eq!(known.owner, Owner::Gone);
        assert!(known.is_same);
    }

    #[test]
    fn the_file_of_a_server_that_ended_is_removed() {
        let folder = tempfile::tempdir().unwrap();
        let first = journal(folder.path());
        assert!(first.claim(&slot("a"), "a", NOW).is_none());
        let second = journal(folder.path());
        let known = second.claim(&slot("a"), "a", NOW).unwrap();
        assert_eq!(known.owner, Owner::AnotherServer);
        first.lose_its_process();
        let third = journal(folder.path());
        let known = third.claim(&slot("a"), "a", NOW).unwrap();
        assert_eq!(known.owner, Owner::Gone);
        assert!(!first.live_path(&first.run).exists());
        assert!(second.live_path(&second.run).exists());
        drop(third);
        let live_count = std::fs::read_dir(&second.folder)
            .unwrap()
            .filter(|found| {
                found
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(LIVE_SUFFIX)
            })
            .count();
        assert_eq!(live_count, 1);
    }
}
