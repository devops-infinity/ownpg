use super::history::RecordState;
use crate::error::{Error, Result};

pub(super) const RUN_AGAIN: &str = "run_again";
pub(super) const MARK_APPLIED: &str = "mark_applied";
pub(super) const MARK_UNDONE: &str = "mark_undone";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CutOff {
    Unsaid,
    RunAgain,
    MarkOnly,
}

pub(super) fn cut_off_choice(text: &str, mark: &str) -> Result<CutOff> {
    match text.trim() {
        "" => Ok(CutOff::Unsaid),
        RUN_AGAIN => Ok(CutOff::RunAgain),
        word if word == mark => Ok(CutOff::MarkOnly),
        word => Err(Error::ArgumentInvalid {
            argument: "unfinished".to_owned(),
            detail: format!("`{word}` is not {RUN_AGAIN} or {mark}"),
        }),
    }
}

pub(super) fn unfinished_text(
    version: &str,
    state: RecordState,
    started_at: Option<&str>,
) -> String {
    let since = started_at
        .map(|time| format!(" at {time}"))
        .unwrap_or_default();
    let (work, ways) = match state {
        RecordState::Applied => {
            return format!("`{version}` is applied, and nothing of it is unfinished");
        }
        RecordState::Applying => (
            "an apply",
            format!(
                "send pg_migration_apply with `unfinished: {RUN_AGAIN}` to run the file from its start, or with `unfinished: {MARK_APPLIED}` when all of it is there"
            ),
        ),
        RecordState::Undoing => (
            "an undo",
            format!(
                "send pg_migration_undo with `unfinished: {RUN_AGAIN}` to run the undo file from its start, or with `unfinished: {MARK_UNDONE}` when all of it is undone"
            ),
        ),
    };
    format!(
        "{work} of `{version}` started{since} and never finished, so part of its file can have taken effect. Its call still runs, or it was cut off; pg_activity shows what runs. When nothing of it runs any more, compare the schema with the file, then {ways}"
    )
}

pub(super) struct Rollback<'a> {
    pub(super) version: &'a str,
    pub(super) is_undo: bool,
    pub(super) sqlstate: &'a str,
    pub(super) is_done_by_another: bool,
    pub(super) has_approval: bool,
}

pub(super) fn after_a_rollback(rollback: &Rollback<'_>) -> String {
    let Rollback {
        version,
        is_undo,
        sqlstate,
        is_done_by_another,
        has_approval,
    } = *rollback;
    let work = if is_undo { "the undo of " } else { "" };
    let start = format!("{work}`{version}` ran in one transaction, so nothing of it took effect");
    if is_done_by_another {
        let done = if is_undo { "undid" } else { "applied" };
        return format!(
            "{start}. Another call {done} `{version}` first, so nothing is left to do; leave the file as it is."
        );
    }
    let way_on = match sqlstate {
        "55P03" | "40P01" | "40001" => {
            "the file is right, and another session was in the way. Send the same call again."
        }
        "57014" | "25P04" => {
            "it was cancelled or reached its time limit, and the file is right. When it is still wanted, send it again, with a larger `timeout_seconds` when it needs more time."
        }
        "42501" => {
            "the role of this server lacks a privilege for it. Have it granted, then send the same call again; the file can stay as it is."
        }
        "25006" => {
            "the server takes no changes now, and the file is right. Send the same call to the primary."
        }
        state
            if ["08", "53", "57", "58"]
                .iter()
                .any(|class| state.starts_with(class)) =>
        {
            "the server had no room or ended the connection, and the file is right. Send the same call again later."
        }
        _ if has_approval => {
            "correct the file, then send the call again. The edit changes its checksum, so ask for a new approval with pg_approval first."
        }
        _ => "correct the file, then send the call again.",
    };
    format!("{start}; {way_on}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rolled_back(sqlstate: &str) -> String {
        after_a_rollback(&Rollback {
            version: "0001",
            is_undo: false,
            sqlstate,
            is_done_by_another: false,
            has_approval: true,
        })
    }

    #[test]
    fn only_a_fault_of_the_file_asks_to_correct_the_file() {
        for state in [
            "55P03", "40P01", "40001", "57014", "25P04", "42501", "25006", "53100", "53300",
            "57P01", "08006",
        ] {
            let text = rolled_back(state);
            assert!(!text.contains("correct the file"), "{state}: {text}");
            assert!(
                text.contains("nothing of it took effect"),
                "{state}: {text}"
            );
        }
        for state in ["42P01", "42601", "23505", "22012"] {
            let text = rolled_back(state);
            assert!(text.contains("correct the file"), "{state}: {text}");
            assert!(text.contains("new approval"), "{state}: {text}");
        }
        assert!(rolled_back("57014").contains("timeout_seconds"));
        assert!(rolled_back("42501").contains("privilege"));
    }

    #[test]
    fn work_that_another_call_did_first_is_left_alone() {
        for (is_undo, word) in [(false, "applied `0001`"), (true, "undid `0001`")] {
            let text = after_a_rollback(&Rollback {
                version: "0001",
                is_undo,
                sqlstate: "42P07",
                is_done_by_another: true,
                has_approval: false,
            });
            assert!(text.contains(word), "{text}");
            assert!(!text.contains("correct the file"), "{text}");
        }
    }

    #[test]
    fn every_unfinished_state_names_two_ways_on() {
        for state in RecordState::ALL {
            let text = unfinished_text("0001", state, Some("2026-12-27"));
            assert_eq!(
                text.contains(RUN_AGAIN),
                !state.is_finished(),
                "{state:?}: {text}"
            );
        }
        assert!(unfinished_text("1", RecordState::Applying, None).contains(MARK_APPLIED));
        assert!(unfinished_text("1", RecordState::Undoing, None).contains(MARK_UNDONE));
    }

    #[test]
    fn the_choice_for_an_unfinished_version_is_one_that_fits_the_tool() {
        assert_eq!(cut_off_choice(" ", MARK_APPLIED).unwrap(), CutOff::Unsaid);
        assert_eq!(
            cut_off_choice("run_again", MARK_UNDONE).unwrap(),
            CutOff::RunAgain
        );
        assert_eq!(
            cut_off_choice("mark_undone", MARK_UNDONE).unwrap(),
            CutOff::MarkOnly
        );
        let refused = cut_off_choice("mark_undone", MARK_APPLIED).unwrap_err();
        assert!(refused.to_string().contains(MARK_APPLIED), "{refused}");
    }
}
