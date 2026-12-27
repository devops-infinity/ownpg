use super::environment::{Environment, REMOVED_REQUEST_LIMIT_VARIABLE};
use super::resolve::Warning;

const PREFIX: &str = "OWNPG_";

pub const VARIABLES: [&str; 61] = [
    "OWNPG_ALLOWED_HOSTS",
    "OWNPG_ALLOWED_ORIGINS",
    "OWNPG_ALLOW_MASKING_CHANGES",
    "OWNPG_AUDIT",
    "OWNPG_AUDIT_KEEP_DAYS",
    "OWNPG_AUDIT_KEEP_FILES",
    "OWNPG_AUDIT_MAX_BYTES",
    "OWNPG_AUDIT_ON_FAILURE",
    "OWNPG_AUDIT_PATH",
    "OWNPG_AUTH",
    "OWNPG_BEARER_TOKENS",
    "OWNPG_BEARER_TOKENS_FILE",
    "OWNPG_BIND",
    "OWNPG_BODY_CAP_BYTES",
    "OWNPG_BYTE_CAP",
    "OWNPG_CONFIG",
    "OWNPG_CONNECT_TIMEOUT",
    "OWNPG_CURSOR_EXPIRY",
    "OWNPG_DATABASE",
    "OWNPG_DSN",
    "OWNPG_HANDLE_EXPIRY",
    "OWNPG_HOST",
    "OWNPG_KEYCHAIN_SCOPE",
    "OWNPG_LOCK_TIMEOUT",
    "OWNPG_MAX_CONNECTIONS",
    "OWNPG_MODE",
    "OWNPG_NO_INPUT",
    "OWNPG_OAUTH_AUDIENCE",
    "OWNPG_OAUTH_ISSUER",
    "OWNPG_OAUTH_JWKS_URL",
    "OWNPG_OLDER_CLIENT_SESSIONS",
    "OWNPG_OUTPUT_DIR",
    "OWNPG_PASSWORD",
    "OWNPG_PATRONI_TOKEN",
    "OWNPG_PATRONI_URL",
    "OWNPG_PG_BINDIR",
    "OWNPG_POOLED",
    "OWNPG_POOL_SIZE",
    "OWNPG_PORT",
    "OWNPG_PROFILE",
    "OWNPG_PUBLIC_URL",
    "OWNPG_REQUIRE_MIGRATION_APPROVAL",
    "OWNPG_RESULT_TEXT",
    "OWNPG_ROW_CAP",
    "OWNPG_SCHEMA",
    "OWNPG_SHUTDOWN_SECONDS",
    "OWNPG_SKILL_AUTO_INSTALL",
    "OWNPG_SSH",
    "OWNPG_SSH_TRANSPORT",
    "OWNPG_SSH_TRUST_NEW_HOST",
    "OWNPG_SSLCERT",
    "OWNPG_SSLKEY",
    "OWNPG_SSLMODE",
    "OWNPG_SSLROOTCERT",
    "OWNPG_STATEMENT_TIMEOUT",
    "OWNPG_STATE_KEY_FILE",
    "OWNPG_STRICT_ROLE",
    "OWNPG_TOOLS",
    "OWNPG_TRANSACTION_TIMEOUT",
    "OWNPG_TRUSTED_PROXIES",
    "OWNPG_USER",
];

const ACCESS_VARIABLES: [&str; 24] = [
    "OWNPG_ALLOWED_HOSTS",
    "OWNPG_ALLOWED_ORIGINS",
    "OWNPG_ALLOW_MASKING_CHANGES",
    "OWNPG_AUDIT",
    "OWNPG_AUDIT_ON_FAILURE",
    "OWNPG_AUTH",
    "OWNPG_BEARER_TOKENS",
    "OWNPG_BEARER_TOKENS_FILE",
    "OWNPG_BIND",
    "OWNPG_CONFIG",
    "OWNPG_DATABASE",
    "OWNPG_DSN",
    "OWNPG_MODE",
    "OWNPG_OAUTH_AUDIENCE",
    "OWNPG_OAUTH_ISSUER",
    "OWNPG_OAUTH_JWKS_URL",
    "OWNPG_PROFILE",
    "OWNPG_REQUIRE_MIGRATION_APPROVAL",
    "OWNPG_SCHEMA",
    "OWNPG_SSLMODE",
    "OWNPG_STRICT_ROLE",
    "OWNPG_TOOLS",
    "OWNPG_TRUSTED_PROXIES",
    "OWNPG_USER",
];

const OTHER_WORDS: [(&str, &str); 16] = [
    ("READ_ONLY", "OWNPG_MODE"),
    ("READONLY", "OWNPG_MODE"),
    ("READ_WRITE", "OWNPG_MODE"),
    ("WRITE", "OWNPG_MODE"),
    ("ACCESS", "OWNPG_MODE"),
    ("DATABASE_URL", "OWNPG_DSN"),
    ("CONNECTION", "OWNPG_DSN"),
    ("TOKEN", "OWNPG_BEARER_TOKENS_FILE"),
    ("ROLE", "OWNPG_USER"),
    ("MASKING", "OWNPG_ALLOW_MASKING_CHANGES"),
    ("APPROVAL", "OWNPG_REQUIRE_MIGRATION_APPROVAL"),
    ("PROXY", "OWNPG_TRUSTED_PROXIES"),
    ("ORIGIN", "OWNPG_ALLOWED_ORIGINS"),
    ("SCHEMA", "OWNPG_SCHEMA"),
    ("TOOL", "OWNPG_TOOLS"),
    ("SSL", "OWNPG_SSLMODE"),
];

const SCRIPT_PREFIXES: [&str; 7] = [
    "OWNPG_TEST_",
    "OWNPG_SKIP_",
    "OWNPG_BUILD_",
    "OWNPG_REHEARSE_",
    "OWNPG_MINISIGN_",
    "OWNPG_WINDOWS_SIGN_",
    "OWNPG_NOTARY_",
];

const BUNDLE_VARIABLE: &str = "OWNPG_BUNDLE";
const OPTIONAL_IN_THE_BUNDLE: [&str; 2] = ["OWNPG_SCHEMA", "OWNPG_TOOLS"];

const SCRIPT_VARIABLES: [&str; 17] = [
    "OWNPG_ALLOW_PARTIAL",
    "OWNPG_BASH_REEXEC",
    "OWNPG_CODESIGN_IDENTITY",
    "OWNPG_DISABLE_UPDATE",
    "OWNPG_DOWNLOAD_URL",
    "OWNPG_GITHUB_TOKEN",
    "OWNPG_HOMEBREW_TAP",
    "OWNPG_INSTALLER_GHE_BASE_URL",
    "OWNPG_INSTALLER_GITHUB_BASE_URL",
    "OWNPG_INSTALL_DIR",
    "OWNPG_NO_MODIFY_PATH",
    "OWNPG_PRINT_QUIET",
    "OWNPG_PRINT_VERBOSE",
    "OWNPG_PROTOCOL_VERSION",
    "OWNPG_STALE_DAYS",
    "OWNPG_UNMANAGED_INSTALL",
    "OWNPG_VERSION",
];

pub(super) const UNKNOWN_VARIABLE: &str = "variable_unknown";
pub(super) const UNKNOWN_ACCESS_VARIABLE: &str = "access_variable_unknown";
pub(super) const EMPTY_ACCESS_VARIABLE: &str = "access_variable_empty";

fn is_known(name: &str) -> bool {
    VARIABLES.contains(&name)
        || name == REMOVED_REQUEST_LIMIT_VARIABLE
        || name == BUNDLE_VARIABLE
        || SCRIPT_VARIABLES.contains(&name)
        || SCRIPT_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn nearest(name: &str) -> Option<&'static str> {
    let wanted = name.to_ascii_uppercase();
    let word = wanted.strip_prefix(PREFIX).unwrap_or(&wanted);
    let allowed = match word.len() {
        0..=4 => 1,
        5..=8 => 2,
        _ => 3,
    };
    VARIABLES
        .into_iter()
        .map(|known| (strsim::damerau_levenshtein(known, &wanted), known))
        .min()
        .filter(|(distance, _)| *distance <= allowed)
        .map(|(_, known)| known)
        .or_else(|| {
            OTHER_WORDS
                .into_iter()
                .find(|(part, _)| word.contains(part))
                .map(|(_, known)| known)
        })
}

pub(super) fn empty_access_variables(env: &Environment) -> Vec<Warning> {
    let is_the_bundle = env.var(BUNDLE_VARIABLE).is_some();
    ACCESS_VARIABLES
        .into_iter()
        .filter(|name| env.is_empty_but_set(name))
        .filter(|name| !(is_the_bundle && OPTIONAL_IN_THE_BUNDLE.contains(name)))
        .map(|name| Warning {
            code: EMPTY_ACCESS_VARIABLE,
            message: format!(
                "the variable {name} is empty, so it does nothing and what holds without it counts; give it a value or remove it"
            ),
        })
        .collect()
}

pub(super) fn unknown_variables(env: &Environment) -> Vec<Warning> {
    env.names_with_prefix(PREFIX)
        .filter(|name| !is_known(name))
        .map(|name| {
            let meant = nearest(name);
            let is_about_access = meant.is_some_and(|known| ACCESS_VARIABLES.contains(&known));
            Warning {
                code: if is_about_access {
                    UNKNOWN_ACCESS_VARIABLE
                } else {
                    UNKNOWN_VARIABLE
                },
                message: match meant {
                    Some(known) => format!(
                        "the variable {name} is no setting of OwnPG and does nothing; did you mean {known}?"
                    ),
                    None => format!(
                        "the variable {name} is no setting of OwnPG and does nothing; `ownpg man` lists every variable"
                    ),
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_misspelt_variable_is_named_with_the_right_one_and_never_with_its_value() {
        for (name, meant, code) in [
            ("OWNPG_MOD", "OWNPG_MODE?", UNKNOWN_ACCESS_VARIABLE),
            ("OWNPG_READ_ONLY", "OWNPG_MODE?", UNKNOWN_ACCESS_VARIABLE),
            ("ownpg_mode", "OWNPG_MODE?", UNKNOWN_ACCESS_VARIABLE),
            ("OWNPG_SHCEMA", "OWNPG_SCHEMA?", UNKNOWN_ACCESS_VARIABLE),
            (
                "OWNPG_ALLOWED_SCHEMAS",
                "OWNPG_SCHEMA?",
                UNKNOWN_ACCESS_VARIABLE,
            ),
            ("OWNPG_TOOL_GROUP", "OWNPG_TOOLS?", UNKNOWN_ACCESS_VARIABLE),
            (
                "OWNPG_AUTH_TOKEN",
                "OWNPG_BEARER_TOKENS_FILE?",
                UNKNOWN_ACCESS_VARIABLE,
            ),
            ("OWNPG_ROWCAP", "OWNPG_ROW_CAP?", UNKNOWN_VARIABLE),
            ("OWNPG_COLOUR", "`ownpg man`", UNKNOWN_VARIABLE),
        ] {
            let env = Environment::default().with_var(name, "hunter2");
            let warnings = unknown_variables(&env);
            assert_eq!(warnings.len(), 1, "{name}");
            assert_eq!(warnings[0].code, code, "{name}");
            let message = &warnings[0].message;
            assert!(
                message.contains(name) && message.contains(meant),
                "{message}"
            );
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[test]
    fn an_empty_variable_about_access_is_named_and_any_other_is_quiet() {
        for name in ACCESS_VARIABLES {
            let warnings = empty_access_variables(&Environment::default().with_var(name, " "));
            assert_eq!(warnings.len(), 1, "{name}");
            assert_eq!(warnings[0].code, EMPTY_ACCESS_VARIABLE);
            assert!(warnings[0].message.contains(name), "{:?}", warnings[0]);
        }
        let quiet = Environment::default()
            .with_var("OWNPG_MODE", "read-only")
            .with_var("OWNPG_ROW_CAP", "");
        assert_eq!(empty_access_variables(&quiet), Vec::new());
        let bundle = Environment::default()
            .with_var(BUNDLE_VARIABLE, "1")
            .with_var("OWNPG_SCHEMA", "")
            .with_var("OWNPG_TOOLS", "")
            .with_var("OWNPG_MODE", "");
        let warnings = empty_access_variables(&bundle);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("OWNPG_MODE"));
        assert_eq!(unknown_variables(&bundle), Vec::new());
    }

    #[test]
    fn every_name_that_the_installers_read_is_known() {
        for name in [
            "OWNPG_DISABLE_UPDATE",
            "OWNPG_DOWNLOAD_URL",
            "OWNPG_GITHUB_TOKEN",
            "OWNPG_INSTALLER_GHE_BASE_URL",
            "OWNPG_INSTALLER_GITHUB_BASE_URL",
            "OWNPG_INSTALL_DIR",
            "OWNPG_NO_MODIFY_PATH",
            "OWNPG_PRINT_QUIET",
            "OWNPG_PRINT_VERBOSE",
            "OWNPG_UNMANAGED_INSTALL",
        ] {
            let env = Environment::default().with_var(name, "x");
            assert_eq!(unknown_variables(&env), Vec::new(), "{name}");
        }
    }

    #[test]
    fn every_variable_that_the_documents_tell_people_to_set_is_known() {
        const MISSPELT_ON_PURPOSE: [&str; 2] = ["OWNPG_MOD", "OWNPG_READ_ONLY"];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut documents = vec![root.join("README.md")];
        documents.extend(
            std::fs::read_dir(root.join("docs"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|found| found.path())
                .filter(|path| path.extension().is_some_and(|kind| kind == "md")),
        );
        for document in documents {
            let Ok(text) = std::fs::read_to_string(&document) else {
                continue;
            };
            for (start, _) in text.match_indices(PREFIX) {
                let name: String = text[start..]
                    .chars()
                    .take_while(|letter| letter.is_ascii_alphanumeric() || *letter == '_')
                    .collect();
                assert!(
                    name == PREFIX || is_known(&name) || MISSPELT_ON_PURPOSE.contains(&&*name),
                    "{} names {name}",
                    document.display()
                );
            }
        }
    }

    #[test]
    fn known_empty_and_foreign_variables_are_quiet() {
        let mut env = Environment::default()
            .with_var("OWNPG_TEST_DSN", "x")
            .with_var("OWNPG_SKIP_NPM", "1")
            .with_var("OWNPG_INSTALL_DIR", "/x")
            .with_var("OWNPG_MODEL", " ")
            .with_var("PGMODE", "x")
            .with_var(REMOVED_REQUEST_LIMIT_VARIABLE, "5");
        for name in VARIABLES {
            env = env.with_var(name, "x");
        }
        assert_eq!(unknown_variables(&env), Vec::new());
        assert!(ACCESS_VARIABLES.iter().all(|name| VARIABLES.contains(name)));
        assert!(OTHER_WORDS.iter().all(|(_, name)| VARIABLES.contains(name)));
    }
}
