use std::io::{BufRead, BufReader};
use std::path::Path;

use ownpg_core::audit::rfc3339_instant;
use ownpg_core::{Error, ExitClass, Result};

use crate::cli::ExportArgs;
use crate::output::{emit, stdout_error};

const TIMESTAMP_FIELD: &str = "timestamp";

pub(crate) fn verify(path: &std::path::Path) -> Result<ExitClass> {
    match ownpg_core::audit::verify_chain(path) {
        Ok(line_count) => {
            emit(|out| {
                writeln!(
                    out,
                    "{}: {line_count} chained lines verified",
                    path.display()
                )
            })
            .map_err(stdout_error)?;
            Ok(ExitClass::Success)
        }
        Err(problem) => Err(Error::AuditTampered {
            path: path.to_path_buf(),
            detail: problem,
        }),
    }
}

pub(crate) fn export(args: &ExportArgs) -> Result<ExitClass> {
    let kept = filter_file(&args.file, &args.since, &args.until)?;
    match &args.out {
        Some(path) => {
            std::fs::write(path, kept.as_bytes()).map_err(|source| Error::ConfigUnwritable {
                path: path.clone(),
                source,
            })?
        }
        None => emit(|out| out.write_all(kept.as_bytes())).map_err(stdout_error)?,
    }
    Ok(ExitClass::Success)
}

fn filter_file(file: &Path, since: &str, until: &str) -> Result<String> {
    let opened = std::fs::File::open(file).map_err(|source| Error::ConfigUnreadable {
        path: file.to_path_buf(),
        source,
    })?;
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
