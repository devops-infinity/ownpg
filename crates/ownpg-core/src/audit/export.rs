use std::fs::{self, File};
use std::io::{BufRead, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{CHAIN_START, head_path, rfc3339_instant};
use crate::error::{Error, Result};
use crate::hash::sha256_hex;

const TEMPORARY_PREFIX: &str = ".ownpg-";
const OUT: &str = "--out";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimeRange {
    pub since: Option<i128>,
    pub until: Option<i128>,
}

impl TimeRange {
    const fn is_open(&self) -> bool {
        self.since.is_none() && self.until.is_none()
    }

    fn holds(&self, moment: i128) -> bool {
        self.since.is_none_or(|since| moment >= since)
            && self.until.is_none_or(|until| moment <= until)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Exported {
    pub record_count: usize,
    pub is_end_cut_off: bool,
}

struct AuditLine {
    moment: i128,
    records_the_cut: Option<String>,
}

fn read_line(bytes: &[u8]) -> Option<AuditLine> {
    let line: Value = serde_json::from_slice(bytes).ok()?;
    let text = |name: &str| line.get(name).and_then(Value::as_str);
    Some(AuditLine {
        moment: rfc3339_instant(text("timestamp")?)?,
        records_the_cut: text("cut_off")
            .filter(|_| text("marker") == Some(CHAIN_START))
            .map(str::to_owned),
    })
}

struct Export<'a, Out: Write> {
    log: &'a Path,
    range: TimeRange,
    out: &'a mut Out,
    cut_line: Option<(usize, Vec<u8>)>,
    exported: Exported,
}

impl<Out: Write> Export<'_, Out> {
    fn damaged(&self, line_number: usize) -> Error {
        Error::AuditTampered {
            path: self.log.to_path_buf(),
            detail: format!(
                "line {line_number} is no JSON audit record with an RFC 3339 `timestamp`, so no time range can place it; `ownpg audit verify FILE` checks the whole log, and an export without --since and --until keeps every line"
            ),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.out.write_all(bytes)?;
        self.out.write_all(b"\n")?;
        self.exported.record_count = self.exported.record_count.saturating_add(1);
        Ok(())
    }

    fn take(&mut self, line_number: usize, bytes: &[u8], is_whole: bool) -> Result<Taken> {
        if self.range.is_open() {
            return Ok(Taken::Keep);
        }
        let Some(line) = read_line(bytes) else {
            if let Some((earlier, _)) = &self.cut_line {
                return Err(self.damaged(*earlier));
            }
            if is_whole {
                self.cut_line = Some((line_number, bytes.to_vec()));
            } else {
                self.exported.is_end_cut_off = true;
            }
            return Ok(Taken::Leave);
        };
        let is_kept = self.range.holds(line.moment);
        let Some((earlier, cut_line)) = self.cut_line.take() else {
            return Ok(if is_kept { Taken::Keep } else { Taken::Leave });
        };
        if line.records_the_cut != Some(sha256_hex(&cut_line)) {
            return Err(self.damaged(earlier));
        }
        Ok(if is_kept {
            Taken::KeepBoth(cut_line)
        } else {
            Taken::Leave
        })
    }
}

enum Taken {
    Keep,
    KeepBoth(Vec<u8>),
    Leave,
}

pub fn export_records(
    mut log: impl BufRead,
    log_name: &Path,
    range: TimeRange,
    out: &mut impl Write,
    unwritable: impl Fn(std::io::Error) -> Error,
) -> Result<Exported> {
    let mut export = Export {
        log: log_name,
        range,
        out,
        cut_line: None,
        exported: Exported::default(),
    };
    let mut line = Vec::new();
    let mut line_number = 0_usize;
    loop {
        line.clear();
        let length =
            log.read_until(b'\n', &mut line)
                .map_err(|source| Error::ConfigUnreadable {
                    path: log_name.to_path_buf(),
                    source,
                })?;
        if length == 0 {
            break;
        }
        line_number = line_number.saturating_add(1);
        let is_whole = line.last() == Some(&b'\n');
        if is_whole {
            line.pop();
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let written = match export.take(line_number, &line, is_whole)? {
            Taken::Leave => Ok(()),
            Taken::Keep => export.write(&line),
            Taken::KeepBoth(cut_line) => export.write(&cut_line).and_then(|()| export.write(&line)),
        };
        match written {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::BrokenPipe => return Ok(export.exported),
            Err(error) => return Err(unwritable(error)),
        }
    }
    if let Some((earlier, _)) = &export.cut_line {
        return Err(export.damaged(*earlier));
    }
    match export.out.flush() {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => Err(unwritable(error)),
        _ => Ok(export.exported),
    }
}

fn is_same_file(left: &Path, right: &Path) -> bool {
    if let (Ok(left), Ok(right)) = (fs::canonicalize(left), fs::canonicalize(right))
        && left == right
    {
        return true;
    }
    is_same_place_on_disk(left, right)
}

#[cfg(unix)]
fn is_same_place_on_disk(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (fs::metadata(left), fs::metadata(right)) {
        (Ok(left), Ok(right)) => left.dev() == right.dev() && left.ino() == right.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_same_place_on_disk(_left: &Path, _right: &Path) -> bool {
    false
}

fn is_held_by_a_server(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

fn refuse_an_audit_log(log: Option<&Path>, target: &Path, real_target: &Path) -> Result<()> {
    let refused = |detail: &str| {
        Err(Error::ArgumentInvalid {
            argument: OUT.to_owned(),
            detail: detail.to_owned(),
        })
    };
    if log.is_some_and(|log| is_same_file(log, target)) {
        return refused(
            "it is the audit log that --file reads, and the export would replace it; name another file",
        );
    }
    if head_path(real_target).exists() || is_held_by_a_server(real_target) {
        return refused(
            "an audit log of OwnPG lies there, and the export would replace it; name another file",
        );
    }
    Ok(())
}

pub fn export_to_file(
    records: impl BufRead,
    log: Option<&Path>,
    log_name: &Path,
    range: TimeRange,
    target: &Path,
) -> Result<Exported> {
    let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
        path: target.to_path_buf(),
        source,
    };
    let real_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let is_a_file = match fs::metadata(&real_target) {
        Ok(found) if found.is_dir() => {
            return Err(unwritable(ErrorKind::IsADirectory.into()));
        }
        Ok(found) => found.is_file(),
        Err(_) => true,
    };
    if !is_a_file {
        let device = fs::OpenOptions::new()
            .write(true)
            .open(&real_target)
            .map_err(unwritable)?;
        return export_records(
            records,
            log_name,
            range,
            &mut BufWriter::new(device),
            unwritable,
        );
    }
    refuse_an_audit_log(log, target, &real_target)?;
    let folder = real_target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let temporary = tempfile::Builder::new()
        .prefix(TEMPORARY_PREFIX)
        .tempfile_in(&folder)
        .map_err(unwritable)?;
    let exported = export_records(
        records,
        log_name,
        range,
        &mut BufWriter::new(temporary.as_file()),
        unwritable,
    )?;
    temporary.as_file().sync_all().map_err(unwritable)?;
    temporary
        .persist(&real_target)
        .map_err(|error| unwritable(error.error))?;
    crate::config::profile::sync_directory(&folder);
    Ok(exported)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = r#"{"v":1,"timestamp":"2026-01-01T00:00:00Z","tool":"one"}"#;
    const TWO: &str = r#"{"v":1,"timestamp":"2026-02-01T00:00:00Z","tool":"two"}"#;
    const THREE: &str = r#"{"v":1,"timestamp":"2026-03-01T00:00:00Z","tool":"three"}"#;

    fn range(since: &str, until: &str) -> TimeRange {
        TimeRange {
            since: rfc3339_instant(since),
            until: rfc3339_instant(until),
        }
    }

    fn export(text: &str, range: TimeRange) -> Result<(String, Exported)> {
        let mut out = Vec::new();
        let exported = export_records(
            text.as_bytes(),
            Path::new("audit.jsonl"),
            range,
            &mut out,
            |source| Error::OutputUnwritable {
                target: "stdout".to_owned(),
                source,
            },
        )?;
        Ok((String::from_utf8(out).unwrap(), exported))
    }

    #[test]
    fn the_range_keeps_the_records_inside_it_and_their_original_lines() {
        let log = format!("{ONE}\n{TWO}\n\n{THREE}\n");
        let kept = |since: &str, until: &str| export(&log, range(since, until)).unwrap().0;
        assert_eq!(
            kept("2026-01-15T00:00:00Z", "2026-02-15T00:00:00Z"),
            format!("{TWO}\n")
        );
        assert_eq!(kept("", "").lines().count(), 3);
        assert_eq!(kept("2026-03-01T00:00:00Z", "").lines().count(), 1);
        assert_eq!(kept("", "2026-01-01T00:00:00Z").lines().count(), 1);
    }

    #[test]
    fn a_damaged_line_is_named_with_its_place_and_kept_only_without_a_range() {
        let log = format!("{ONE}\nnot json\n{TWO}\n");
        let january = range("2026-01-01T00:00:00Z", "");
        for text in [log.clone(), format!("{ONE}\nnot json\n")] {
            let refused = export(&text, january).unwrap_err();
            assert_eq!(refused.id().as_str(), "audit.tampered");
            assert!(refused.to_string().contains("line 2"), "{refused}");
            assert!(
                refused.to_string().contains("ownpg audit verify"),
                "{refused}"
            );
        }
        let (kept, exported) = export(&log, TimeRange::default()).unwrap();
        assert!(kept.contains("not json"), "{kept}");
        assert_eq!(exported.record_count, 3);
    }

    #[test]
    fn a_line_cut_off_by_a_crash_stops_no_export() {
        let cut = r#"{"v":1,"tim"#;
        let marker = format!(
            r#"{{"v":1,"timestamp":"2026-02-02T00:00:00Z","marker":"chain-start","cut_off":"{}","prev":""}}"#,
            sha256_hex(cut.as_bytes())
        );
        let log = format!("{ONE}\n{cut}\n{marker}\n{THREE}\n{cut}");
        let (kept, exported) = export(&log, range("2026-02-01T00:00:00Z", "")).unwrap();
        assert_eq!(kept, format!("{cut}\n{marker}\n{THREE}\n"));
        assert!(exported.is_end_cut_off);
        let (kept, _) = export(&log, range("2026-02-15T00:00:00Z", "")).unwrap();
        assert_eq!(kept, format!("{THREE}\n"));
    }

    #[test]
    fn a_reader_that_leaves_ends_the_export_and_a_full_disk_is_an_error() {
        struct Broken(ErrorKind);
        impl Write for Broken {
            fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let run = |kind: ErrorKind| {
            export_records(
                ONE.as_bytes(),
                Path::new("audit.jsonl"),
                TimeRange::default(),
                &mut Broken(kind),
                |source| Error::OutputUnwritable {
                    target: "stdout".to_owned(),
                    source,
                },
            )
        };
        assert!(run(ErrorKind::BrokenPipe).is_ok());
        assert!(run(ErrorKind::StorageFull).is_err());
    }

    fn to_file(log: &Path, target: &Path) -> Result<Exported> {
        let records = std::io::BufReader::new(File::open(log).unwrap());
        export_to_file(records, Some(log), log, TimeRange::default(), target)
    }

    #[test]
    fn an_export_never_replaces_an_audit_log() {
        let folder = tempfile::tempdir().unwrap();
        let place = |name: &str| folder.path().join(name);
        let (log, live) = (place("audit.jsonl.1700000000"), place("audit.jsonl"));
        std::fs::write(&log, format!("{ONE}\n")).unwrap();
        std::fs::write(&live, format!("{TWO}\n")).unwrap();
        std::fs::write(head_path(&live), "{}").unwrap();
        let mut targets = vec![
            log.clone(),
            live.clone(),
            folder.path().join("./audit.jsonl"),
        ];
        let held = place("held.jsonl");
        std::fs::write(&held, format!("{THREE}\n")).unwrap();
        let holder = fs::OpenOptions::new().append(true).open(&held).unwrap();
        holder.try_lock().unwrap();
        targets.push(held.clone());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&log, place("link")).unwrap();
            std::fs::hard_link(&log, place("twin")).unwrap();
            targets.extend([place("link"), place("twin")]);
        }
        for target in targets {
            let refused = to_file(&log, &target).unwrap_err();
            assert_eq!(refused.id().as_str(), "argument.invalid");
            assert!(refused.to_string().contains("audit log"), "{refused}");
        }
        for (path, line) in [(&log, ONE), (&live, TWO), (&held, THREE)] {
            assert_eq!(std::fs::read_to_string(path).unwrap(), format!("{line}\n"));
        }
    }

    #[test]
    fn an_export_is_for_its_owner_and_replaces_an_earlier_one_whole() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("audit.jsonl");
        let target = folder.path().join("kept.jsonl");
        std::fs::write(&log, format!("{ONE}\n{TWO}\n")).unwrap();
        std::fs::write(
            &target,
            "an earlier export that is much longer\n".repeat(20),
        )
        .unwrap();
        assert_eq!(to_file(&log, &target).unwrap().record_count, 2);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("{ONE}\n{TWO}\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(
                to_file(&log, Path::new("/dev/null")).unwrap().record_count,
                2
            );
        }
        let nowhere = folder.path().join("missing/kept.jsonl");
        assert!(to_file(&log, &nowhere).is_err());
        assert!(to_file(&log, folder.path()).is_err());
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
    }
}
