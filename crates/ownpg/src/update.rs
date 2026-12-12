use std::time::Duration;

use serde_json::{Value, json};

use crate::cli::UpdateArgs;
use crate::output::emit;
use ownpg_core::error::{Error, Result};
use ownpg_core::{ExitClass, tool_specs};

const RELEASES_URL: &str =
    "https://api.github.com/repos/devops-infinity/ownpg-releases/releases/latest";
const UPGRADE: &str = "brew upgrade devops-infinity/tap/ownpg, or cargo install ownpg --locked";

pub(crate) fn run(args: &UpdateArgs) -> Result<ExitClass> {
    let url = std::env::var("OWNPG_UPDATE_URL").unwrap_or_else(|_| RELEASES_URL.to_owned());
    let latest = fetch(&url)?;
    let current = ownpg_core::VERSION.to_owned();
    let update = newer(&latest, &current);
    if args.json {
        let document = json!({
            "current": current,
            "latest": latest,
            "updateAvailable": update,
            "upgrade": UPGRADE,
        });
        let text =
            serde_json::to_string_pretty(&document).map_err(|error| Error::ProtocolFailed {
                detail: format!("the release answer could not be written: {error}"),
            })?;
        emit(|out| {
            out.write_all(text.as_bytes())?;
            out.write_all(b"\n")
        })
        .map_err(crate::output::stdout_error)?;
    } else {
        let text = if update {
            format!("current {current}\nlatest {latest}\nupdate available: {UPGRADE}\n")
        } else {
            format!("ownpg {current} is the latest release.\n")
        };
        emit(|out| out.write_all(text.as_bytes())).map_err(crate::output::stdout_error)?;
    }
    Ok(ExitClass::Success)
}

fn fetch(url: &str) -> Result<String> {
    ownpg_core::server::ensure_tls_provider();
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
    fn a_higher_release_is_an_update() {
        assert!(newer("0.2.0", "0.1.2"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.1.2", "0.1.2"));
        assert!(!newer("0.1.1", "0.1.2"));
    }
}
