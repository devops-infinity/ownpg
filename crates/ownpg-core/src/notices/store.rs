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
        let folder = data_dir.join(FOLDER);
        Self {
            path: folder.join(format!("{target}.json")),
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
        let file = private_file(&self.lock_path)?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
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
        let prefix = format!("{}-", self.target);
        for directory_entry in std::fs::read_dir(&self.folder)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
        {
            let name = directory_entry.file_name().to_string_lossy().into_owned();
            let run = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(LIVE_SUFFIX));
            if let Some(run) = run
                && !self.is_alive(run)
            {
                let _ = std::fs::remove_file(directory_entry.path());
            }
        }
    }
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
    let day = shown_time(now)
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>();
    let mut copy = path.with_extension(format!("damaged-{day}"));
    let mut counter = 1_u32;
    while copy.exists() {
        copy = path.with_extension(format!("damaged-{day}-{counter}"));
        counter = counter.saturating_add(1);
    }
    match std::fs::rename(path, &copy) {
        Ok(()) => MovedAside::Kept(copy),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MovedAside::Gone,
        Err(error) => MovedAside::Stuck(error.to_string()),
    }
}
