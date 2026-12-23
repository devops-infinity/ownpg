use serde_json::{Value, json};

use super::table::{GONE_TOOLS, GONE_TOOLS_WHY, WHOLE_BACKUP_WHY};
use super::{Edited, Reading};

fn without_gone_tools(document: &mut Value) -> Vec<String> {
    let mut changes = Vec::new();
    let callers = document.get_mut("callers").and_then(Value::as_object_mut);
    for (caller, rule) in callers.into_iter().flatten() {
        let Some(tools) = rule.get_mut("tools").and_then(Value::as_array_mut) else {
            continue;
        };
        for gone in GONE_TOOLS {
            let before = tools.len();
            tools.retain(|tool| tool.as_str() != Some(gone));
            if tools.len() < before {
                changes.push(format!("removed {gone} from the tools of {caller}"));
            }
        }
    }
    changes
}

fn cut_from_lists(text: &str, name: &str) -> String {
    let quoted = format!("\"{name}\"");
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(&quoted) {
        let (above, found) = rest.split_at(at);
        let below = found.get(quoted.len()..).unwrap_or_default();
        kept.push_str(above);
        let is_first = kept.trim_end().ends_with('[');
        let is_later = kept.trim_end().ends_with(',');
        let next = below.trim_start();
        if is_first && next.starts_with(',') {
            rest = next
                .strip_prefix(',')
                .unwrap_or(next)
                .trim_start_matches([' ', '\t']);
        } else if is_later && next.starts_with([',', ']']) {
            let end = kept.trim_end().len().saturating_sub(1);
            kept.truncate(end);
            rest = below;
        } else if is_first && next.starts_with(']') {
            rest = below;
        } else {
            kept.push_str(&quoted);
            rest = below;
        }
    }
    kept.push_str(rest);
    kept
}

pub(super) fn read_callers(text: &str) -> Reading {
    let Ok(mut wanted) = serde_json::from_str::<Value>(text) else {
        return Reading::NotOurs;
    };
    let changes = without_gone_tools(&mut wanted);
    if changes.is_empty() {
        return Reading::Current;
    }
    let edited = GONE_TOOLS
        .iter()
        .fold(text.to_owned(), |text, name| cut_from_lists(&text, name));
    if serde_json::from_str::<Value>(&edited).ok() != Some(wanted) {
        return Reading::NotOurs;
    }
    Reading::Edited(Edited {
        text: edited,
        changes,
        reasons: vec![GONE_TOOLS_WHY.to_owned()],
    })
}

pub(super) fn read_backup_policy(text: &str) -> Reading {
    let Ok(mut document) = serde_json::from_str::<Value>(text) else {
        return Reading::NotOurs;
    };
    let Some(policy) = document
        .as_object_mut()
        .filter(|policy| policy.contains_key("schedule_hours"))
    else {
        return Reading::NotOurs;
    };
    if policy.contains_key("schema") {
        return Reading::Current;
    }
    policy.insert("schema".to_owned(), json!(null));
    let Ok(text) = serde_json::to_string_pretty(&document) else {
        return Reading::NotOurs;
    };
    Reading::Edited(Edited {
        text,
        changes: vec!["the policy now covers the whole database".to_owned()],
        reasons: vec![WHOLE_BACKUP_WHY.to_owned()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gone_tool_leaves_every_list_and_the_layout_stays() {
        let text = "{\n  \"callers\": {\n    \"ana\": { \"tools\": [\"pg_explain_write\", \"pg_count\"], \"callsPerDay\": 5 },\n    \"bob\": { \"tools\": [\"pg_count\",\n      \"pg_explain_write\"] },\n    \"cid\": { \"tools\": [\"pg_explain_write\"] }\n  }\n}\n";
        let Reading::Edited(edited) = read_callers(text) else {
            panic!("the list changes");
        };
        assert_eq!(
            edited.text,
            "{\n  \"callers\": {\n    \"ana\": { \"tools\": [\"pg_count\"], \"callsPerDay\": 5 },\n    \"bob\": { \"tools\": [\"pg_count\"] },\n    \"cid\": { \"tools\": [] }\n  }\n}\n"
        );
        assert_eq!(edited.changes.len(), 3);
        assert_eq!(read_callers(&edited.text), Reading::Current);
        assert_eq!(read_callers("{ not json"), Reading::NotOurs);
        let named_like_it = r#"{"callers": {"pg_explain_write": {"tools": ["pg_count"]}}}"#;
        assert_eq!(read_callers(named_like_it), Reading::Current);
    }

    #[test]
    fn a_policy_of_an_earlier_version_covers_the_whole_database_from_now_on() {
        let Reading::Edited(edited) =
            read_backup_policy(r#"{"schedule_hours": 24, "keep": 2, "format": "plain"}"#)
        else {
            panic!("the policy changes");
        };
        let policy: Value = serde_json::from_str(&edited.text).unwrap();
        assert_eq!(
            policy,
            json!({"schedule_hours": 24, "keep": 2, "format": "plain", "schema": null})
        );
        assert_eq!(read_backup_policy(&edited.text), Reading::Current);
        assert_eq!(read_backup_policy("[]"), Reading::NotOurs);
    }
}
