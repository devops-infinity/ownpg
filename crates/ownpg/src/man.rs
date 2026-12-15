use std::io::Write;

use clap_mangen::Man;
use clap_mangen::roff::{Roff, bold, roman};

pub(crate) const EXIT_STATUS: &[(u8, &str)] = &[
    (0, "success"),
    (
        1,
        "a runtime failure, such as a statement the database refused",
    ),
    (2, "a usage or configuration error"),
    (
        4,
        "refused by policy: the mode, the scope, or the role check said no",
    ),
    (
        5,
        "an external failure: the database, the bastion, or a host program",
    ),
    (130, "interrupted from a terminal before the work finished"),
    (
        101,
        "a bug in OwnPG; the panic message names where to report it",
    ),
];

pub(crate) const ENVIRONMENT: &[(&str, &str)] = &[
    (
        "OWNPG_CONFIG",
        "the profile file to read instead of the platform default",
    ),
    (
        "OWNPG_PROFILE",
        "the profile name to load from the profile file",
    ),
    ("OWNPG_MODE", "read-only, write-only, or read-write"),
    (
        "OWNPG_DATABASE",
        "the one database this server manages (PGDATABASE also applies)",
    ),
    ("OWNPG_SCHEMA", "the one schema this server manages"),
    (
        "OWNPG_HOST, OWNPG_PORT, OWNPG_USER",
        "where and as whom to connect (PGHOST, PGPORT, PGUSER, PGHOSTADDR also apply)",
    ),
    (
        "OWNPG_DSN",
        "a libpq connection string; PGSERVICE names a pg_service.conf entry",
    ),
    (
        "OWNPG_PASSWORD",
        "the database password (PGPASSWORD and PGPASSFILE also apply)",
    ),
    (
        "OWNPG_KEYCHAIN_SCOPE",
        "which keychain entry a profile's stored password and SSH secret belong to: file (the default) binds them to this profile file and the connection target; target shares them across profile files for the same user, host, port, and SSH route",
    ),
    (
        "OWNPG_SSLMODE, OWNPG_SSLROOTCERT, OWNPG_SSLCERT, OWNPG_SSLKEY",
        "TLS settings (PGSSLMODE, PGSSLROOTCERT, PGSSLCERT, PGSSLKEY, and PGSSLNEGOTIATION also apply)",
    ),
    (
        "PGAPPNAME, PGOPTIONS, PGCHANNELBINDING, PGCONNECT_TIMEOUT, PGSERVICEFILE, PGSYSCONFDIR",
        "the libpq settings read with the same meaning libpq gives them",
    ),
    (
        "PGCLIENTENCODING, PGSSLCOMPRESSION, PGSSLSNI, PGSSLMAXPROTOCOLVERSION, PGTARGETSESSIONATTRS, PGLOADBALANCEHOSTS, PGKRBSRVNAME, PGGSSLIB, PGGSSDELEGATION",
        "libpq settings OwnPG accepts but does not apply; each one set produces a warning",
    ),
    (
        "PGREQUIREAUTH, PGREQUIRESSL, PGSSLCERTMODE, PGSSLCRL, PGSSLCRLDIR, PGREQUIREPEER, PGSSLMINPROTOCOLVERSION, PGGSSENCMODE, PGMINPROTOCOLVERSION, PGMAXPROTOCOLVERSION",
        "libpq security requirements OwnPG cannot meet; a value that asks for more than OwnPG provides stops startup instead of being ignored",
    ),
    (
        "OWNPG_CONNECT_TIMEOUT, OWNPG_STATEMENT_TIMEOUT, OWNPG_LOCK_TIMEOUT, OWNPG_TRANSACTION_TIMEOUT",
        "timeouts in seconds",
    ),
    (
        "OWNPG_HANDLE_EXPIRY, OWNPG_CURSOR_EXPIRY",
        "idle seconds before a transaction handle or a cursor is released",
    ),
    ("OWNPG_ROW_CAP, OWNPG_BYTE_CAP", "result caps"),
    (
        "OWNPG_POOLED",
        "true when the target is a transaction pooler",
    ),
    ("OWNPG_STRICT_ROLE", "refuse elevated roles"),
    ("OWNPG_TOOLS", "the tool groups to load"),
    (
        "OWNPG_RESULT_TEXT",
        "the text block sent beside each structured tool result: full (the default) repeats the rows as text for clients that read only text, and summary sends one line, for servers whose clients all read structuredContent",
    ),
    ("OWNPG_NO_INPUT", "never prompt (CI=true also counts)"),
    (
        "OWNPG_AUDIT, OWNPG_AUDIT_PATH, OWNPG_AUDIT_MAX_BYTES",
        "the audit log: on or off, where it goes, and the size at which a file is rotated",
    ),
    (
        "OWNPG_AUDIT_KEEP_DAYS, OWNPG_AUDIT_KEEP_FILES",
        "how long closed audit files of this profile are kept: files older than keep_days (366 by default) are removed, and keep_file_count (30 by default) caps how many closed files of this profile are kept; 0 turns each limit off, and every removal is recorded in the chain",
    ),
    (
        "OWNPG_SKILL_AUTO_INSTALL",
        "off stops serve from writing the agent skill into ~/.claude/skills and ~/.agents/skills at startup; any other value or unset keeps the install on, and a skill-auto-install file holding off in the data directory turns it off too",
    ),
    (
        "OWNPG_AUDIT_ON_FAILURE",
        "what happens while the audit log cannot be written: refuse-writes (the default) refuses every tool that can change the database, refuse-all refuses every tool, and continue keeps running and only warns",
    ),
    (
        "OWNPG_PG_BINDIR, OWNPG_OUTPUT_DIR",
        "where the PostgreSQL host programs live and where their writer goes",
    ),
    (
        "OWNPG_SSH, OWNPG_SSH_TRANSPORT, OWNPG_SSH_TRUST_NEW_HOST",
        "the SSH bastion route",
    ),
    (
        "OWNPG_BIND, OWNPG_PUBLIC_URL, OWNPG_ALLOWED_HOSTS, OWNPG_ALLOWED_ORIGINS, OWNPG_TRUSTED_PROXIES",
        "the HTTP listener",
    ),
    (
        "OWNPG_AUTH, OWNPG_BEARER_TOKENS, OWNPG_BEARER_TOKENS_FILE, OWNPG_OAUTH_ISSUER, OWNPG_OAUTH_JWKS_URL, OWNPG_OAUTH_AUDIENCE, OWNPG_STATE_KEY_FILE",
        "HTTP authentication",
    ),
    (
        "OWNPG_BODY_CAP_BYTES, OWNPG_RATE_LIMIT_PER_MINUTE, OWNPG_MAX_CONNECTIONS, OWNPG_POOL_SIZE, OWNPG_SHUTDOWN_SECONDS, OWNPG_OLDER_CLIENT_SESSIONS",
        "HTTP limits",
    ),
    (
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "where metrics and traces go when set",
    ),
    (
        "RUST_LOG",
        "extra log directives that compose with -v and -q",
    ),
    ("RUST_BACKTRACE", "whether a Rust panic prints a backtrace"),
    ("NO_COLOR", "honored; OwnPG never colors its writer"),
];

pub(crate) fn render(command: &clap::Command, writer: &mut dyn Write) -> std::io::Result<()> {
    let page = Man::new(command.clone());
    page.render_title(writer)?;
    page.render_name_section(writer)?;
    page.render_synopsis_section(writer)?;
    page.render_description_section(writer)?;
    if command
        .get_arguments()
        .any(|argument| !argument.is_hide_set())
    {
        page.render_options_section(writer)?;
    }
    if command.has_subcommands() {
        page.render_subcommands_section(writer)?;
    }
    render_exit_status(writer)?;
    render_environment(writer)?;
    render_profile_file(writer)?;
    page.render_version_section(writer)?;
    render_bug_reporting(writer)
}

fn render_exit_status(writer: &mut dyn Write) -> std::io::Result<()> {
    let mut roff = Roff::default();
    roff.control("SH", ["EXIT STATUS"]);
    for (code, meaning) in EXIT_STATUS {
        roff.control("TP", []);
        roff.text([bold(code.to_string())]);
        roff.text([roman(*meaning)]);
    }
    roff.to_writer(writer)
}

fn render_environment(writer: &mut dyn Write) -> std::io::Result<()> {
    let mut roff = Roff::default();
    roff.control("SH", ["ENVIRONMENT"]);
    roff.text([roman(
        "Flags win over environment variables, which win over the profile file. The PROFILE FILE section lists every key the file accepts.",
    )]);
    for (names, meaning) in ENVIRONMENT {
        roff.control("TP", []);
        roff.text([bold(*names)]);
        roff.text([roman(*meaning)]);
    }
    roff.to_writer(writer)
}

fn render_profile_file(writer: &mut dyn Write) -> std::io::Result<()> {
    let mut roff = Roff::default();
    roff.control("SH", ["PROFILE FILE"]);
    roff.text([roman(
        "A TOML file at the path `ownpg config path` prints; `ownpg config init` writes a starter. Every key is optional. Each key under profiles.<name> maps to the flag and variable of the same name in ENVIRONMENT; the ssh and http tables hold the bastion route and the HTTP listener.",
    )]);
    for table in ownpg_core::config::profile::key_reference() {
        roff.control("TP", []);
        roff.text([bold(format!("[{}]", table.table))]);
        roff.text([roman(table.keys.join(", "))]);
    }
    roff.to_writer(writer)
}

fn render_bug_reporting(writer: &mut dyn Write) -> std::io::Result<()> {
    let mut roff = Roff::default();
    roff.control("SH", ["REPORTING BUGS"]);
    roff.text([roman(format!(
        "Open an issue at {} and attach the output of `ownpg version` and `ownpg doctor --format json`; secrets are shown as `set` in that report.",
        crate::build_info::ISSUES_URL
    ))]);
    roff.to_writer(writer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_page_carries_the_exit_status_and_environment_sections() {
        let mut rendered_pages = Vec::new();
        render(
            &<crate::cli::Cli as clap::CommandFactory>::command(),
            &mut rendered_pages,
        )
        .unwrap();
        let text = String::from_utf8(rendered_pages).unwrap();
        for heading in [
            "\"EXIT STATUS\"",
            "ENVIRONMENT",
            "\"PROFILE FILE\"",
            "\"REPORTING BUGS\"",
            "OPTIONS",
            "SUBCOMMANDS",
        ] {
            assert!(
                text.contains(&format!(".SH {heading}")),
                "{heading} is missing"
            );
        }
        assert!(text.contains("130"));
        assert!(text.contains("OWNPG_DATABASE"));
        assert!(text.contains("OWNPG_SKILL_AUTO_INSTALL"));
        assert!(text.contains("audit_keep_file_count"));
        assert!(text.contains("[profiles.<name>.ssh]"));
    }

    #[test]
    fn the_exit_status_table_matches_the_exit_classes() {
        let codes: Vec<u8> = EXIT_STATUS.iter().map(|(code, _)| *code).collect();
        for class in [
            ownpg_core::ExitClass::Success,
            ownpg_core::ExitClass::Runtime,
            ownpg_core::ExitClass::Usage,
            ownpg_core::ExitClass::Refused,
            ownpg_core::ExitClass::External,
            ownpg_core::ExitClass::Interrupted,
        ] {
            assert!(
                codes.contains(&class.code()),
                "{} is not in the manual",
                class.code()
            );
        }
    }

    #[test]
    fn every_variable_the_resolver_reads_is_in_the_manual() {
        let sources = [
            include_str!("../../ownpg-core/src/config/resolve.rs"),
            include_str!("../../ownpg-core/src/config/http.rs"),
            include_str!("../../ownpg-core/src/config/libpq.rs"),
            include_str!("logging.rs"),
            include_str!("main.rs"),
            include_str!("cli.rs"),
            include_str!("context.rs"),
            include_str!("serve.rs"),
        ];
        let listed: String = ENVIRONMENT
            .iter()
            .map(|(names, meaning)| format!("{names} {meaning}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut checked = 0;
        for source in sources {
            for (marker, skip) in [
                ("\"OWNPG_", 1),
                ("(\"PG", 2),
                ("\"RUST_", 1),
                ("\"OTEL_", 1),
            ] {
                for (index, _) in source.match_indices(marker) {
                    let rest = &source[index + skip..];
                    let end = rest.find('"').unwrap_or(rest.len());
                    let variable = &rest[..end];
                    if variable == "OWNPG_BUILD_COMMIT" || variable == "OWNPG_BUILD_DATE" {
                        continue;
                    }
                    assert!(
                        listed.contains(variable),
                        "{variable} is not in the ENVIRONMENT section"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 60, "{checked}");
    }
}
