use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::record::{Record, shown_time};
use crate::config::Settings;
use crate::config::profile::{create_private_directory, write_private};

const FORMAT_VERSION: u64 = 1;
const FOLDER: &str = "notices";
const NO_TARGET: &str = "start";
const LIVE_SUFFIX: &str = ".live";
const RECORD_SUFFIX: &str = ".json";
const DAMAGED: &str = "damaged-";
const KEEP_DAMAGED_SECONDS: u64 = 30 * 86_400;
const FOLDERS_OF_STATE: [&str; 2] = [FOLDER, "run-once"];
const LOCK_WAIT: Duration = Duration::from_millis(500);
const LOCK_STEP: Duration = Duration::from_millis(5);

#[derive(Debug, Default, Serialize, Deserialize)]
struct NoticeFile {
    v: u64,
    records: Vec<Record>,
}

#[derive(Debug, Clone)]
pub(super) struct Store {
    folder: PathBuf,
    pub(super) path: PathBuf,
    lock_path: PathBuf,
    target: String,
}

pub(super) enum Stored {
    Records(Vec<Record>),
    Damaged,
    Newer,
}

impl Store {
    pub(super) fn of(settings: &Settings) -> Self {
        Self::at(
            &settings.paths.data_dir,
            crate::tools::run_once::target_of(settings),
        )
    }

    pub(super) fn before_the_settings(data_dir: &Path) -> Self {
        Self::at(data_dir, NO_TARGET.to_owned())
    }

    fn at(data_dir: &Path, target: String) -> Self {
        Self::in_folder(data_dir.join(FOLDER), target)
    }

    fn in_folder(folder: PathBuf, target: String) -> Self {
        Self {
            path: folder.join(format!("{target}{RECORD_SUFFIX}")),
            lock_path: folder.join(format!("{target}.lock")),
            folder,
            target,
        }
    }

    pub(super) fn live_path(&self, run: &str) -> PathBuf {
        self.folder
            .join(format!("{}-{run}{LIVE_SUFFIX}", self.target))
    }

    pub(super) fn read(&self) -> std::io::Result<Stored> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Stored::Records(Vec::new()));
            }
            Err(error) => return Err(error),
        };
        let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(Stored::Damaged);
        };
        if body
            .get("v")
            .and_then(Value::as_u64)
            .is_some_and(|version| version > FORMAT_VERSION)
        {
            return Ok(Stored::Newer);
        }
        Ok(serde_json::from_value::<NoticeFile>(body)
            .map_or(Stored::Damaged, |file| Stored::Records(file.records)))
    }

    pub(super) fn open_live_file(&self, run: &str) -> std::io::Result<File> {
        create_private_directory(&self.folder)?;
        let _lock = self.lock().ok();
        let file = private_file(&self.live_path(run))?;
        file.try_lock()?;
        Ok(file)
    }

    pub(super) fn lock(&self) -> std::io::Result<File> {
        create_private_directory(&self.folder)?;
        let started = Instant::now();
        loop {
            let file = private_file(&self.lock_path)?;
            match file.try_lock() {
                Ok(()) if self.lock_path.exists() => return Ok(file),
                Ok(()) => {}
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() >= LOCK_WAIT => {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(LOCK_STEP),
            }
        }
    }

    pub(super) fn write(&self, records: Vec<Record>) -> std::io::Result<()> {
        let body = serde_json::to_vec(&NoticeFile {
            v: FORMAT_VERSION,
            records,
        })?;
        write_private(&self.path, &body).map_err(std::io::Error::other)
    }

    pub(super) fn is_alive(&self, run: &str) -> bool {
        let path = self.live_path(run);
        let Ok(file) = File::open(&path) else {
            return false;
        };
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }

    pub(super) fn forget_dead_runs(&self) {
        for run in self.runs() {
            if !self.is_alive(&run) {
                let _ = std::fs::remove_file(self.live_path(&run));
            }
        }
    }

    fn runs(&self) -> Vec<String> {
        let prefix = format!("{}-", self.target);
        names_in(&self.folder)
            .iter()
            .filter_map(|name| name.strip_prefix(&prefix)?.strip_suffix(LIVE_SUFFIX))
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn forget_what_nobody_serves(&self, now: u64, keep_seconds: u64) -> Vec<String> {
        let mut left = Vec::new();
        for name in names_in(&self.folder) {
            let Some(target) = name.strip_suffix(RECORD_SUFFIX) else {
                continue;
            };
            if target == self.target || target.contains('.') {
                continue;
            }
            let other = Self::in_folder(self.folder.clone(), target.to_owned());
            if let Err(error) = other.remove_when_nobody_serves_it(now, keep_seconds) {
                left.push(format!("{name}: {error}"));
            }
        }
        if let Some(data_dir) = self.folder.parent() {
            left.extend(remove_old_damaged_copies(data_dir, now));
        }
        left
    }

    fn remove_when_nobody_serves_it(&self, now: u64, keep_seconds: u64) -> std::io::Result<()> {
        if age_of(&self.path, now)? < keep_seconds {
            return Ok(());
        }
        let _lock = match self.lock() {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Ok(()),
            Err(error) => return Err(error),
        };
        let is_served = self.runs().iter().any(|run| self.is_alive(run));
        let holds_nothing_else = match self.read()? {
            Stored::Records(mut records) => {
                records.iter_mut().for_each(|record| record.run_out(now));
                !records.iter().any(Record::is_known_only_here)
            }
            Stored::Damaged => true,
            Stored::Newer => false,
        };
        if is_served || !holds_nothing_else || age_of(&self.path, now)? < keep_seconds {
            return Ok(());
        }
        std::fs::remove_file(&self.path)?;
        self.forget_dead_runs();
        let _ = std::fs::remove_file(&self.lock_path);
        Ok(())
    }
}

fn names_in(folder: &Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|directory_entry| directory_entry.file_name().to_string_lossy().into_owned())
        .collect()
}

fn age_of(path: &Path, now: u64) -> std::io::Result<u64> {
    let changed_at = match std::fs::metadata(path) {
        Ok(metadata) => metadata.modified()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let changed_at = changed_at
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(now.saturating_sub(changed_at))
}

fn day_mark(seconds: u64) -> String {
    shown_time(seconds)
        .chars()
        .filter(char::is_ascii_digit)
        .collect()
}

fn is_a_damaged_copy_from_before(name: &str, mark: &str) -> bool {
    let is_digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some((_, ending)) = name.rsplit_once('.') else {
        return false;
    };
    let Some(stamp) = ending.strip_prefix(DAMAGED) else {
        return false;
    };
    let (day, counter) = match stamp.split_once('-') {
        Some((day, counter)) => (day, Some(counter)),
        None => (stamp, None),
    };
    day.len() == mark.len() && is_digits(day) && counter.is_none_or(is_digits) && day < mark
}

fn remove_old_damaged_copies(data_dir: &Path, now: u64) -> Vec<String> {
    let mark = day_mark(now.saturating_sub(KEEP_DAMAGED_SECONDS));
    let has_a_successor = |name: &str| {
        name.rsplit_once('.')
            .is_some_and(|(stem, _)| data_dir.join(format!("{stem}{RECORD_SUFFIX}")).exists())
    };
    let superseded = names_in(data_dir)
        .into_iter()
        .filter(|name| has_a_successor(name))
        .map(|name| data_dir.join(name));
    let state = FOLDERS_OF_STATE.into_iter().flat_map(|folder| {
        let folder = data_dir.join(folder);
        names_in(&folder)
            .into_iter()
            .map(move |name| folder.join(name))
    });
    let mut left = Vec::new();
    for path in superseded.chain(state) {
        let name = file_name_of(&path);
        if !is_a_damaged_copy_from_before(&name, &mark) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                left.push(format!("{name}: {error}"));
            }
            _ => {}
        }
    }
    left
}

pub(crate) fn private_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

#[must_use]
pub fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MovedAside {
    Kept(PathBuf),
    Gone,
    Stuck(String),
}

impl MovedAside {
    #[must_use]
    pub fn describe(&self, path: &Path) -> String {
        match self {
            Self::Kept(copy) => format!("is kept as {}", file_name_of(copy)),
            Self::Gone => format!("{} is gone", file_name_of(path)),
            Self::Stuck(reason) => format!(
                "stays at {}, because it could not be moved aside ({reason})",
                file_name_of(path)
            ),
        }
    }
}

pub fn move_aside(path: &Path, now: u64) -> MovedAside {
    let day = day_mark(now);
    let mut copy = path.with_extension(format!("{DAMAGED}{day}"));
    let mut counter = 1_u32;
    while copy.exists() {
        copy = path.with_extension(format!("{DAMAGED}{day}-{counter}"));
        counter = counter.saturating_add(1);
    }
    match std::fs::rename(path, &copy) {
        Ok(()) => MovedAside::Kept(copy),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MovedAside::Gone,
        Err(error) => MovedAside::Stuck(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notices::record::NoticeState;
    use crate::notices::{BACKUP, BACKUP_POLICY};

    const DAY: u64 = 86_400;

    fn now() -> u64 {
        crate::tools::run_once::unix_seconds()
    }

    fn aged(path: &Path, days: u64) {
        let old = std::time::SystemTime::now() - Duration::from_secs(days * DAY);
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(old).unwrap();
    }

    #[test]
    fn a_file_that_nobody_serves_goes_after_the_keep_time_unless_it_alone_knows_a_loss() {
        let folder = tempfile::tempdir().unwrap();
        let of = |target: &str| Store::at(folder.path(), target.to_owned());
        let due = Record::new(BACKUP.report("due"), NoticeState::Failing, 1);
        let lost = Record::new(BACKUP_POLICY.report("damaged"), NoticeState::Happened, 1);
        let mut uncounted = Record::new(BACKUP.report("due"), NoticeState::Failing, 1);
        uncounted.missing.lines = 2;
        for (target, record) in [
            ("own", &due),
            ("old", &due),
            ("fresh", &due),
            ("served", &due),
            ("lost", &lost),
            ("uncounted", &uncounted),
        ] {
            let store = of(target);
            drop(store.lock().unwrap());
            store.write(vec![record.clone()]).unwrap();
            if target != "fresh" {
                aged(&store.path, 8);
            }
        }
        std::fs::write(of("newer").path, r#"{"v": 9, "records": 1}"#).unwrap();
        aged(&of("newer").path, 8);
        let _served = of("served").open_live_file("a").unwrap();
        std::fs::write(of("old").live_path("dead"), "").unwrap();
        let left = of("own").forget_what_nobody_serves(now(), 7 * DAY);
        assert!(left.is_empty(), "{left:?}");
        let mut kept: Vec<String> = names_in(&folder.path().join(FOLDER))
            .into_iter()
            .filter_map(|name| name.strip_suffix(RECORD_SUFFIX).map(str::to_owned))
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            ["fresh", "lost", "newer", "own", "served", "uncounted"]
        );
        assert!(!of("old").lock_path.exists());
        assert!(!of("old").live_path("dead").exists());
    }

    #[test]
    fn a_damaged_copy_goes_after_thirty_days_once_a_new_file_took_its_place() {
        let folder = tempfile::tempdir().unwrap();
        let place = |name: &str| folder.path().join(name);
        for name in ["notices", "run-once", "output"] {
            std::fs::create_dir(place(name)).unwrap();
        }
        let old = day_mark(now() - 31 * DAY);
        let recent = day_mark(now() - 29 * DAY);
        let gone = [
            format!("backup-policy.damaged-{old}"),
            format!("notices/a.damaged-{old}-1"),
            format!("run-once/b.damaged-{old}"),
        ];
        let kept = [
            format!("backup-policy.damaged-{recent}"),
            format!("output/dump.damaged-{old}"),
            format!("policy-without-a-new-one.damaged-{old}"),
            "backup-policy.json".to_owned(),
            "report.damaged-2020".to_owned(),
            format!("report.damaged-{old}-x"),
        ];
        for name in gone.iter().chain(&kept) {
            std::fs::write(place(name), "x").unwrap();
        }
        assert!(remove_old_damaged_copies(folder.path(), now()).is_empty());
        for name in &gone {
            assert!(!place(name).exists(), "{name}");
        }
        for name in &kept {
            assert!(place(name).exists(), "{name}");
        }
    }

    #[test]
    fn a_copy_moved_aside_today_stays_however_old_its_content_is() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("backup-policy.json");
        std::fs::write(&path, "{").unwrap();
        aged(&path, 400);
        let MovedAside::Kept(copy) = move_aside(&path, now()) else {
            panic!("the file was not moved");
        };
        remove_old_damaged_copies(folder.path(), now());
        assert!(copy.exists());
    }
}
