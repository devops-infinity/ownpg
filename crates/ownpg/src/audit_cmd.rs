use std::io::{BufRead, BufReader};
use std::path::Path;

use ownpg_core::audit::rfc3339_instant;
use ownpg_core::{Error, ExitClass, Result};

use crate::cli::ExportArgs;
use crate::output::{page, show, show_raw, tell};
use crate::ui::{Check, Page, Report, Row, Section, Status};

const TIMESTAMP_FIELD: &str = "timestamp";

fn open(path: &Path) -> Result<std::fs::File> {
    std::fs::File::open(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })
}

pub(crate) fn verify(path: &Path) -> Result<ExitClass> {
    drop(open(path)?);
    match ownpg_core::audit::verify_chain(path) {
        Ok(line_count) => {
            let mut page = page();
            page.report(&verified(path, line_count));
            show(page)?;
            Ok(ExitClass::Success)
        }
        Err(problem) => Err(Error::AuditTampered {
            path: path.to_path_buf(),
            detail: problem,
        }),
    }
}

fn verified(path: &Path, line_count: impl std::fmt::Display) -> Report {
    let passed = |name: &str, value: String| Check {
        status: Status::Ok,
        name: name.to_owned(),
        value,
    };
    Report {
        title: format!("ownpg {} audit verify", ownpg_core::VERSION),
        sections: vec![Section {
            heading: "Audit log",
            checks: vec![
                passed("file", path.display().to_string()),
                passed("chain", format!("{line_count} chained lines verified")),
            ],
            note: String::new(),
        }],
        not_run: Vec::new(),
        not_run_reason: String::new(),
        problems: Vec::new(),
        result: Status::Ok,
    }
}

pub(crate) fn export(args: &ExportArgs) -> Result<ExitClass> {
    let kept = filter_file(&args.file, &args.since, &args.until)?;
    let record_count = kept.lines().count();
    match &args.out {
        Some(path) => {
            std::fs::write(path, kept.as_bytes()).map_err(|source| Error::ConfigUnwritable {
                path: path.clone(),
                source,
            })?;
            tell(|page| exported(page, record_count, path));
        }
        None => {
            show_raw(kept.as_bytes())?;
            if record_count == 0 {
                tell(|page| nothing_kept(page, &args.file));
            }
        }
    }
    Ok(ExitClass::Success)
}

fn exported(page: &mut Page, record_count: usize, path: &Path) {
    let noun = if record_count == 1 {
        "record"
    } else {
        "records"
    };
    page.change(
        &format!("Wrote {record_count} audit {noun}."),
        vec![Row::path("File", path)],
    );
}

fn nothing_kept(page: &mut Page, file: &Path) {
    page.change(
        "No audit record lies in that time range, so nothing was written.",
        vec![
            Row::path("File", file),
            Row::new("Next", "widen the range with --since and --until."),
        ],
    );
}

fn filter_file(file: &Path, since: &str, until: &str) -> Result<String> {
    let opened = open(file)?;
    let since = bound(since, "since")?;
    let until = bound(until, "until")?;
    let is_bounded = since.is_some() || until.is_some();
    let mut kept = String::new();
    for (position, line) in BufReader::new(opened).lines().enumerate() {
        let line = line.map_err(|source| Error::ConfigUnreadable {
            path: file.to_path_buf(),
            source,
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let keep = match timestamp_of(&line) {
            Some(timestamp) => match is_within(&timestamp, since, until) {
                Some(keep) => keep,
                None if is_bounded => {
                    return Err(Error::ConfigInvalid {
                        setting: "audit.export".to_owned(),
                        value: format!("{}:{}", file.display(), position + 1),
                        detail: format!(
                            "line {} has a timestamp that is not RFC 3339",
                            position + 1
                        ),
                    });
                }
                None => true,
            },
            None if is_bounded => {
                return Err(Error::ConfigInvalid {
                    setting: "audit.export".to_owned(),
                    value: format!("{}:{}", file.display(), position + 1),
                    detail: format!(
                        "line {} is not a JSON audit record with a string timestamp",
                        position + 1
                    ),
                });
            }
            None => true,
        };
        if keep {
            kept.push_str(&line);
            kept.push('\n');
        }
    }
    Ok(kept)
}

fn timestamp_of(line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|audit_record| {
            audit_record
                .get(TIMESTAMP_FIELD)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
}

fn bound(text: &str, name: &str) -> Result<Option<i128>> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    rfc3339_instant(text)
        .map(Some)
        .ok_or_else(|| Error::ConfigInvalid {
            setting: "audit.export".to_owned(),
            value: text.to_owned(),
            detail: format!("{name} must be an RFC 3339 timestamp"),
        })
}

fn is_within(timestamp: &str, since: Option<i128>, until: Option<i128>) -> Option<bool> {
    let moment = rfc3339_instant(timestamp)?;
    Some(since.is_none_or(|since| moment >= since) && until.is_none_or(|until| moment <= until))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn log(lines: &[&str]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        file.flush().unwrap();
        file
    }

    #[test]
    fn the_filter_keeps_the_records_inside_the_bounds_and_their_original_lines() {
        let file = log(&[
            r#"{"v":1,"timestamp":"2026-01-01T00:00:00Z","tool":"one"}"#,
            r#"{"v":1,"timestamp":"2026-02-01T00:00:00Z","tool":"two"}"#,
            r#"{"v":1,"timestamp":"2026-03-01T00:00:00Z","tool":"three"}"#,
        ]);
        let kept = filter_file(file.path(), "2026-01-15T00:00:00Z", "2026-02-15T00:00:00Z");
        assert_eq!(
            kept.unwrap(),
            "{\"v\":1,\"timestamp\":\"2026-02-01T00:00:00Z\",\"tool\":\"two\"}\n"
        );
        let all = filter_file(file.path(), "", "").unwrap();
        assert_eq!(all.lines().count(), 3);
        let late = filter_file(file.path(), "2026-03-01T00:00:00Z", "").unwrap();
        assert_eq!(late.lines().count(), 1);
        let early = filter_file(file.path(), "", "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(early.lines().count(), 1);
    }

    #[test]
    fn a_malformed_line_is_kept_only_without_a_bound() {
        let file = log(&[r#"{"v":1,"timestamp":"2026-01-01T00:00:00Z"}"#, "not json"]);
        let error = filter_file(file.path(), "2026-01-01T00:00:00Z", "").unwrap_err();
        assert_eq!(error.id().as_str(), "config.invalid");
        assert!(error.to_string().contains("line 2"), "{error}");
        let kept = filter_file(file.path(), "", "").unwrap();
        assert!(kept.contains("not json"), "{kept}");
    }
}
