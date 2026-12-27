use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::profile::is_absent;
use crate::error::{CALLERS_FILE, Error, cause_chain};
use crate::notices::NoticeBoard;
use crate::server::policy::Policy;
use crate::tools::{alerts, masking};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFile {
    pub name: &'static str,
    pub path: PathBuf,
    pub fault: Option<RuleFault>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFault {
    pub what: String,
    pub remedy: String,
    pub code: String,
    pub stops_the_start: bool,
}

impl RuleFault {
    fn of(error: &Error, stops_the_start: bool) -> Self {
        let what = std::iter::once(error.to_string())
            .chain(cause_chain(error))
            .collect::<Vec<_>>()
            .join(": ");
        Self {
            what,
            remedy: error.remedy(),
            code: error.id().to_string(),
            stops_the_start,
        }
    }

    fn told_by(board: &NoticeBoard) -> Option<Self> {
        board
            .opening_problems("")
            .into_iter()
            .next()
            .map(|problem| Self {
                what: problem.message,
                remedy: problem.remedy,
                code: problem.code,
                stops_the_start: false,
            })
    }
}

fn caller_fault(path: &Path) -> Option<RuleFault> {
    let board = Arc::new(NoticeBoard::in_memory());
    match Policy::load(path, Arc::clone(&board)) {
        Ok(_) => RuleFault::told_by(&board),
        Err(error) => Some(RuleFault::of(&error, true)),
    }
}

fn masking_fault(data_dir: &Path) -> Option<RuleFault> {
    masking::read_rules(data_dir)
        .err()
        .map(|error| RuleFault::of(&error, false))
}

fn alert_fault(data_dir: &Path) -> Option<RuleFault> {
    let board = Arc::new(NoticeBoard::in_memory());
    match alerts::watch_rules(data_dir, Arc::clone(&board)) {
        Ok(_) => RuleFault::told_by(&board),
        Err(error) => Some(RuleFault::of(&error, true)),
    }
}

#[must_use]
pub fn rule_files(data_dir: &Path) -> Vec<RuleFile> {
    let callers = data_dir.join(CALLERS_FILE);
    let mut files = Vec::new();
    if !matches!(is_absent(&callers), Ok(true)) {
        files.push(RuleFile {
            name: "caller_policy",
            fault: caller_fault(&callers),
            path: callers,
        });
    }
    for (name, file, fault_of) in [
        (
            "masking_rules",
            "masking.json",
            masking_fault as fn(&Path) -> Option<RuleFault>,
        ),
        ("alert_rules", "alerts.json", alert_fault),
    ] {
        let path = data_dir.join(file);
        if !matches!(is_absent(&path), Ok(true)) {
            files.push(RuleFile {
                name,
                fault: fault_of(data_dir),
                path,
            });
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rule_file_is_read_as_the_server_reads_it() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(rule_files(folder.path()), Vec::new());
        for (name, text) in [
            ("callers.json", "{\"callers\": {}}"),
            ("masking.json", "{\"columns\": []}"),
            ("alerts.json", "{\"rules\": []}"),
        ] {
            std::fs::write(folder.path().join(name), text).unwrap();
        }
        let found = rule_files(folder.path());
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|file| file.fault.is_none()), "{found:?}");
        for name in ["callers.json", "masking.json", "alerts.json"] {
            std::fs::write(folder.path().join(name), "{").unwrap();
        }
        for file in rule_files(folder.path()) {
            let fault = file.fault.expect("a fault");
            assert_eq!(
                fault.stops_the_start,
                file.name == "caller_policy",
                "{fault:?}"
            );
            assert!(!fault.what.is_empty() && !fault.remedy.is_empty());
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OnDisk {
        Absent,
        Good,
        NoJson,
        BadContent,
        Unreadable,
    }

    #[test]
    fn every_rule_file_names_the_step_that_mends_it_in_each_of_its_states() {
        use OnDisk::{Absent, BadContent, Good, NoJson, Unreadable};
        let read_it = "Check that the file exists and that you can read it.";
        let right_file = "correct the file named here; the next call reads it again";
        for (file, good, bad, malformed, unreadable) in [
            (
                "callers.json",
                r#"{"callers": {}}"#,
                r#"{"callers": {"ana": {"callsPerDay": 0}}}"#,
                ("config.malformed", r#"write {"callers": {}} into it"#),
                ("config.unreadable", read_it),
            ),
            (
                "masking.json",
                r#"{"columns": []}"#,
                r#"{"columns": [{"column": "email", "strategy": "hide"}]}"#,
                (
                    "config.invalid",
                    "The operator corrects the JSON file named in the message.",
                ),
                ("config.unreadable", read_it),
            ),
            (
                "alerts.json",
                r#"{"rules": []}"#,
                r#"{"rule": []}"#,
                ("alert_rules.unreadable", right_file),
                ("alert_rules.unreadable", right_file),
            ),
        ] {
            for state in [Absent, Good, NoJson, BadContent, Unreadable] {
                let folder = tempfile::tempdir().unwrap();
                let path = folder.path().join(file);
                let expected = match state {
                    Absent => None,
                    Good => {
                        std::fs::write(&path, good).unwrap();
                        None
                    }
                    NoJson => {
                        std::fs::write(&path, "{").unwrap();
                        Some(malformed)
                    }
                    BadContent => {
                        std::fs::write(&path, bad).unwrap();
                        Some(malformed)
                    }
                    Unreadable => {
                        std::fs::create_dir(&path).unwrap();
                        Some(unreadable)
                    }
                };
                let found = rule_files(folder.path());
                assert_eq!(found.is_empty(), state == Absent, "{file} {state:?}");
                let fault = found.into_iter().next().and_then(|found| found.fault);
                assert_eq!(fault.is_some(), expected.is_some(), "{file} {state:?}");
                if let (Some(fault), Some((code, step))) = (fault, expected) {
                    assert_eq!(fault.code, code, "{file} {state:?}");
                    assert!(fault.remedy.contains(step), "{file} {state:?}: {fault:?}");
                    assert_eq!(fault.stops_the_start, file == "callers.json", "{fault:?}");
                }
            }
        }
    }

    #[test]
    fn a_caller_policy_with_an_unknown_tool_starts_and_names_where_the_name_stands() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("callers.json"),
            r#"{"callers": {"ana": {"tools": ["pg_nope"]}}}"#,
        )
        .unwrap();
        let fault = rule_files(folder.path()).remove(0).fault.unwrap();
        assert_eq!(fault.code, "caller_policy.unknown_tool");
        assert!(fault.what.contains("pg_nope"), "{fault:?}");
        assert!(fault.remedy.contains("tools/list"), "{fault:?}");
        assert!(!fault.stops_the_start);
    }

    #[cfg(unix)]
    #[test]
    fn every_state_of_the_profile_file_loads_or_names_the_step_that_mends_it() {
        use crate::config::profile::ProfileFile;
        use std::os::unix::fs::PermissionsExt as _;
        let good = "[profiles.local]\ndatabase = \"app\"\n";
        let unknown_key = "[profiles.local]\nnope = 1\n";
        let large = "#".repeat(crate::config::FILE_CAP_BYTES as usize + 1);
        let large = large.as_str();
        let fix = "Fix the line";
        for (text, mode, code, step) in [
            (None, 0o600, "config.unreadable", "you can read it"),
            (Some(good), 0o600, "", ""),
            (Some(good), 0o644, "config.permissions", "`chmod 600"),
            (Some("[profiles"), 0o600, "config.malformed", fix),
            (Some(unknown_key), 0o600, "config.malformed", fix),
            (Some("format = 99\n"), 0o600, "config.format", "Upgrade"),
            (Some(large), 0o600, "config.too_large", "check the path"),
        ] {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("profiles.toml");
            assert!(ProfileFile::load(&path).unwrap().is_none(), "no file yet");
            match text {
                Some(text) => {
                    std::fs::write(&path, text).unwrap();
                    let permissions = std::fs::Permissions::from_mode(mode);
                    std::fs::set_permissions(&path, permissions).unwrap();
                }
                None => std::os::unix::fs::symlink(folder.path().join("gone"), &path).unwrap(),
            }
            match ProfileFile::load(&path) {
                Ok(loaded) => assert!(loaded.is_some() && code.is_empty(), "{mode:o} {code}"),
                Err(refused) => {
                    assert_eq!(refused.id().as_str(), code, "{refused}");
                    assert!(refused.remedy().contains(step), "{}", refused.remedy());
                }
            }
        }
    }
}
