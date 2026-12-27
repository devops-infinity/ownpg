#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyFact {
    pub key: &'static str,
    pub meaning: &'static str,
    pub kind: &'static str,
    pub default: &'static str,
    pub flag: &'static str,
    pub variable: &'static str,
}

const fn fact(
    key: &'static str,
    meaning: &'static str,
    kind: &'static str,
    default: &'static str,
    flag: &'static str,
    variable: &'static str,
) -> KeyFact {
    KeyFact {
        key,
        meaning,
        kind,
        default,
        flag,
        variable,
    }
}

const TRUTH: &str = "true or false";
const TEXT: &str = "text";
const NUMBER: &str = "whole number";
const SECONDS: &str = "seconds";
const FILE: &str = "path of a file";
const FOLDER: &str = "path of a folder";

pub const PROFILE_KEYS: [KeyFact; 46] = [
    fact(
        "allow_masking_changes",
        "Whether a caller may change the column masking rules.",
        TRUTH,
        "true",
        "",
        "OWNPG_ALLOW_MASKING_CHANGES",
    ),
    fact(
        "application_name",
        "The name of this connection in pg_stat_activity.",
        TEXT,
        "ownpg/VERSION",
        "",
        "PGAPPNAME",
    ),
    fact(
        "audit",
        "Whether calls are recorded in the audit log.",
        TRUTH,
        "true",
        "--no-audit",
        "OWNPG_AUDIT",
    ),
    fact(
        "audit_keep_days",
        "How many days a closed audit file is kept; 0 keeps it for good.",
        NUMBER,
        "7",
        "",
        "OWNPG_AUDIT_KEEP_DAYS",
    ),
    fact(
        "audit_keep_file_count",
        "How many closed audit files are kept; 0 sets no limit.",
        NUMBER,
        "30",
        "",
        "OWNPG_AUDIT_KEEP_FILES",
    ),
    fact(
        "audit_max_bytes",
        "The size at which an audit file is closed and a new one starts.",
        NUMBER,
        "52428800",
        "",
        "OWNPG_AUDIT_MAX_BYTES",
    ),
    fact(
        "audit_on_failure",
        "What happens to calls while the audit log cannot be written.",
        "continue, refuse-writes, or refuse-all",
        "continue",
        "",
        "OWNPG_AUDIT_ON_FAILURE",
    ),
    fact(
        "audit_path",
        "The audit log file.",
        FILE,
        "a file in the data directory",
        "--audit-path",
        "OWNPG_AUDIT_PATH",
    ),
    fact(
        "byte_cap",
        "The largest size of the rows in one answer, in bytes.",
        NUMBER,
        "262144",
        "",
        "OWNPG_BYTE_CAP",
    ),
    fact(
        "channel_binding",
        "Whether the sign-in is tied to the TLS connection, as in libpq.",
        "disable, prefer, or require",
        "prefer",
        "",
        "PGCHANNELBINDING",
    ),
    fact(
        "connect_timeout_seconds",
        "How long one connection attempt may take.",
        SECONDS,
        "10",
        "",
        "OWNPG_CONNECT_TIMEOUT",
    ),
    fact(
        "cursor_expiry_seconds",
        "How long an open cursor waits for the next page; at most handle_expiry_seconds.",
        SECONDS,
        "30",
        "",
        "OWNPG_CURSOR_EXPIRY",
    ),
    fact(
        "database",
        "The database a call works in when it names no other.",
        TEXT,
        "",
        "--database",
        "OWNPG_DATABASE",
    ),
    fact(
        "dsn",
        "A libpq connection string or address.",
        TEXT,
        "",
        "",
        "OWNPG_DSN",
    ),
    fact(
        "handle_expiry_seconds",
        "How long an open transaction waits for its next call.",
        SECONDS,
        "60",
        "",
        "OWNPG_HANDLE_EXPIRY",
    ),
    fact(
        "host",
        "The host name, the address, or the socket folder of PostgreSQL.",
        TEXT,
        "the local socket, then 127.0.0.1",
        "--host",
        "OWNPG_HOST",
    ),
    fact(
        "hostaddr",
        "The IP address to dial instead of a lookup of the host name. It counts only with a host from the same source or a lower one.",
        "IP address",
        "",
        "",
        "PGHOSTADDR",
    ),
    fact(
        "http",
        "The table of the HTTP server, listed below.",
        "table",
        "",
        "",
        "",
    ),
    fact(
        "keychain_scope",
        "Whether a stored password belongs to this file and target, or to the target alone.",
        "file or target",
        "file",
        "",
        "OWNPG_KEYCHAIN_SCOPE",
    ),
    fact(
        "lock_timeout_seconds",
        "How long a statement waits for a lock.",
        SECONDS,
        "5",
        "",
        "OWNPG_LOCK_TIMEOUT",
    ),
    fact(
        "mode",
        "What calls may do.",
        "read-only, write-only, or read-write",
        "read-write",
        "--mode",
        "OWNPG_MODE",
    ),
    fact(
        "no_input",
        "Never prompt; fail instead.",
        TRUTH,
        "false",
        "--no-input",
        "OWNPG_NO_INPUT",
    ),
    fact(
        "options",
        "Command-line options for the server session, as in libpq.",
        TEXT,
        "",
        "",
        "PGOPTIONS",
    ),
    fact(
        "output_dir",
        "The folder that the host tools write into.",
        FOLDER,
        "a folder for each database in the data directory",
        "--output-dir",
        "OWNPG_OUTPUT_DIR",
    ),
    fact(
        "password",
        "The password in plain text. ownpg config set-password moves it to the keychain.",
        TEXT,
        "",
        "",
        "OWNPG_PASSWORD",
    ),
    fact(
        "password_env",
        "The name of the variable that holds the password.",
        "name of a variable",
        "",
        "",
        "",
    ),
    fact(
        "password_keychain",
        "Read the password from the keychain, where ownpg config set-password stores it.",
        TRUTH,
        "false",
        "",
        "",
    ),
    fact(
        "pg_bindir",
        "The folder that holds pg_dump and the other PostgreSQL programs.",
        FOLDER,
        "the folders of PATH",
        "--pg-bindir",
        "OWNPG_PG_BINDIR",
    ),
    fact(
        "pooled",
        "Whether the target is a transaction pooler.",
        TRUTH,
        "auto",
        "",
        "OWNPG_POOLED",
    ),
    fact(
        "port",
        "The TCP port, or the number at the end of the socket file.",
        "1 to 65535",
        "5432",
        "--port",
        "OWNPG_PORT",
    ),
    fact(
        "require_migration_approval",
        "Whether pg_migration_apply needs an approval of another caller.",
        TRUTH,
        "false",
        "",
        "OWNPG_REQUIRE_MIGRATION_APPROVAL",
    ),
    fact(
        "result_text",
        "Whether the text beside a structured answer repeats the rows.",
        "full or summary",
        "full",
        "",
        "OWNPG_RESULT_TEXT",
    ),
    fact(
        "row_cap",
        "The most rows in one answer.",
        "1 to 1000",
        "100",
        "",
        "OWNPG_ROW_CAP",
    ),
    fact(
        "schema",
        "The default schema. When it is set, every call is held to it.",
        TEXT,
        "public",
        "--schema",
        "OWNPG_SCHEMA",
    ),
    fact(
        "service",
        "The section of the service file (pg_service.conf) to read.",
        TEXT,
        "",
        "",
        "PGSERVICE",
    ),
    fact(
        "ssh",
        "The table of the SSH tunnel, listed below.",
        "table",
        "",
        "",
        "",
    ),
    fact(
        "sslcert",
        "The client certificate.",
        FILE,
        "",
        "",
        "OWNPG_SSLCERT",
    ),
    fact(
        "sslkey",
        "The key of the client certificate.",
        FILE,
        "",
        "",
        "OWNPG_SSLKEY",
    ),
    fact(
        "sslmode",
        "The TLS requirement, as in libpq.",
        "disable, allow, prefer, require, verify-ca, or verify-full",
        "prefer",
        "--sslmode",
        "OWNPG_SSLMODE",
    ),
    fact(
        "sslnegotiation",
        "How TLS starts: after a question to the server, or at once.",
        "postgres or direct",
        "postgres",
        "",
        "PGSSLNEGOTIATION",
    ),
    fact(
        "sslrootcert",
        "The root certificate, or system for the trust store of the platform.",
        FILE,
        "",
        "--sslrootcert",
        "OWNPG_SSLROOTCERT",
    ),
    fact(
        "statement_timeout_seconds",
        "How long one statement may run.",
        SECONDS,
        "30",
        "",
        "OWNPG_STATEMENT_TIMEOUT",
    ),
    fact(
        "strict_role",
        "Refuse to start on a superuser or another elevated role.",
        TRUTH,
        "false, and true with --http",
        "--strict-role",
        "OWNPG_STRICT_ROLE",
    ),
    fact(
        "tools",
        "The tool groups to load.",
        "list of write, transactions, ddl, roles, maintenance, monitoring, and host",
        "every group that the mode allows",
        "--tools",
        "OWNPG_TOOLS",
    ),
    fact(
        "transaction_timeout_seconds",
        "How long one transaction may stay open.",
        SECONDS,
        "300",
        "",
        "OWNPG_TRANSACTION_TIMEOUT",
    ),
    fact(
        "user",
        "The role to connect as.",
        TEXT,
        "the user of the operating system",
        "--user",
        "OWNPG_USER",
    ),
];

pub const SSH_KEYS: [KeyFact; 13] = [
    fact(
        "agent",
        "Whether the keys of a running SSH agent are tried.",
        TRUTH,
        "true",
        "",
        "",
    ),
    fact(
        "config_file",
        "The OpenSSH settings file that host aliases are read from.",
        FILE,
        "~/.ssh/config",
        "",
        "",
    ),
    fact(
        "connect_timeout_seconds",
        "How long the connection to the bastion may take.",
        SECONDS,
        "10",
        "",
        "",
    ),
    fact(
        "host",
        "The bastion. This key is required in the ssh table.",
        TEXT,
        "",
        "--ssh",
        "OWNPG_SSH",
    ),
    fact(
        "jump",
        "The hosts to pass on the way to the bastion, in order, each as [USER@]HOST[:PORT].",
        "list of text",
        "none",
        "",
        "",
    ),
    fact(
        "key_file",
        "The private key to sign in with.",
        FILE,
        "the usual keys in ~/.ssh",
        "",
        "",
    ),
    fact(
        "known_hosts",
        "The file with the known host keys.",
        FILE,
        "~/.ssh/known_hosts",
        "",
        "",
    ),
    fact(
        "passphrase_keychain",
        "Read the passphrase of the key from the keychain, where ownpg config set-ssh-passphrase stores it.",
        TRUTH,
        "false",
        "",
        "",
    ),
    fact(
        "password_env",
        "The name of the variable that holds the passphrase of the key or the SSH password.",
        "name of a variable",
        "",
        "",
        "",
    ),
    fact(
        "port",
        "The SSH port of the bastion; the flag and the variable take it after the host.",
        "1 to 65535",
        "22",
        "--ssh",
        "OWNPG_SSH",
    ),
    fact(
        "transport",
        "The SSH client: the built-in one, or the ssh program of the system.",
        "in-process or system",
        "in-process",
        "--ssh-transport",
        "OWNPG_SSH_TRANSPORT",
    ),
    fact(
        "trust_new_host",
        "Record the key of an unknown bastion on the first connection.",
        TRUTH,
        "false",
        "--ssh-trust-new-host",
        "OWNPG_SSH_TRUST_NEW_HOST",
    ),
    fact(
        "user",
        "The user on the bastion; the flag and the variable take it before the host.",
        TEXT,
        "the user of the operating system",
        "--ssh",
        "OWNPG_SSH",
    ),
];

pub const HTTP_KEYS: [KeyFact; 17] = [
    fact(
        "allow_older_client_sessions",
        "Whether a client of an earlier protocol version may keep a session.",
        TRUTH,
        "false",
        "",
        "OWNPG_OLDER_CLIENT_SESSIONS",
    ),
    fact(
        "allowed_hosts",
        "The names that a request may use for this server.",
        "list of text",
        "the local names, the bind address, and the host of public_url",
        "",
        "OWNPG_ALLOWED_HOSTS",
    ),
    fact(
        "allowed_origins",
        "The web pages that may call this server.",
        "list of text",
        "the local addresses and the one of public_url",
        "",
        "OWNPG_ALLOWED_ORIGINS",
    ),
    fact(
        "auth",
        "How a client proves who it is.",
        "none, bearer, or oauth",
        "none",
        "--auth",
        "OWNPG_AUTH",
    ),
    fact(
        "bind",
        "The address to listen on.",
        "HOST:PORT",
        "127.0.0.1:8765",
        "--bind",
        "OWNPG_BIND",
    ),
    fact(
        "body_cap_bytes",
        "The largest size of a request, from 1024 bytes.",
        NUMBER,
        "1048576",
        "",
        "OWNPG_BODY_CAP_BYTES",
    ),
    fact(
        "max_connections",
        "How many connections of clients may be open at once.",
        NUMBER,
        "256",
        "",
        "OWNPG_MAX_CONNECTIONS",
    ),
    fact(
        "oauth_audience",
        "The audience that a token has to name.",
        TEXT,
        "the value of public_url",
        "",
        "OWNPG_OAUTH_AUDIENCE",
    ),
    fact(
        "oauth_issuer",
        "The address of the identity provider; oauth needs it.",
        "https address",
        "",
        "",
        "OWNPG_OAUTH_ISSUER",
    ),
    fact(
        "oauth_jwks_url",
        "The address of the keys of the identity provider.",
        "https address",
        "ISSUER/.well-known/jwks.json",
        "",
        "OWNPG_OAUTH_JWKS_URL",
    ),
    fact(
        "otel_endpoint",
        "The collector that gets metrics and traces.",
        "http address",
        "",
        "",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ),
    fact(
        "pool_size",
        "How many connections to PostgreSQL the server holds.",
        "1 to 64",
        "4",
        "",
        "OWNPG_POOL_SIZE",
    ),
    fact(
        "public_url",
        "The address that clients use, when a proxy stands in front. It ends in /mcp.",
        "http address",
        "http://BIND/mcp",
        "",
        "OWNPG_PUBLIC_URL",
    ),
    fact(
        "shutdown_seconds",
        "How long a stop waits for running calls.",
        SECONDS,
        "10",
        "",
        "OWNPG_SHUTDOWN_SECONDS",
    ),
    fact(
        "state_key_file",
        "The file with the key that signs session state, for several servers behind one address.",
        FILE,
        "",
        "",
        "OWNPG_STATE_KEY_FILE",
    ),
    fact(
        "tokens_file",
        "The file with the bearer tokens, one per line.",
        FILE,
        "",
        "",
        "OWNPG_BEARER_TOKENS_FILE",
    ),
    fact(
        "trusted_proxies",
        "The IP addresses of the proxies in front of this server.",
        "list of IP addresses",
        "none",
        "",
        "OWNPG_TRUSTED_PROXIES",
    ),
];

#[must_use]
pub const fn key_tables() -> [(&'static str, &'static [KeyFact]); 3] {
    [
        ("profiles.<name>", &PROFILE_KEYS),
        ("profiles.<name>.ssh", &SSH_KEYS),
        ("profiles.<name>.http", &HTTP_KEYS),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::environment::REMOVED_REQUEST_LIMIT_VARIABLE;
    use crate::config::profile::key_reference;
    use crate::config::variables::VARIABLES;

    #[test]
    fn the_table_holds_exactly_the_keys_that_a_profile_takes() {
        for (wanted, (table, facts)) in key_reference().iter().zip(key_tables()) {
            assert_eq!(wanted.table, table);
            let mut keys: Vec<&str> = facts.iter().map(|fact| fact.key).collect();
            keys.sort_unstable();
            let mut wanted: Vec<&str> = wanted.keys.iter().map(String::as_str).collect();
            wanted.sort_unstable();
            assert_eq!(keys, wanted, "{table}");
        }
    }

    #[test]
    fn every_default_in_the_table_is_the_one_that_holds() {
        let real: BTreeMap<&str, &str> = include_str!("upkeep/every_default.txt")
            .lines()
            .filter_map(|line| line.split_once(" = "))
            .collect();
        let mut checked = 0;
        for (table, facts) in key_tables() {
            for fact in facts {
                let place = format!("{}.{}", table.replace("<name>", "*"), fact.key);
                let Some(shown) = real.get(place.as_str()).copied() else {
                    continue;
                };
                if shown == "unset" || shown == "app" || fact.default.contains(' ') {
                    continue;
                }
                let is_the_same = [
                    fact.default.to_owned(),
                    format!("{} s", fact.default),
                    format!("{}000 ms", fact.default),
                ]
                .iter()
                .any(|text| text == shown);
                let is_built = ["host", "user", "public_url"].contains(&fact.key);
                assert!(is_the_same || is_built, "{place}: {shown} {}", fact.default);
                checked += 1;
            }
        }
        assert!(checked > 30, "{checked}");
    }

    #[test]
    fn every_variable_of_ownpg_in_the_table_exists_and_a_missing_one_is_told_in_the_manual() {
        let named: Vec<&str> = key_tables()
            .iter()
            .flat_map(|(_, facts)| facts.iter().map(|fact| fact.variable))
            .filter(|name| name.starts_with("OWNPG_"))
            .collect();
        for name in &named {
            assert!(VARIABLES.contains(name), "{name}");
        }
        let without_a_key: Vec<&str> = VARIABLES
            .into_iter()
            .filter(|name| !named.contains(name) && *name != REMOVED_REQUEST_LIMIT_VARIABLE)
            .collect();
        assert_eq!(
            without_a_key,
            [
                "OWNPG_BEARER_TOKENS",
                "OWNPG_CONFIG",
                "OWNPG_PATRONI_TOKEN",
                "OWNPG_PATRONI_URL",
                "OWNPG_PROFILE",
                "OWNPG_SKILL_AUTO_INSTALL",
            ]
        );
    }
}
