use crate::ui::HelpPage;

pub(crate) const VARIABLES: &[(&str, &str)] = &[
    ("config", "OWNPG_CONFIG"),
    ("no-input", "OWNPG_NO_INPUT"),
    ("profile", "OWNPG_PROFILE"),
    ("mode", "OWNPG_MODE"),
    ("database", "OWNPG_DATABASE"),
    ("schema", "OWNPG_SCHEMA"),
    ("host", "OWNPG_HOST"),
    ("port", "OWNPG_PORT"),
    ("user", "OWNPG_USER"),
    ("sslmode", "OWNPG_SSLMODE"),
    ("sslrootcert", "OWNPG_SSLROOTCERT"),
    ("tools", "OWNPG_TOOLS"),
    ("strict-role", "OWNPG_STRICT_ROLE"),
    ("ssh", "OWNPG_SSH"),
    ("ssh-transport", "OWNPG_SSH_TRANSPORT"),
    ("ssh-trust-new-host", "OWNPG_SSH_TRUST_NEW_HOST"),
    ("bind", "OWNPG_BIND"),
    ("auth", "OWNPG_AUTH"),
    ("no-audit", "OWNPG_AUDIT=false"),
    ("audit-path", "OWNPG_AUDIT_PATH"),
    ("pg-bindir", "OWNPG_PG_BINDIR"),
    ("output-dir", "OWNPG_OUTPUT_DIR"),
];

const fn page(path: &'static str, examples: &'static [&'static str]) -> HelpPage {
    HelpPage {
        path,
        examples,
        groups: &[],
        note: "",
    }
}

pub(crate) const HELP_PAGES: &[HelpPage] = &[
    HelpPage {
        path: "",
        examples: &[
            "ownpg serve -d app",
            "ownpg doctor -d app",
            "ownpg config init",
            "ownpg skill install --to claude",
        ],
        groups: &[
            ("Serve and check", &["serve", "doctor", "health"]),
            ("Set up", &["config", "skill"]),
            ("Audit log", &["audit"]),
            (
                "About this program",
                &["version", "update", "man", "completions", "sbom"],
            ),
        ],
        note: "Help for one command: ownpg serve -h\n\
               Documentation: https://github.com/devops-infinity/ownpg-releases\n\
               Report a bug: https://github.com/devops-infinity/ownpg-releases/issues/new",
    },
    HelpPage {
        path: "serve",
        examples: &[
            "ownpg serve -d app",
            "ownpg serve -d app -m read-write --tools write,transactions",
            "ownpg serve -d app -m read-only --ssh deploy@bastion.example",
            "ownpg serve -d app --http --auth bearer --bind 127.0.0.1:8765",
        ],
        groups: &[],
        note: "Most options also read OWNPG_<NAME>, such as OWNPG_DATABASE.\n\
               OWNPG_SKILL_AUTO_INSTALL=off leaves the agent skill as it is at startup.",
    },
    page(
        "doctor",
        &[
            "ownpg doctor -d app",
            "ownpg doctor -p staging --format json",
        ],
    ),
    page(
        "health",
        &["ownpg health", "ownpg health --bind :9000 --live"],
    ),
    HelpPage {
        path: "config",
        examples: &[
            "ownpg config init",
            "ownpg config show -p staging",
            "ownpg config set-password staging",
        ],
        groups: &[
            ("Profile file", &["init", "show", "path"]),
            (
                "Stored secrets",
                &[
                    "set-password",
                    "unset-password",
                    "set-ssh-passphrase",
                    "unset-ssh-passphrase",
                ],
            ),
        ],
        note: "Help for one command: ownpg config show -h",
    },
    page(
        "config show",
        &[
            "ownpg config show -d app",
            "ownpg config show -p staging --format json",
        ],
    ),
    page(
        "config path",
        &["ownpg config path", "ownpg config path --format json"],
    ),
    page(
        "config init",
        &["ownpg config init --dry-run", "ownpg config init"],
    ),
    page(
        "config set-password",
        &[
            "ownpg config set-password staging --dry-run",
            "ownpg config set-password staging",
        ],
    ),
    page(
        "config unset-password",
        &[
            "ownpg config unset-password staging --dry-run",
            "ownpg config unset-password staging",
        ],
    ),
    page(
        "config set-ssh-passphrase",
        &[
            "ownpg config set-ssh-passphrase staging --dry-run",
            "ownpg config set-ssh-passphrase staging",
        ],
    ),
    page(
        "config unset-ssh-passphrase",
        &[
            "ownpg config unset-ssh-passphrase staging --dry-run",
            "ownpg config unset-ssh-passphrase staging",
        ],
    ),
    HelpPage {
        path: "audit",
        examples: &[
            "ownpg audit verify audit.jsonl",
            "ownpg audit export --file audit.jsonl --since 2026-12-01T00:00:00Z",
        ],
        groups: &[("Commands", &["verify", "export"])],
        note: "Help for one command: ownpg audit export -h",
    },
    page("audit verify", &["ownpg audit verify audit.jsonl"]),
    page(
        "audit export",
        &[
            "ownpg audit export --file audit.jsonl --since 2026-12-01T00:00:00Z",
            "ownpg audit export --file audit.jsonl --out december.jsonl",
        ],
    ),
    page("man", &["ownpg man", "ownpg man config show"]),
    HelpPage {
        path: "skill",
        examples: &[
            "ownpg skill",
            "ownpg skill install --to auto",
            "ownpg skill auto-install off",
        ],
        groups: &[("Commands", &["install", "auto-install"])],
        note: "With no command, ownpg skill prints the skill text.\n\
               Help for one command: ownpg skill install -h",
    },
    page(
        "skill install",
        &[
            "ownpg skill install --to auto",
            "ownpg skill install --to claude --dry-run",
            "ownpg skill install --to claude --force",
        ],
    ),
    HelpPage {
        path: "skill auto-install",
        examples: &[
            "ownpg skill auto-install status",
            "ownpg skill auto-install off",
        ],
        groups: &[("Commands", &["status", "on", "off"])],
        note: "OWNPG_SKILL_AUTO_INSTALL wins over the switch that these commands write.",
    },
    page("skill auto-install on", &["ownpg skill auto-install on"]),
    page("skill auto-install off", &["ownpg skill auto-install off"]),
    page(
        "skill auto-install status",
        &[
            "ownpg skill auto-install status",
            "ownpg skill auto-install status --format json",
        ],
    ),
    page("sbom", &["ownpg sbom"]),
    page("update", &["ownpg update", "ownpg update --format json"]),
    page(
        "completions",
        &["ownpg completions bash", "ownpg completions zsh"],
    ),
    page("version", &["ownpg version", "ownpg version --format json"]),
];
