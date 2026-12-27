use std::io::Write;

use clap_mangen::Man;
use clap_mangen::roff::{Roff, bold, roman};
use ownpg_core::config::key_table::{KeyFact, key_tables};

use crate::guide::HELP_PAGES;
use crate::ui::Page;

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
    (
        "OWNPG_MODE",
        "read-write (the default), read-only, or write-only",
    ),
    (
        "OWNPG_DATABASE",
        "the database a call works in when it names no other (PGDATABASE also applies)",
    ),
    (
        "OWNPG_SCHEMA",
        "the default schema; setting it limits the server to that schema",
    ),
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
    (
        "OWNPG_TOOLS",
        "the tool groups to load, when fewer than the mode allows are wanted",
    ),
    (
        "OWNPG_ALLOW_MASKING_CHANGES",
        "off locks the column masking rules, so a caller can only read them; on by default",
    ),
    (
        "OWNPG_REQUIRE_MIGRATION_APPROVAL",
        "on makes pg_migration_apply refuse a file without an approved approval_id; off by default",
    ),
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
        "how long closed audit files of this profile are kept: the open file is closed after a day, files older than keep_days (7 by default) are removed, and keep_file_count (30 by default) caps how many closed files of this profile are kept; 0 turns each limit off, and every removal is recorded in the chain",
    ),
    (
        "OWNPG_SKILL_AUTO_INSTALL",
        "on or off: whether serve writes the agent skill at startup into the skills folder of each AI tool found (~/.claude, ~/.agents, ~/.commandcode). It wins over the switch file that `ownpg skill auto-install on` and `off` write; with neither set, the install is on",
    ),
    (
        "OWNPG_AUDIT_ON_FAILURE",
        "what happens while the audit log cannot be written: continue (the default) keeps every tool working and says in each answer that changed something that the change was not recorded, refuse-writes refuses every tool that can change the database, and refuse-all refuses every tool",
    ),
    (
        "OWNPG_PG_BINDIR, OWNPG_OUTPUT_DIR",
        "where the PostgreSQL host programs live and where their output goes",
    ),
    (
        "OWNPG_SSH, OWNPG_SSH_TRANSPORT, OWNPG_SSH_TRUST_NEW_HOST",
        "the SSH bastion route; the built-in client signs in with Ed25519 and ECDSA keys and with RSA keys of 2048 to 4096 bits; an RSA key of another size goes through the ssh program of the system",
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
        "OWNPG_BODY_CAP_BYTES, OWNPG_MAX_CONNECTIONS, OWNPG_POOL_SIZE, OWNPG_SHUTDOWN_SECONDS, OWNPG_OLDER_CLIENT_SESSIONS",
        "HTTP limits",
    ),
    (
        "OWNPG_PATRONI_URL, OWNPG_PATRONI_TOKEN",
        "the Patroni REST API that pg_cluster_action calls, and the bearer token it needs, if any",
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
    (
        "NO_COLOR, CLICOLOR_FORCE, CLICOLOR, TERM",
        "color: --color wins, then a NO_COLOR that is not empty turns it off, then a CLICOLOR_FORCE that is neither empty nor 0 turns it on, then CLICOLOR=0 turns it off, then a terminal gets color unless TERM is dumb or, outside Windows, not set",
    ),
    (
        "COLUMNS",
        "the width to wrap to on a terminal that reports no size; without a terminal, nothing is wrapped",
    ),
];

pub(crate) fn exit_code_help() -> String {
    let mut page = Page::new(None);
    page.sentence("Exit codes:");
    let rows: Vec<Vec<String>> = EXIT_STATUS
        .iter()
        .map(|(code, meaning)| vec![code.to_string(), (*meaning).to_owned()])
        .collect();
    page.table(2, &[], &rows);
    page.finish().trim_end().to_owned()
}

pub(crate) fn render(
    command: &clap::Command,
    path: &str,
    writer: &mut dyn Write,
) -> std::io::Result<()> {
    let page = Man::new(command.clone()).source(format!("ownpg {}", ownpg_core::VERSION));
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
    render_examples(path, writer)?;
    render_exit_status(writer)?;
    render_environment(writer)?;
    render_profile_file(writer)?;
    page.render_version_section(writer)?;
    render_bug_reporting(writer)
}

fn render_examples(path: &str, writer: &mut dyn Write) -> std::io::Result<()> {
    let examples = HELP_PAGES
        .iter()
        .find(|page| page.path == path)
        .map_or(&[] as &[&str], |page| page.examples);
    if examples.is_empty() {
        return Ok(());
    }
    let mut roff = Roff::default();
    roff.control("SH", ["EXAMPLES"]);
    for example in examples {
        roff.control("PP", []);
        roff.text([roman(*example)]);
    }
    roff.to_writer(writer)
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
        "A TOML file at the path `ownpg config path` prints; `ownpg config init` writes a starter. Every key is optional, except host in the ssh table. A relative path counts from the folder of this file. A key without a flag or a variable can be set only here.",
    )]);
    for (table, facts) in key_tables() {
        roff.control("SS", [format!("[{table}]").as_str()]);
        for fact in facts {
            roff.control("TP", []);
            roff.text([bold(fact.key)]);
            roff.text([roman(described(fact))]);
        }
    }
    roff.to_writer(writer)
}

fn described(fact: &KeyFact) -> String {
    let mut text = format!("{} Type: {}.", fact.meaning, fact.kind);
    for (label, value) in [
        ("Default", fact.default),
        ("Flag", fact.flag),
        ("Variable", fact.variable),
    ] {
        if !value.is_empty() {
            text.push_str(&format!(" {label}: {value}."));
        }
    }
    text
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
        render(&crate::cli::command(None), "", &mut rendered_pages).unwrap();
        let text = String::from_utf8(rendered_pages).unwrap();
        for heading in [
            "\"EXIT STATUS\"",
            "ENVIRONMENT",
            "\"PROFILE FILE\"",
            "\"REPORTING BUGS\"",
            "\"GLOBAL OPTIONS\"",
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
        assert!(text.contains("where their output goes"));
        assert!(text.contains("CLICOLOR_FORCE"));
        assert!(text.contains(".SH EXAMPLES"));
        assert!(!text.contains("writer"));
    }

    #[test]
    fn a_nested_page_names_the_command_as_it_is_typed_and_its_global_options() {
        let mut root = crate::cli::command(None);
        root.build();
        let show = root
            .find_subcommand("config")
            .and_then(|config| config.find_subcommand("show"))
            .unwrap();
        let mut rendered = Vec::new();
        render(show, "config show", &mut rendered).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains(".TH ownpg-config-show"), "{text}");
        assert!(text.contains("ownpg config show"), "{text}");
        for option in ["config", "color", "no\\-input", "log\\-file"] {
            assert!(
                text.contains(&format!("\\-\\-{option}")),
                "{option}: {text}"
            );
        }
    }

    #[test]
    fn every_flag_in_the_key_table_is_an_option_and_agrees_with_the_help() {
        fn collect(command: &clap::Command, found: &mut Vec<String>) {
            found.extend(
                command
                    .get_arguments()
                    .filter_map(|option| option.get_long().map(|long| format!("--{long}"))),
            );
            for subcommand in command.get_subcommands() {
                collect(subcommand, found);
            }
        }
        let mut options = Vec::new();
        collect(&crate::cli::command(None), &mut options);
        for fact in key_tables().iter().flat_map(|(_, facts)| facts.iter()) {
            if fact.flag.is_empty() {
                continue;
            }
            assert!(options.iter().any(|option| option == fact.flag), "{fact:?}");
            let in_the_help = crate::guide::VARIABLES
                .iter()
                .find(|(long, _)| fact.flag == format!("--{long}"))
                .map(|(_, variable)| variable.trim_end_matches("=false"));
            assert_eq!(in_the_help, Some(fact.variable), "{fact:?}");
        }
    }

    #[test]
    fn the_profile_section_gives_each_key_with_its_own_variable() {
        let mut rendered = Vec::new();
        render_profile_file(&mut rendered).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        for part in ["OWNPG_AUDIT_KEEP_FILES", "52428800", "[USER@]HOST[:PORT]"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("of the same name"), "{text}");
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
    fn the_manual_and_the_check_of_unknown_variables_know_the_same_names() {
        let mut listed: Vec<&str> = ENVIRONMENT
            .iter()
            .flat_map(|(names, _)| names.split(", "))
            .filter(|name| name.starts_with("OWNPG_"))
            .collect();
        listed.sort_unstable();
        let mut known = ownpg_core::config::variables::VARIABLES;
        known.sort_unstable();
        assert_eq!(listed, known);
    }

    #[test]
    fn every_variable_the_resolver_reads_is_in_the_manual() {
        let sources = [
            include_str!("../../ownpg-core/src/config/resolve.rs"),
            include_str!("../../ownpg-core/src/config/http.rs"),
            include_str!("../../ownpg-core/src/config/libpq.rs"),
            include_str!("../../ownpg-core/src/skill/switch.rs"),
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
