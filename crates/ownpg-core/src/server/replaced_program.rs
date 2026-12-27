use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Weak;
use std::time::Duration;

use crate::notices::{NoticeBoard, PROGRAM};
use crate::watched_file::Stamp;

const LOOK_EVERY: Duration = Duration::from_secs(5);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_TRIES: u32 = 3;

#[derive(Debug, Clone)]
pub struct ProgramFile {
    path: PathBuf,
    stamp: Stamp,
    version_line: String,
}

impl ProgramFile {
    #[must_use]
    pub fn of_this_process(version_line: &str) -> Option<Self> {
        std::env::current_exe()
            .ok()
            .map(|path| Self::at(path, version_line))
    }

    #[must_use]
    pub fn at(path: PathBuf, version_line: &str) -> Self {
        Self {
            stamp: Stamp::of(&path),
            path,
            version_line: version_line.to_owned(),
        }
    }
}

async fn version_of(path: &Path) -> Result<String, String> {
    let output = tokio::process::Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(VERSION_TIMEOUT, output)
        .await
        .map_err(|_| "it did not answer in time".to_owned())?
        .map_err(|error| error.to_string())?;
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() && !line.is_empty() {
        Ok(line.strip_prefix("ownpg ").unwrap_or(&line).to_owned())
    } else {
        Err(format!("it ended with {}", output.status))
    }
}

pub(super) async fn watch(program: ProgramFile, notices: Weak<NoticeBoard>) {
    look_again_after(LOOK_EVERY, program, notices).await;
}

async fn look_again_after(pause: Duration, program: ProgramFile, notices: Weak<NoticeBoard>) {
    let mut known = program.stamp;
    let mut tries = 0;
    let own = &program.version_line;
    loop {
        tokio::time::sleep(pause).await;
        let stamp = Stamp::of(&program.path);
        if stamp == known || !stamp.is_present() {
            continue;
        }
        let found = version_of(&program.path).await;
        tries += 1;
        if found.is_err() && tries < VERSION_TRIES {
            continue;
        }
        known = stamp;
        tries = 0;
        let Some(notices) = notices.upgrade() else {
            return;
        };
        match found {
            Ok(version) if version == *own => {
                notices.recovered(&PROGRAM, "the installed program is the version that runs");
            }
            Ok(version) => notices.failing(PROGRAM.report(&format!(
                "another version of OwnPG is installed, {version}, and this server still runs {own}"
            ))),
            Err(cause) => notices.failing(
                PROGRAM
                    .report(&format!(
                        "the program file of this server was replaced, and the server still runs {own}"
                    ))
                    .because(&format!("the version of the new file could not be read, {cause}")),
            ),
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn install(path: &Path, version_line: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let staged = path.with_extension("new");
        std::fs::write(&staged, format!("#!/bin/sh\necho 'ownpg {version_line}'\n")).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(staged, path).unwrap();
    }

    async fn news(notices: &NoticeBoard) -> Vec<crate::notices::Problem> {
        for _ in 0..200 {
            if notices.has_news_for("ana") {
                return notices.take_news_for("ana", &[]);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Vec::new()
    }

    #[tokio::test]
    async fn another_version_in_the_place_of_the_program_is_told_and_the_same_one_is_not() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("ownpg");
        install(&path, "5.0.0 (commit a, built b)");
        let program = ProgramFile::at(path.clone(), "5.0.0 (commit a, built b)");
        let notices = Arc::new(NoticeBoard::in_memory());
        let watcher = tokio::spawn(look_again_after(
            Duration::from_millis(20),
            program,
            Arc::downgrade(&notices),
        ));
        install(&path, "5.0.0 (commit a, built b)");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!notices.has_news_for("ana"), "the same version is no news");
        install(&path, "6.0.0 (commit c, built d)");
        let told = news(&notices).await;
        assert_eq!(told[0].code, "program.replaced");
        assert!(
            told[0].message.contains("6.0.0 (commit c, built d)"),
            "{told:?}"
        );
        assert!(told[0].remedy.contains("/mcp"), "{told:?}");
        install(&path, "5.0.0 (commit a, built b)");
        assert!(!news(&notices).await[0].is_open);
        watcher.abort();
    }

    #[tokio::test]
    async fn over_http_the_operator_restarts_the_server_and_no_reconnect_is_offered() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("ownpg");
        install(&path, "5.0.0 (commit a, built b)");
        let program = ProgramFile::at(path.clone(), "5.0.0 (commit a, built b)");
        let notices = Arc::new(NoticeBoard::in_memory());
        notices.serve_over_http();
        let watcher = tokio::spawn(look_again_after(
            Duration::from_millis(20),
            program,
            Arc::downgrade(&notices),
        ));
        install(&path, "6.0.0 (commit c, built d)");
        let told = news(&notices).await;
        assert!(
            told[0].remedy.contains("restarts `ownpg serve --http`"),
            "{told:?}"
        );
        assert!(!told[0].remedy.contains("/mcp"), "{told:?}");
        watcher.abort();
    }
}
