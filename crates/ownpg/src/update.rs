use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::cli::{GlobalArgs, OutputFormatOption, UpdateArgs};
use crate::output::{FORMAT_VERSION, page, show, show_json, waiting_for};
use crate::ui::{Page, Row};
use ownpg_core::error::{Error, Result};
use ownpg_core::{ExitClass, tool_specs};

const RELEASES_URL: &str =
    "https://api.github.com/repos/devops-infinity/ownpg-releases/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/devops-infinity/ownpg-releases/releases";
const LIMIT: Duration = Duration::from_secs(15);
const BODY_CAP: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Way {
    name: &'static str,
    command: &'static str,
}

const HOMEBREW: Way = Way {
    name: "Homebrew",
    command: "brew upgrade devops-infinity/tap/ownpg",
};
const NPM: Way = Way {
    name: "npm",
    command: "npm install -g @devops-infinity/ownpg@latest",
};
const CARGO: Way = Way {
    name: "cargo",
    command: "cargo install ownpg --locked",
};
const INSTALLER: Way = Way {
    name: "the installer of the release",
    command: if cfg!(windows) {
        "irm https://github.com/devops-infinity/ownpg-releases/releases/latest/download/ownpg-installer.ps1 | iex"
    } else {
        "curl --proto '=https' --tlsv1.2 -LsSf https://github.com/devops-infinity/ownpg-releases/releases/latest/download/ownpg-installer.sh | sh"
    },
};
const CHECKOUT: Way = Way {
    name: "a checkout of the repository, in its folder",
    command: "git pull && scripts/install.sh",
};
const CONTAINER: Way = Way {
    name: "the container image",
    command: "docker pull ghcr.io/devops-infinity/ownpg:latest",
};

fn ways_for(program: Option<&Path>) -> Vec<Way> {
    let has_folder = |wanted: &str| {
        program.is_some_and(|path| path.components().any(|part| part.as_os_str() == wanted))
    };
    if has_folder("node_modules") {
        vec![NPM]
    } else if has_folder("Cellar") {
        vec![HOMEBREW]
    } else if has_folder(".cargo") {
        vec![CARGO, INSTALLER]
    } else {
        vec![CHECKOUT, CONTAINER, INSTALLER, CARGO, HOMEBREW, NPM]
    }
}

fn own_program() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

pub(crate) fn run(global: &GlobalArgs, args: &UpdateArgs) -> Result<ExitClass> {
    let waiting = waiting_for(
        global,
        format!(
            "Waiting for the release page, for up to {} seconds.",
            LIMIT.as_secs()
        ),
    );
    let latest = fetch(RELEASES_URL, LIMIT);
    drop(waiting);
    let latest = latest?;
    let current = ownpg_core::VERSION;
    let program = own_program();
    let ways = ways_for(program.as_deref());
    match args.output.format {
        OutputFormatOption::Json => show_json(&as_json(&latest, current, &ways))?,
        OutputFormatOption::Text => {
            let mut page = page();
            describe(&mut page, &latest, current, program.as_deref(), &ways);
            show(page)?;
        }
    }
    Ok(ExitClass::Success)
}

fn as_json(latest: &str, current: &str, ways: &[Way]) -> Value {
    let commands: Vec<&str> = ways.iter().map(|way| way.command).collect();
    json!({
        "format_version": FORMAT_VERSION,
        "current": current,
        "latest": latest,
        "is_update_available": newer(latest, current),
        "upgrade": commands.join(", or "),
    })
}

fn describe(page: &mut Page, latest: &str, current: &str, program: Option<&Path>, ways: &[Way]) {
    let is_update = newer(latest, current);
    page.record(&[(
        "",
        vec![
            Row::new("Current", current),
            Row::new("Latest", latest),
            Row::new(
                "Update",
                if is_update {
                    "a newer release is available"
                } else if newer(current, latest) {
                    "none, this program is newer than the latest release"
                } else {
                    "none, this is the latest release"
                },
            ),
        ],
    )]);
    if !is_update {
        return;
    }
    page.blank();
    if let [way] = ways {
        page.sentence(&format!("{} installed this program, so run:", way.name));
        page.command(2, way.command);
    } else {
        let place = program.map_or_else(String::new, |path| format!(" ({})", path.display()));
        page.sentence(&format!(
            "Upgrade in the way that installed this program{place}:"
        ));
        for way in ways {
            page.sentence(&format!("With {}:", way.name));
            page.command(2, way.command);
        }
    }
    page.sentence(&format!(
        "A server that runs now stays at its version until its client connects anew. Changes: {RELEASES_PAGE}"
    ));
}

fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

fn failed(detail: String) -> Error {
    Error::UpdateCheckFailed { detail }
}

fn fetch(url: &str, limit: Duration) -> Result<String> {
    ownpg_core::connect::tls::ensure_tls_provider();
    ownpg_core::server::http::announce_proxy("update check");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failed(format!("the runtime could not start: {error}")))?;
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(limit)
            .user_agent(format!("ownpg/{}", ownpg_core::VERSION))
            .build()
            .map_err(|error| {
                failed(format!(
                    "the client could not be built: {}",
                    with_causes(&error)
                ))
            })?;
        let mut release_response = client.get(url).send().await.map_err(|error| {
            failed(format!(
                "the release page could not be reached: {}",
                with_causes(&error)
            ))
        })?;
        let status = release_response.status();
        if matches!(status.as_u16(), 403 | 429) {
            return Err(failed(format!(
                "GitHub limits the requests from this network now (it answered {status}), so ask again in an hour, or look at {RELEASES_PAGE}"
            )));
        }
        if !status.is_success() {
            return Err(failed(format!("the release page answered {status}")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = release_response.chunk().await.map_err(|error| {
            failed(format!(
                "the release answer could not be read: {}",
                with_causes(&error)
            ))
        })? {
            if body.len().saturating_add(chunk.len()) > BODY_CAP {
                return Err(failed(format!(
                    "the release answer is larger than {BODY_CAP} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        let release: Value = serde_json::from_slice(&body)
            .map_err(|error| failed(format!("the release answer is no JSON: {error}")))?;
        release
            .get("tag_name")
            .and_then(Value::as_str)
            .map(|tag| tag.trim_start_matches('v').to_owned())
            .ok_or_else(|| failed("the release answer named no version".to_owned()))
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

    fn described(latest: &str, current: &str, ways: &[Way]) -> String {
        let mut page = Page::new(Some(200));
        describe(
            &mut page,
            latest,
            current,
            Some(Path::new("/opt/bin/ownpg")),
            ways,
        );
        page.finish()
    }

    #[test]
    fn an_update_names_the_way_of_this_install_and_the_latest_release_names_none() {
        let known = described("9.0.0", "3.0.0", &[NPM]);
        assert!(
            known.starts_with(
                "Current:  3.0.0\nLatest:   9.0.0\nUpdate:   a newer release is available\n\nnpm installed this program, so run:\n  npm install -g @devops-infinity/ownpg@latest\n"
            ),
            "{known}"
        );
        assert!(!known.contains("brew"), "{known}");
        let open = described("9.0.0", "3.0.0", &ways_for(None));
        for part in [
            "(/opt/bin/ownpg)",
            HOMEBREW.command,
            NPM.command,
            CARGO.command,
            INSTALLER.command,
            CHECKOUT.command,
            CONTAINER.command,
        ] {
            assert!(open.contains(part), "{part}: {open}");
        }
        let latest = described("3.0.0", "3.0.0", &[NPM]);
        assert!(latest.contains("this is the latest release"), "{latest}");
        assert!(!latest.contains("npm"), "{latest}");
        let ahead = described("3.0.0", "3.1.0", &[NPM]);
        assert!(ahead.contains("newer than the latest release"), "{ahead}");
    }

    #[test]
    fn the_place_of_the_program_tells_who_installed_it() {
        let ways = |path: &str| ways_for(Some(Path::new(path)));
        assert_eq!(
            ways("/usr/lib/node_modules/@devops-infinity/ownpg/ownpg"),
            [NPM]
        );
        assert_eq!(
            ways("/opt/homebrew/Cellar/ownpg/7.0.1/bin/ownpg"),
            [HOMEBREW]
        );
        assert_eq!(ways("/home/sam/.cargo/bin/ownpg"), [CARGO, INSTALLER]);
        assert_eq!(ways("/home/sam/.local/bin/ownpg")[0], CHECKOUT);
    }

    #[test]
    fn the_json_of_an_update_is_pinned() {
        assert_eq!(
            as_json("9.0.0", "3.0.0", &[CARGO, HOMEBREW]),
            json!({
                "format_version": 1,
                "current": "3.0.0",
                "latest": "9.0.0",
                "is_update_available": true,
                "upgrade": "cargo install ownpg --locked, or brew upgrade devops-infinity/tap/ownpg",
            })
        );
    }

    fn answered_with(status: &str, body: &str) -> Result<String> {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut part = [0_u8; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = stream.read(&mut part).unwrap();
                assert!(read > 0, "the request ended early");
                request.extend_from_slice(&part[..read]);
            }
            stream.write_all(answer.as_bytes()).unwrap();
        });
        let outcome = fetch(&url, LIMIT);
        server.join().unwrap();
        outcome
    }

    #[test]
    fn each_answer_of_the_release_page_gives_a_version_or_its_own_reason() {
        let found = answered_with("200 OK", "{\"tag_name\": \"v9.1.0\"}");
        assert_eq!(found.unwrap(), "9.1.0");
        for (status, body, part) in [
            ("403 Forbidden", "", "GitHub limits"),
            ("429 Too Many Requests", "", "in an hour"),
            ("500 Internal Server Error", "", "answered 500"),
            ("200 OK", "{}", "named no version"),
            ("200 OK", "not json", "no JSON"),
        ] {
            let error = answered_with(status, body).unwrap_err();
            assert_eq!(error.id().as_str(), "update.failed");
            assert_eq!(error.exit_class(), ExitClass::External);
            assert!(error.to_string().contains(part), "{error}");
        }
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", closed.local_addr().unwrap());
        drop(closed);
        let error = fetch(&url, LIMIT).unwrap_err().to_string();
        assert!(error.to_lowercase().contains("refused"), "{error}");
    }

    #[test]
    fn a_higher_release_is_an_update() {
        assert!(newer("0.2.0", "0.1.2"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.1.2", "0.1.2"));
        assert!(!newer("0.1.1", "0.1.2"));
    }
}
