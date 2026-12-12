use serde_json::{Value, json};

use crate::output::emit;

const LOCKFILE: &str = include_str!(concat!(env!("OUT_DIR"), "/Cargo.lock"));

#[derive(Debug, Default)]
struct Locked {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

pub(crate) fn document() -> Value {
    let mut components: Vec<Value> = packages(LOCKFILE)
        .into_iter()
        .filter(|package| package.source.is_some())
        .map(|package| {
            let mut component = json!({
                "type": "library",
                "name": package.name,
                "version": package.version,
                "purl": format!("pkg:cargo/{}@{}", package.name, package.version),
            });
            if let Some(checksum) = package.checksum
                && let Some(object) = component.as_object_mut()
            {
                object.insert(
                    "hashes".to_owned(),
                    json!([{ "alg": "SHA-256", "content": checksum }]),
                );
            }
            component
        })
        .collect();
    components.sort_by(|left, right| {
        let left = left["purl"].as_str().unwrap_or_default();
        let right = right["purl"].as_str().unwrap_or_default();
        left.cmp(right)
    });
    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "name": "ownpg",
                "version": ownpg_core::VERSION,
            }
        },
        "components": components,
    })
}

pub(crate) fn print() -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&document()).unwrap_or_default();
    emit(|out| {
        out.write_all(text.as_bytes())?;
        out.write_all(b"\n")
    })
}

fn packages(lock: &str) -> Vec<Locked> {
    let mut packages = Vec::new();
    let mut current: Option<Locked> = None;
    for line in lock.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            if let Some(package) = current.take() {
                packages.push(package);
            }
            current = Some(Locked::default());
            continue;
        }
        let Some(package) = current.as_mut() else {
            continue;
        };
        if let Some(value) = line.strip_prefix("name = \"") {
            package.name = value.trim_end_matches('"').to_owned();
        } else if let Some(value) = line.strip_prefix("version = \"") {
            package.version = value.trim_end_matches('"').to_owned();
        } else if let Some(value) = line.strip_prefix("source = \"") {
            package.source = Some(value.trim_end_matches('"').to_owned());
        } else if let Some(value) = line.strip_prefix("checksum = \"") {
            package.checksum = Some(value.trim_end_matches('"').to_owned());
        }
    }
    if let Some(package) = current.take() {
        packages.push(package);
    }
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[[package]]
name = "ownpg"
version = "0.1.2"
dependencies = ["serde"]

[[package]]
name = "serde"
version = "1.0.230"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abc123"

[[package]]
name = "toml"
version = "1.2.3+spec-1.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "def456"
"#;

    #[test]
    fn the_parser_keeps_registry_packages_with_their_hash() {
        let parsed = packages(SAMPLE);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].name, "serde");
        assert_eq!(parsed[1].checksum.as_deref(), Some("abc123"));
        assert_eq!(parsed[2].version, "1.2.3+spec-1.1.0");
    }

    #[test]
    fn the_embedded_lockfile_becomes_one_component_per_registry_package() {
        let document = document();
        let components = document["components"].as_array().expect("components");
        assert!(components.len() > 100, "{}", components.len());
        assert_eq!(document["bomFormat"], "CycloneDX");
        assert!(components.iter().all(|component| {
            component["purl"]
                .as_str()
                .is_some_and(|purl| purl.starts_with("pkg:cargo/"))
        }));
    }
}
