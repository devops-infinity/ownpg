use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Result};
use crate::notices::{NoticeBoard, ProblemKind, file_name_of};

const READ_AGAIN_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stamp {
    Absent,
    Present {
        modified: Option<SystemTime>,
        length: u64,
        identity: (u64, i64, i64),
    },
    Unreachable,
}

impl Stamp {
    pub(crate) const fn is_present(&self) -> bool {
        matches!(self, Self::Present { .. })
    }

    pub(crate) fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(metadata) => Self::Present {
                modified: metadata.modified().ok(),
                length: metadata.len(),
                identity: identity_of(&metadata),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Absent,
            Err(_) => Self::Unreachable,
        }
    }
}

#[cfg(unix)]
fn identity_of(metadata: &std::fs::Metadata) -> (u64, i64, i64) {
    use std::os::unix::fs::MetadataExt as _;
    (metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
}

#[cfg(not(unix))]
fn identity_of(_metadata: &std::fs::Metadata) -> (u64, i64, i64) {
    (0, 0, 0)
}

struct Held<T> {
    stamp: Stamp,
    content: Arc<T>,
    has_version: bool,
    read_again_at: Option<Instant>,
}

type Reader<T> = Box<dyn Fn(&Path) -> Result<Option<T>> + Send + Sync>;

pub struct WatchedFile<T> {
    path: PathBuf,
    kind: &'static ProblemKind,
    label: &'static str,
    read: Reader<T>,
    without_version: Option<fn(&Error) -> T>,
    held: RwLock<Held<T>>,
    notices: Arc<NoticeBoard>,
}

impl<T> std::fmt::Debug for WatchedFile<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchedFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl<T: Default> WatchedFile<T> {
    pub fn open(
        path: PathBuf,
        kind: &'static ProblemKind,
        label: &'static str,
        notices: Arc<NoticeBoard>,
        read: impl Fn(&Path) -> Result<Option<T>> + Send + Sync + 'static,
        without_version: Option<fn(&Error) -> T>,
    ) -> Result<Self> {
        let stamp = Stamp::of(&path);
        let (content, has_version, failure) = match (read(&path), without_version) {
            (Ok(content), _) => {
                let has_version = content.is_some();
                (content.unwrap_or_default(), has_version, None)
            }
            (Err(error), Some(stand_in)) => (stand_in(&error), false, Some(error)),
            (Err(error), None) => return Err(error),
        };
        let watched = Self {
            path,
            kind,
            label,
            read: Box::new(read),
            without_version,
            held: RwLock::new(Held {
                stamp,
                content: Arc::new(content),
                has_version,
                read_again_at: failure.as_ref().map(|_| Instant::now() + READ_AGAIN_AFTER),
            }),
            notices,
        };
        match failure {
            Some(error) => watched.note_broken(false, &reason_of(&error)),
            None => watched.note_readable(),
        }
        Ok(watched)
    }

    #[must_use]
    pub fn current(&self) -> Arc<T> {
        let stamp = Stamp::of(&self.path);
        let is_current = |held: &Held<T>| {
            held.stamp == stamp && held.read_again_at.is_none_or(|at| Instant::now() < at)
        };
        {
            let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
            if is_current(&held) {
                return Arc::clone(&held.content);
            }
        }
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        if is_current(&held) {
            return Arc::clone(&held.content);
        }
        held.stamp = stamp;
        let cause = match (self.read)(&self.path) {
            Ok(Some(content)) => {
                held.content = Arc::new(content);
                held.has_version = true;
                held.read_again_at = None;
                tracing::info!(path = %self.path.display(), "{} was changed, and the new version counts now", self.label);
                self.note_readable();
                return Arc::clone(&held.content);
            }
            Ok(None) if !held.has_version => {
                held.content = Arc::default();
                held.read_again_at = None;
                self.note_readable();
                return Arc::clone(&held.content);
            }
            Ok(None) => "the file is gone".to_owned(),
            Err(error) => {
                if !held.has_version
                    && let Some(stand_in) = self.without_version
                {
                    held.content = Arc::new(stand_in(&error));
                }
                reason_of(&error)
            }
        };
        held.read_again_at = Some(Instant::now() + READ_AGAIN_AFTER);
        self.note_broken(held.has_version, &cause);
        Arc::clone(&held.content)
    }

    fn note_readable(&self) {
        self.notices.recovered(
            self.kind,
            &format!("{} can be read again and counts", self.label),
        );
    }

    fn note_broken(&self, has_version: bool, cause: &str) {
        let file = file_name_of(&self.path);
        let state = if has_version {
            "cannot be read, so its last good version stays in force"
        } else {
            "cannot be read, so none of it counts yet"
        };
        self.notices.failing(
            self.kind
                .report(&format!("{} ({file}) {state}", self.label))
                .because(cause),
        );
    }
}

pub(crate) fn is_absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn reason_of(error: &Error) -> String {
    match error {
        Error::ConfigMalformed { detail, .. } | Error::ConfigInvalid { detail, .. } => {
            detail.clone()
        }
        Error::ConfigUnreadable { source, .. } => source.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_number(path: &Path) -> Result<Option<u32>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(Error::ConfigUnreadable {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        text.trim()
            .parse()
            .map(Some)
            .map_err(|_| Error::ConfigInvalid {
                setting: "number".to_owned(),
                value: String::new(),
                detail: "no number".to_owned(),
            })
    }

    #[test]
    fn an_edit_counts_at_once_and_a_broken_one_keeps_the_last_good_version() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("number.txt");
        std::fs::write(&path, "1").unwrap();
        let notices = Arc::new(NoticeBoard::in_memory());
        let watched = WatchedFile::open(
            path.clone(),
            &crate::notices::ALERT_RULES,
            "the number",
            Arc::clone(&notices),
            read_number,
            None,
        )
        .unwrap();
        assert_eq!(*watched.current(), 1);
        std::fs::write(&path, "22").unwrap();
        assert_eq!(*watched.current(), 22);
        std::fs::write(&path, "not").unwrap();
        assert_eq!(*watched.current(), 22);
        let told = notices.take_news_for("ana", &[]);
        assert!(told[0].message.contains("last good version"), "{told:?}");
        assert!(told[0].message.contains("no number"), "{told:?}");
        assert!(notices.take_news_for("ana", &[]).is_empty());
        std::fs::write(&path, "333").unwrap();
        assert_eq!(*watched.current(), 333);
        let told = notices.take_news_for("ana", &[]);
        assert!(told[0].message.contains("can be read again"), "{told:?}");
        assert!(notices.take_news_for("ben", &[]).is_empty());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(*watched.current(), 333, "a lost file opens nothing");
    }

    #[test]
    fn a_file_without_a_good_version_takes_the_stand_in_or_stops_the_start() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("number.txt");
        std::fs::write(&path, "not").unwrap();
        let open = |stand_in: Option<fn(&Error) -> u32>| {
            WatchedFile::open(
                path.clone(),
                &crate::notices::ALERT_RULES,
                "the number",
                Arc::new(NoticeBoard::in_memory()),
                read_number,
                stand_in,
            )
        };
        assert!(open(None).is_err());
        assert_eq!(*open(Some(|_| 7)).unwrap().current(), 7);
    }
}
