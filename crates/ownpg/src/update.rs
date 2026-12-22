use std::time::Duration;

use serde_json::{Value, json};

use crate::cli::{OutputFormatOption, UpdateArgs};
use crate::output::{page, show, show_json};
use crate::ui::{Page, Row};
use ownpg_core::error::{Error, Result};
use ownpg_core::{ExitClass, tool_specs};

const RELEASES_URL: &str =
    "https://api.github.com/repos/devops-infinity/ownpg-releases/releases/latest";
const UPGRADE_WITH_BREW: &str = "brew upgrade devops-infinity/tap/ownpg";
const UPGRADE_WITH_CARGO: &str = "cargo install ownpg --locked";

pub(crate) fn run(args: &UpdateArgs) -> Result<ExitClass> {
    let latest = fetch(RELEASES_URL)?;
    let current = ownpg_core::VERSION;
    let is_update = newer(&latest, current);
    match args.output.format {
        OutputFormatOption::Json => show_json(&json!({
            "current": current,
            "latest": latest,
            "updateAvailable": is_update,
            "upgrade": format!("{UPGRADE_WITH_BREW}, or {UPGRADE_WITH_CARGO}"),
        }))?,
        OutputFormatOption::Text => {
            let mut page = page();
            describe(&mut page, &latest, current, is_update);
            show(page)?;
        }
    }
    Ok(ExitClass::Success)
}

fn describe(page: &mut Page, latest: &str, current: &str, is_update: bool) {
    page.record(&[(
        "",
        vec![
            Row::new("Current", current),
            Row::new("Latest", latest),
            Row::new(
                "Update",
                if is_update {
                    "a newer release is available"
                } else {
                    "none, this is the latest release"
                },
            ),
        ],
    )]);
    if is_update {
        page.blank();
        page.sentence("Upgrade with the one that installed ownpg:");
        page.command(2, UPGRADE_WITH_BREW);
        page.command(2, UPGRADE_WITH_CARGO);
    }
}

fn fetch(url: &str) -> Result<String> {
    ownpg_core::connect::tls::ensure_tls_provider();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Error::UpdateCheckFailed {
            detail: format!("the runtime could not start: {error}"),
        })?;
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(format!("ownpg/{}", ownpg_core::VERSION))
            .build()
            .map_err(|error| Error::UpdateCheckFailed {
                detail: format!("the client could not be built: {error}"),
            })?;
        let release_response =
            client
                .get(url)
                .send()
                .await
                .map_err(|error| Error::UpdateCheckFailed {
                    detail: format!("the release page could not be reached: {error}"),
                })?;
        let status = release_response.status();
        if !status.is_success() {
            return Err(Error::UpdateCheckFailed {
                detail: format!("the release page answered {status}"),
            });
        }
        let body: Value =
            release_response
                .json()
                .await
                .map_err(|error| Error::UpdateCheckFailed {
                    detail: format!("the release answer could not be read: {error}"),
                })?;
        body.get("tag_name")
            .and_then(Value::as_str)
            .map(|tag| tag.trim_start_matches('v').to_owned())
            .ok_or_else(|| Error::UpdateCheckFailed {
                detail: "the release answer named no version".to_owned(),
            })
    })
}

fn newer(latest: &str, current: &str) -> bool {
    match (
        tool_specs::version_triple(latest),
        tool_specs::version_triple(current),
    ) {
        (Some(latest), Some(current)) => latest > current,
        _ => latest != current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_names_one_command_per_line_and_the_latest_release_names_none() {
        let mut page = Page::new(Some(80));
        describe(&mut page, "9.0.0", "3.0.0", true);
        assert_eq!(
            page.finish(),
            "Current:  3.0.0\nLatest:   9.0.0\nUpdate:   a newer release is available\n\nUpgrade with the one that installed ownpg:\n  brew upgrade devops-infinity/tap/ownpg\n  cargo install ownpg --locked\n"
        );
        let mut page = Page::new(Some(80));
        describe(&mut page, "3.0.0", "3.0.0", false);
        assert!(!page.finish().contains("brew"));
    }

    #[test]
    fn a_higher_release_is_an_update() {
        assert!(newer("0.2.0", "0.1.2"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.1.2", "0.1.2"));
        assert!(!newer("0.1.1", "0.1.2"));
    }
}
