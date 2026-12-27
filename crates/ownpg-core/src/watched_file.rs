use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Result};
use crate::notices::{
    ALERT_RULES, CALLER_POLICY, MASKING_RULES, NoticeBoard, ProblemKind, file_name_of,
};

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

struct WithoutTheFile {
    effect: &'static str,
    empty_form: Option<&'static str>,
}

fn without_the_file(kind: &ProblemKind) -> WithoutTheFile {
    if kind == &MASKING_RULES {
        WithoutTheFile {
            effect: "no column is masked, so every caller reads the real values",
            empty_form: Some(r#"{"columns": []}"#),
        }
    } else if kind == &CALLER_POLICY {
        WithoutTheFile {
            effect: "no caller has a limit of its own, so each one may use every loaded tool that its sign-in allows",
            empty_form: Some(r#"{"callers": {}}"#),
        }
    } else if kind == &ALERT_RULES {
        WithoutTheFile {
            effect: "pg_alerts checks no rule",
            empty_form: Some(r#"{"rules": []}"#),
        }
    } else {
        WithoutTheFile {
            effect: "nothing that stood in the file counts",
            empty_form: None,
        }
    }
}

const GONE_WITH_A_VERSION: &str = "the last good version counts until this server stops, and a start without the file counts nothing of it";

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
            None if has_version => watched.note_readable(),
            None => watched.note_absent(),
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
                self.note_absent();
                return Arc::clone(&held.content);
            }
            Ok(None) => {
                held.read_again_at = Some(Instant::now() + READ_AGAIN_AFTER);
                self.note_gone();
                return Arc::clone(&held.content);
            }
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

    fn note_absent(&self) {
        if !self.notices.is_open_in_any_run(self.kind) {
            return;
        }
        let state = "is gone, so nothing of it counts now";
        self.note_missing(state, without_the_file(self.kind).effect);
    }

    fn note_gone(&self) {
        let state = "is gone, and its last good version stays in force";
        self.note_missing(state, GONE_WITH_A_VERSION);
    }

    fn note_missing(&self, state: &str, effect: &str) {
        let file = file_name_of(&self.path);
        let remedy = without_the_file(self.kind).empty_form.map_or_else(
            || format!("the operator brings {file} back"),
            |empty_form| {
                format!(
                    "the operator brings {file} back, or writes {empty_form} into it when nothing of it is wanted any more"
                )
            },
        );
        self.notices.failing(
            self.kind
                .report(&format!("{} ({file}) {state}", self.label))
                .with_effect(effect)
                .with_remedy(&remedy)
                .told_as_news(),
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
                .because(cause)
                .told_as_news(),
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
        let told = notices.take_news_for("ana", &[]).remove(0);
        assert!(told.message.contains("is gone, and its last good version"));
        assert!(told.effect.contains("until this server stops"), "{told:?}");
        assert!(told.is_open);
    }

    fn settings(folder: &Path) -> crate::config::Settings {
        use crate::config::{AppPaths, Environment, FlagLayer, Sources, resolve};
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_HOST", "127.0.0.1")
            .with_var("OWNPG_USER", "tester");
        resolve(
            FlagLayer::default(),
            Sources {
                env: &env,
                paths: AppPaths::from_base(folder.join("config"), folder.join("data")),
                keychain: None,
            },
        )
        .unwrap()
        .0
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OnDisk {
        Good,
        Damaged,
        Gone,
    }

    fn put(path: &Path, on_disk: OnDisk) {
        match on_disk {
            OnDisk::Good => std::fs::write(path, "42").unwrap(),
            OnDisk::Damaged => std::fs::write(path, "not").unwrap(),
            OnDisk::Gone => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[test]
    fn every_state_of_the_file_is_told_as_it_is_while_the_server_runs_and_after_a_restart() {
        use OnDisk::{Damaged, Gone, Good};
        let states = [Good, Damaged, Gone];
        for before in states {
            for after in states {
                for has_restarted in [false, true] {
                    let case = format!("{before:?} {after:?} restarted {has_restarted}");
                    let folder = tempfile::tempdir().unwrap();
                    let settings = settings(folder.path());
                    let path = folder.path().join("masking.json");
                    let open = |notices: &Arc<NoticeBoard>| {
                        WatchedFile::open(
                            path.clone(),
                            &MASKING_RULES,
                            "the masking rules",
                            Arc::clone(notices),
                            read_number,
                            Some(|_| 7),
                        )
                        .unwrap()
                    };
                    put(&path, before);
                    let mut notices = Arc::new(NoticeBoard::open(&settings));
                    let mut watched = open(&notices);
                    let _ = notices.take_news_for("ana", &[]);
                    put(&path, after);
                    let _ = watched.current();
                    if has_restarted {
                        drop(watched);
                        drop(notices);
                        notices = Arc::new(NoticeBoard::open(&settings));
                        watched = open(&notices);
                    }
                    let had_version = before == Good && !has_restarted;
                    let expected = match after {
                        Good => 42,
                        _ if had_version => 42,
                        Damaged => 7,
                        Gone => 0,
                    };
                    assert_eq!(*watched.current(), expected, "{case}");
                    let open_problems = notices.opening_problems("ana");
                    let was_never_there = before == Gone && after == Gone;
                    let is_problem = after != Good && !was_never_there;
                    assert_eq!(open_problems.len(), usize::from(is_problem), "{case}");
                    let shown: Vec<String> = notices
                        .problems_for("ana")
                        .iter()
                        .map(crate::notices::Problem::line)
                        .collect();
                    let shown = shown.join("\n");
                    assert_eq!(
                        shown.contains("can be read again and counts"),
                        before == Damaged && after == Good,
                        "{case}: {shown}"
                    );
                    if after == Gone && is_problem {
                        assert_eq!(
                            shown.contains("nothing of it counts now"),
                            !had_version,
                            "{case}: {shown}"
                        );
                        assert_eq!(
                            shown.contains("every caller reads the real values"),
                            !had_version,
                            "{case}: {shown}"
                        );
                        assert!(shown.contains(r#"{"columns": []}"#), "{case}: {shown}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_second_server_tells_that_nothing_counts_while_the_first_one_keeps_its_rules() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let path = folder.path().join("callers.json");
        let open = |notices: &Arc<NoticeBoard>| {
            WatchedFile::open(
                path.clone(),
                &CALLER_POLICY,
                "the caller policy",
                Arc::clone(notices),
                read_number,
                None,
            )
            .unwrap()
        };
        std::fs::write(&path, "42").unwrap();
        let first = Arc::new(NoticeBoard::open(&settings));
        let watched = open(&first);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(*watched.current(), 42);
        let second = Arc::new(NoticeBoard::open(&settings));
        assert_eq!(*open(&second).current(), 0);
        let told = second.take_news_for("ana", &[]);
        assert!(
            told.iter()
                .any(|problem| problem.message.contains("nothing of it counts now")),
            "{told:?}"
        );
        std::fs::write(&path, "1").unwrap();
        assert_eq!(*watched.current(), 1);
        drop(watched);
        drop(first);
        drop(open(&second));
        assert!(second.opening_problems("ana").is_empty());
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

    #[test]
    fn every_watched_file_names_who_mends_it_and_how_in_each_of_its_states() {
        use OnDisk::{Damaged, Gone, Good};
        for (kind, empty_form) in [
            (&MASKING_RULES, Some(r#"{"columns": []}"#)),
            (&CALLER_POLICY, Some(r#"{"callers": {}}"#)),
            (&ALERT_RULES, Some(r#"{"rules": []}"#)),
            (&crate::notices::TOKEN_LIST, None),
        ] {
            for before in [Good, Damaged] {
                for after in [Good, Damaged, Gone] {
                    let case = format!("{} {before:?} {after:?}", kind.code);
                    let folder = tempfile::tempdir().unwrap();
                    let path = folder.path().join("number.txt");
                    let notices = Arc::new(NoticeBoard::in_memory());
                    put(&path, before);
                    let watched = WatchedFile::open(
                        path.clone(),
                        kind,
                        "the number",
                        Arc::clone(&notices),
                        read_number,
                        Some(|_| 7),
                    )
                    .unwrap();
                    put(&path, after);
                    let _ = watched.current();
                    let told = notices.opening_problems("ana");
                    let has_version = before == Good;
                    let (state, effect, remedy) = match (after, has_version) {
                        (Good, _) => {
                            assert!(told.is_empty(), "{case}: {told:?}");
                            continue;
                        }
                        (Damaged, true) => ("last good version stays", kind.effect, kind.remedy),
                        (Damaged, false) => ("none of it counts yet", kind.effect, kind.remedy),
                        (Gone, true) => (
                            "last good version stays",
                            GONE_WITH_A_VERSION,
                            "the operator brings number.txt back",
                        ),
                        (Gone, false) => (
                            "nothing of it counts now",
                            without_the_file(kind).effect,
                            "the operator brings number.txt back",
                        ),
                    };
                    assert_eq!(told.len(), 1, "{case}: {told:?}");
                    assert!(told[0].message.contains(state), "{case}: {told:?}");
                    assert_eq!(told[0].effect, effect, "{case}");
                    assert!(told[0].remedy.starts_with(remedy), "{case}: {told:?}");
                    if let Some(empty_form) = empty_form {
                        assert_eq!(
                            told[0].remedy.contains(empty_form),
                            after == Gone,
                            "{case}: {told:?}"
                        );
                    }
                }
            }
        }
    }
}
