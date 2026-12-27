use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;

use super::{CHAIN_START, FORMAT_VERSION, recorded_head};
use crate::error::{Error, Result};
use crate::hash::sha256_hex;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Verified {
    pub entry_count: usize,
    pub lines_after_checkpoint: usize,
    pub cut_off_count: usize,
    pub is_end_cut_off: bool,
}

#[derive(Debug)]
enum Fault {
    Broken(String),
    AnotherCheckpoint,
    NewerFormat(u64),
    Unread(std::io::Error),
}

struct CutLine {
    hash: String,
    reason: String,
}

#[derive(Default)]
struct Chain {
    checkpoint: Option<String>,
    lines_after_checkpoint: Option<usize>,
    previous: String,
    line_number: usize,
    entry_count: usize,
    cut_off_count: usize,
    has_started: bool,
    cut_line: Option<CutLine>,
}

fn text_of<'a>(line: &'a Value, name: &str) -> Option<&'a str> {
    line.get(name).and_then(Value::as_str)
}

fn opens_a_new_file(line: &Value) -> bool {
    text_of(line, "marker") == Some(CHAIN_START)
        && (line.get("rotated_from").is_some()
            || line.get("resumed").and_then(Value::as_bool) == Some(true))
}

impl Chain {
    fn broken(&self, reason: &str) -> Fault {
        Fault::Broken(format!("line {}: {reason}", self.line_number))
    }

    fn take(&mut self, bytes: &[u8]) -> std::result::Result<(), Fault> {
        self.line_number = self.line_number.saturating_add(1);
        let hash = sha256_hex(bytes);
        let line: Value = match serde_json::from_slice(bytes) {
            Ok(line) => line,
            Err(error) => return self.keep_the_cut_line(hash, &error.to_string()),
        };
        self.settle_the_cut_line(&line)?;
        let version = line
            .get("v")
            .and_then(Value::as_u64)
            .ok_or_else(|| self.broken("the format version `v` is missing"))?;
        if version > u64::from(FORMAT_VERSION) {
            return Err(Fault::NewerFormat(version));
        }
        self.check_the_link(&line)?;
        self.has_started = true;
        self.previous = hash;
        if line.get("marker").is_none() {
            self.entry_count = self.entry_count.saturating_add(1);
        }
        if self.checkpoint.as_ref() == Some(&self.previous) {
            self.lines_after_checkpoint = Some(0);
        } else if let Some(count) = &mut self.lines_after_checkpoint {
            *count = count.saturating_add(1);
        }
        Ok(())
    }

    fn keep_the_cut_line(&mut self, hash: String, reason: &str) -> std::result::Result<(), Fault> {
        if let Some(earlier) = self.cut_line.take() {
            return Err(Fault::Broken(earlier.reason));
        }
        self.cut_line = Some(CutLine {
            hash,
            reason: format!("line {}: {reason}", self.line_number),
        });
        Ok(())
    }

    fn settle_the_cut_line(&mut self, next: &Value) -> std::result::Result<(), Fault> {
        let Some(cut_line) = self.cut_line.take() else {
            return Ok(());
        };
        let is_recorded = text_of(next, "marker") == Some(CHAIN_START)
            && text_of(next, "cut_off") == Some(cut_line.hash.as_str());
        if !is_recorded {
            return Err(Fault::Broken(cut_line.reason));
        }
        self.cut_off_count = self.cut_off_count.saturating_add(1);
        Ok(())
    }

    fn check_the_link(&self, line: &Value) -> std::result::Result<(), Fault> {
        let recorded = text_of(line, "prev").ok_or_else(|| self.broken("`prev` is missing"))?;
        let marker = text_of(line, "marker");
        let is_new_file = opens_a_new_file(line);
        let trouble = if !self.has_started && marker != Some(CHAIN_START) {
            "the file does not open with a chain-start marker, so its head may be missing"
        } else if !self.has_started && !recorded.is_empty() && !is_new_file {
            "the chain-start marker links to a line that is not in this file, so its head may be missing"
        } else if !self.has_started {
            return Ok(());
        } else if is_new_file {
            "a marker that opens a new file appears in the middle of this one"
        } else if recorded == self.previous {
            return Ok(());
        } else if marker.is_some() {
            "the chain marker does not link to the previous line"
        } else {
            "prev does not match the previous line"
        };
        Err(self.broken(trouble))
    }

    fn finish(self, is_end_cut_off: bool) -> std::result::Result<Verified, Fault> {
        if let Some(cut_line) = self.cut_line {
            return Err(Fault::Broken(cut_line.reason));
        }
        if self.checkpoint.is_some() && self.lines_after_checkpoint.is_none() {
            return Err(Fault::AnotherCheckpoint);
        }
        Ok(Verified {
            entry_count: self.entry_count,
            lines_after_checkpoint: self.lines_after_checkpoint.unwrap_or_default(),
            cut_off_count: self.cut_off_count,
            is_end_cut_off,
        })
    }
}

fn read_through(path: &Path) -> std::result::Result<Verified, Fault> {
    let mut chain = Chain {
        checkpoint: recorded_head(path),
        ..Chain::default()
    };
    let mut reader = BufReader::new(File::open(path).map_err(Fault::Unread)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(Fault::Unread)? == 0 {
            return chain.finish(false);
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            chain.take(&line)?;
            continue;
        }
        if chain.has_started {
            return chain.finish(true);
        }
        chain.line_number = chain.line_number.saturating_add(1);
        return Err(chain.broken("the line has no newline, so it was cut off while being written"));
    }
}

pub fn verify_chain(path: &Path) -> Result<Verified> {
    let read = match read_through(path) {
        Err(Fault::AnotherCheckpoint) => read_through(path),
        read => read,
    };
    let tampered = |detail: String| Error::AuditTampered {
        path: path.to_path_buf(),
        detail,
    };
    read.map_err(|fault| match fault {
        Fault::Broken(detail) => tampered(detail),
        Fault::AnotherCheckpoint => tampered(
            "the checkpoint beside the log names a last line that is not in it, so entries were removed from the end of the log, or lost when the machine went down"
                .to_owned(),
        ),
        Fault::NewerFormat(found) => Error::ConfigFormat {
            path: path.to_path_buf(),
            found: u32::try_from(found).unwrap_or(u32::MAX),
            supported: FORMAT_VERSION,
        },
        Fault::Unread(source) => Error::ConfigUnreadable {
            path: path.to_path_buf(),
            source,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::super::head_path;
    use super::*;

    fn chained(names: &[&str]) -> Vec<String> {
        let mut lines = vec![r#"{"v":1,"marker":"chain-start","prev":""}"#.to_owned()];
        for name in names {
            let previous = sha256_hex(lines.last().unwrap().as_bytes());
            lines.push(format!(r#"{{"v":1,"tool":"{name}","prev":"{previous}"}}"#));
        }
        lines
    }

    struct Log {
        _folder: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    fn log(text: &str, checkpoint: Option<&str>) -> Log {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("audit.jsonl");
        std::fs::write(&path, text).unwrap();
        if let Some(line) = checkpoint {
            let body = format!(r#"{{"v":1,"last":"{}"}}"#, sha256_hex(line.as_bytes()));
            std::fs::write(head_path(&path), body).unwrap();
        }
        Log {
            _folder: folder,
            path,
        }
    }

    fn whole(lines: &[String]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    #[test]
    fn a_log_that_goes_on_after_its_checkpoint_is_whole_and_a_shorter_one_is_not() {
        let lines = chained(&["a", "b", "c"]);
        for (place, line) in lines.iter().enumerate() {
            let log = log(&whole(&lines), Some(line));
            let verified = verify_chain(&log.path).unwrap();
            assert_eq!(verified.entry_count, 3);
            assert_eq!(verified.lines_after_checkpoint, lines.len() - 1 - place);
        }
        let shorter = log(&whole(&lines[..3]), Some(&lines[3]));
        let refused = verify_chain(&shorter.path).unwrap_err();
        assert_eq!(refused.id().as_str(), "audit.tampered");
        assert!(refused.to_string().contains("removed from the end"));
    }

    #[test]
    fn a_last_line_that_is_still_being_written_is_named_and_accuses_nobody() {
        let lines = chained(&["a", "b"]);
        let text = format!("{}{{\"v\":1,\"to", whole(&lines));
        let being_written = log(&text, Some(&lines[2]));
        let verified = verify_chain(&being_written.path).unwrap();
        assert!(verified.is_end_cut_off);
        assert_eq!(verified.entry_count, 2);
        let cut_by_hand = log(&text, Some("a line that is gone"));
        assert!(verify_chain(&cut_by_hand.path).is_err());
    }

    #[test]
    fn a_damaged_line_counts_as_cut_off_only_when_the_next_marker_records_it() {
        let lines = chained(&["a"]);
        let cut = r#"{"v":1,"tool":"b"#;
        let previous = sha256_hex(lines[1].as_bytes());
        let marker = |hash: &str| {
            format!(r#"{{"v":1,"marker":"chain-start","cut_off":"{hash}","prev":"{previous}"}}"#)
        };
        let text = |hash: &str| format!("{}{cut}\n{}\n", whole(&lines), marker(hash));
        let recorded = log(&text(&sha256_hex(cut.as_bytes())), None);
        assert_eq!(verify_chain(&recorded.path).unwrap().cut_off_count, 1);
        for text in [
            text("another hash"),
            format!("{}{cut}\n", whole(&lines)),
            format!("{}{cut}\n{cut}\n", whole(&lines)),
        ] {
            let refused = verify_chain(&log(&text, None).path).unwrap_err();
            assert!(refused.to_string().contains("line 3"), "{refused}");
        }
    }

    #[test]
    fn a_newer_format_and_a_file_that_cannot_be_read_are_no_sign_of_tampering() {
        let newer = log("{\"v\":9,\"marker\":\"chain-start\",\"prev\":\"\"}\n", None);
        let refused = verify_chain(&newer.path).unwrap_err();
        assert_eq!(refused.id().as_str(), "config.format");
        assert!(refused.remedy().contains("Upgrade OwnPG"), "{refused}");
        let gone = verify_chain(&newer.path.with_file_name("gone.jsonl")).unwrap_err();
        assert_eq!(gone.id().as_str(), "config.unreadable");
    }
}
