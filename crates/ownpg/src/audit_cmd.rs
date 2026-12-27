use std::io::{self, BufRead, BufReader, BufWriter};
use std::path::Path;

use ownpg_core::audit::{
    TimeRange, Verified, export_records, export_to_file, rfc3339_instant, verify_chain,
};
use ownpg_core::{Error, ExitClass, Result};

use serde_json::{Value, json};

use crate::cli::{ExportArgs, OutputFormatOption};
use crate::output::{FORMAT_VERSION, error_json, page, show, show_json, stdout_error, tell};
use crate::ui::{Check, Page, Report, Row, Section, Status};

const STANDARD_STREAM: &str = "-";
const STANDARD_INPUT: &str = "standard input";

fn is_a_stream(path: &Path) -> bool {
    path.as_os_str() == STANDARD_STREAM
}

pub(crate) fn instant(text: &str) -> std::result::Result<i128, String> {
    rfc3339_instant(text)
        .ok_or_else(|| "expected an RFC 3339 time, such as 2026-12-01T00:00:00Z".to_owned())
}

pub(crate) fn verify(path: &Path, format: OutputFormatOption) -> Result<ExitClass> {
    if is_a_stream(path) {
        return Err(Error::ArgumentInvalid {
            argument: "FILE".to_owned(),
            detail: "the check also reads the checkpoint beside the log, so it needs the file and not standard input".to_owned(),
        });
    }
    let verified = verify_chain(path);
    if format == OutputFormatOption::Json {
        show_json(&as_json(path, &verified))?;
        return Ok(verified.map_or_else(|error| error.exit_class(), |_| ExitClass::Success));
    }
    let verified = verified?;
    let mut page = page();
    page.report(&report_of(path, verified));
    show(page)?;
    Ok(ExitClass::Success)
}

fn as_json(path: &Path, verified: &Result<Verified>) -> Value {
    let is_intact = match verified {
        Ok(_) => Some(true),
        Err(Error::AuditTampered { .. }) => Some(false),
        Err(_) => None,
    };
    let found = verified.as_ref().ok();
    json!({
        "format_version": FORMAT_VERSION,
        "file": path.display().to_string(),
        "is_intact": is_intact,
        "entry_count": found.map(|found| found.entry_count),
        "lines_after_checkpoint": found.map(|found| found.lines_after_checkpoint),
        "cut_off_count": found.map(|found| found.cut_off_count),
        "is_end_cut_off": found.map(|found| found.is_end_cut_off),
        "error": verified.as_ref().err().map(error_json),
    })
}

fn counted(count: usize, noun: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{ending}")
}

fn report_of(path: &Path, verified: Verified) -> Report {
    let check = |status: Status, name: &str, value: String| Check {
        status,
        name: name.to_owned(),
        value,
    };
    let mut checks = vec![
        check(Status::Ok, "file", path.display().to_string()),
        check(
            Status::Ok,
            "chain",
            format!("{} chained lines verified", verified.entry_count),
        ),
    ];
    if verified.lines_after_checkpoint > 0 {
        checks.push(check(
            Status::Ok,
            "checkpoint",
            format!(
                "the log goes on for {} after its checkpoint",
                counted(verified.lines_after_checkpoint, "line")
            ),
        ));
    }
    if verified.cut_off_count > 0 {
        checks.push(check(
            Status::Warning,
            "cut off",
            format!(
                "{} cut off by a crash, as the next start of the server recorded",
                counted(verified.cut_off_count, "line")
            ),
        ));
    }
    if verified.is_end_cut_off {
        checks.push(check(
            Status::Warning,
            "end",
            "the last line has no end: a server writes it right now, or a crash cut it off"
                .to_owned(),
        ));
    }
    let has_warning = checks.iter().any(|check| check.status == Status::Warning);
    Report {
        title: format!("ownpg {} audit verify", ownpg_core::VERSION),
        sections: vec![Section {
            heading: "Audit log",
            checks,
            note: String::new(),
        }],
        not_run: Vec::new(),
        not_run_reason: String::new(),
        problems: Vec::new(),
        result: if has_warning {
            Status::Warning
        } else {
            Status::Ok
        },
    }
}

fn records_of(log: Option<&Path>) -> Result<Box<dyn BufRead>> {
    let Some(path) = log else {
        return Ok(Box::new(io::stdin().lock()));
    };
    let file = std::fs::File::open(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(Box::new(BufReader::new(file)))
}

pub(crate) fn export(args: &ExportArgs) -> Result<ExitClass> {
    let range = TimeRange {
        since: args.since,
        until: args.until,
    };
    let log = Some(args.file.as_path()).filter(|path| !is_a_stream(path));
    let log_name = log.unwrap_or(Path::new(STANDARD_INPUT));
    let records = records_of(log)?;
    let target = args.out.as_deref().filter(|path| !is_a_stream(path));
    let exported = match target {
        Some(target) => {
            let exported = export_to_file(records, log, log_name, range, target)?;
            tell(|page| wrote(page, exported.record_count, target));
            exported
        }
        None => {
            let mut out = BufWriter::new(io::stdout().lock());
            let exported = export_records(records, log_name, range, &mut out, stdout_error)?;
            drop(out);
            if exported.record_count == 0 {
                tell(|page| nothing_kept(page, log_name));
            }
            exported
        }
    };
    if exported.is_end_cut_off {
        tell(|page| end_left_out(page, log_name));
    }
    Ok(ExitClass::Success)
}

fn wrote(page: &mut Page, record_count: usize, path: &Path) {
    page.change(
        &format!("Wrote {}.", counted(record_count, "audit record")),
        vec![Row::path("File", path)],
    );
}

fn nothing_kept(page: &mut Page, log_name: &Path) {
    page.change(
        "No audit record lies in that time range, so nothing was written.",
        vec![
            Row::path("File", log_name),
            Row::new("Next", "widen the range with --since and --until."),
        ],
    );
}

fn end_left_out(page: &mut Page, log_name: &Path) {
    page.change(
        "The last line of the log has no end yet, so it was left out.",
        vec![
            Row::path("File", log_name),
            Row::new(
                "Next",
                "run the export again when the server has written the line.",
            ),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_checked_before_a_file_is_opened() {
        assert_eq!(instant("1970-01-01T00:00:01Z"), Ok(1_000_000_000));
        for wrong in ["", "yesterday", "2026-12-01"] {
            assert!(instant(wrong).unwrap_err().contains("RFC 3339"), "{wrong}");
        }
    }

    #[test]
    fn the_check_of_a_log_needs_its_file() {
        let refused = verify(Path::new("-"), OutputFormatOption::Text).unwrap_err();
        assert_eq!(refused.id().as_str(), "argument.invalid");
        assert!(refused.to_string().contains("checkpoint"), "{refused}");
    }

    #[test]
    fn a_whole_log_reads_ok_and_a_cut_line_is_a_warning() {
        let of = |verified: Verified| {
            let report = report_of(Path::new("audit.jsonl"), verified);
            let values: Vec<String> = report
                .sections
                .iter()
                .flat_map(|section| section.checks.iter())
                .map(|check| check.value.clone())
                .collect();
            (report.result, values.join("\n"))
        };
        let (result, values) = of(Verified {
            entry_count: 2,
            lines_after_checkpoint: 1,
            ..Verified::default()
        });
        assert_eq!(result, Status::Ok);
        assert!(
            values.contains("goes on for 1 line after its checkpoint"),
            "{values}"
        );
        let (result, values) = of(Verified {
            cut_off_count: 2,
            is_end_cut_off: true,
            ..Verified::default()
        });
        assert_eq!(result, Status::Warning);
        assert!(values.contains("2 lines cut off by a crash"), "{values}");
        assert!(values.contains("has no end"), "{values}");
    }
}
