use super::toml_edit_in_place::{GoneKey, OldDefault, Release, Table};

const V2_0_0: Release = Release {
    version: "2.0.0",
    at: "2026-12-14T15:05:26Z",
};

pub(crate) const PROFILES: Table = Table {
    form_key: "format",
    form: super::super::PROFILE_FORMAT as i64,
    gone_keys: &[
        GoneKey {
            path: "profiles.*.audit_keep_files",
            gone_in: "1.0.0",
            new_key: Some("audit_keep_file_count"),
            why: "the name says that it is a count",
        },
        GoneKey {
            path: "profiles.*.http.older_client_sessions",
            gone_in: "1.0.0",
            new_key: Some("allow_older_client_sessions"),
            why: "the name says that it allows something",
        },
        GoneKey {
            path: "profiles.*.http.rate_limit_per_minute",
            gone_in: "6.0.0",
            new_key: None,
            why: "OwnPG does not limit requests; a reverse proxy can",
        },
    ],
    old_defaults: &[OldDefault {
        path: "profiles.*.http.max_connections",
        old_value: "4294967295",
        until: V2_0_0,
        why: "it was the default until 2.0.0, and today it is 256",
    }],
};

pub(crate) const GONE_TOOLS: [&str; 1] = ["pg_explain_write"];
pub(crate) const GONE_TOOLS_WHY: &str = "pg_explain does the work of pg_explain_write since 5.0.0; name it where a caller should have it";
pub(crate) const WHOLE_BACKUP_WHY: &str = "a backup under the policy holds the whole database now, not only the default schema; store the policy with `schema` for one schema";

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::profile::key_reference;

    const EVERY_DEFAULT: &str = include_str!("every_default.txt");

    const KEYS_THAT_STAY: [(&str, &str); 4] = [
        (
            "profiles.*.mode",
            "read-only was the default until 5.0.0, and today it is read-write: removing it opens the server",
        ),
        (
            "profiles.*.allow_masking_changes",
            "false was the default until 5.0.0: removing it opens the masking rules",
        ),
        (
            "profiles.*.audit_on_failure",
            "refuse-writes was the default until 6.0.0: removing it lets unrecorded changes through",
        ),
        (
            "profiles.*.audit_keep_days",
            "366 was the default until 6.0.0, and today it is 7: removing it deletes audit logs",
        ),
    ];

    fn keys_of_today() -> Vec<String> {
        let mut keys: Vec<String> = key_reference()
            .into_iter()
            .flat_map(|table| {
                let prefix = table.table.replace("<name>", "*");
                table
                    .keys
                    .into_iter()
                    .map(move |key| format!("{prefix}.{key}"))
            })
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn a_changed_key_or_default_has_its_entry_in_the_table() {
        let settings = crate::config::Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_SSH", "me@bastion");
        let (settings, _) = crate::config::resolve(
            crate::config::FlagLayer::default(),
            crate::config::Sources {
                env: &settings,
                paths: crate::config::AppPaths::from_base("/c".into(), "/d".into()),
                keychain: None,
            },
        )
        .unwrap();
        let shown: BTreeMap<String, String> = crate::config::describe::describe(&settings)
            .into_iter()
            .map(|line| {
                let own_name = format!("ownpg/{}", crate::VERSION);
                let text = line.text.replace(&own_name, "ownpg/VERSION");
                (line.name, text.replace('\\', "/"))
            })
            .collect();
        let named = |key: &str| {
            let bare = key
                .trim_start_matches("profiles.*.")
                .replace("_seconds", "");
            shown.get(&bare).cloned().unwrap_or_default()
        };
        let today: String = keys_of_today()
            .iter()
            .map(|key| format!("{key} = {}\n", named(key)).replace(" = \n", "\n"))
            .collect();
        assert_eq!(
            today, EVERY_DEFAULT,
            "a key or a default changed: put its old form into the table of the upkeep (or into KEYS_THAT_STAY with the reason), then write every_default.txt anew"
        );
    }

    #[test]
    fn the_table_names_no_key_of_today_as_gone_and_drops_no_guard() {
        let today = keys_of_today();
        for gone in PROFILES.gone_keys {
            assert!(!today.contains(&gone.path.to_owned()), "{}", gone.path);
            if let Some(new_key) = gone.new_key {
                let (folder, _) = gone.path.rsplit_once('.').unwrap();
                assert!(today.contains(&format!("{folder}.{new_key}")), "{new_key}");
            }
        }
        for old in PROFILES.old_defaults {
            assert!(today.contains(&old.path.to_owned()), "{}", old.path);
            assert!(!KEYS_THAT_STAY.iter().any(|(key, _)| *key == old.path));
        }
        for (key, _) in KEYS_THAT_STAY {
            assert!(today.contains(&key.to_owned()), "{key}");
        }
        for tool in GONE_TOOLS {
            assert!(crate::tool_specs::spec(tool).is_none(), "{tool}");
        }
    }
}
