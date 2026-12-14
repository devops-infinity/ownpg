use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::output::emit;

const LOCKFILE: &str = include_str!(concat!(env!("OUT_DIR"), "/Cargo.lock"));
const LICENSES: &str = include_str!("sbom_licenses.json");

#[derive(Debug, Default)]
struct Locked {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    dependencies: Vec<String>,
}

pub(crate) fn document() -> Value {
    let packages = packages(LOCKFILE);
    let licenses: BTreeMap<String, String> = serde_json::from_str(LICENSES).unwrap_or_default();
    let mut references_by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for package in &packages {
        references_by_name
            .entry(package.name.clone())
            .or_default()
            .push(package_reference(package));
    }
    let mut components: Vec<Value> = packages
        .iter()
        .filter(|package| !(package.name == "ownpg" && package.source.is_none()))
        .map(|package| component(package, &licenses))
        .collect();
    components.sort_by(|left, right| {
        let left = left["bom-ref"].as_str().unwrap_or_default();
        let right = right["bom-ref"].as_str().unwrap_or_default();
        left.cmp(right)
    });
    let mut graph: Vec<(String, Value)> = packages
        .iter()
        .map(|package| {
            let reference = package_reference(package);
            let mut depends_on: Vec<String> = package
                .dependencies
                .iter()
                .filter_map(|dependency| resolve_dependency(dependency, &references_by_name))
                .collect();
            depends_on.sort();
            depends_on.dedup();
            (
                reference.clone(),
                json!({ "ref": reference, "dependsOn": depends_on }),
            )
        })
        .collect();
    graph.sort_by(|left, right| left.0.cmp(&right.0));
    let dependencies: Vec<Value> = graph.into_iter().map(|(_, entry)| entry).collect();
    let version = ownpg_core::VERSION;
    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.7",
        "version": 1,
        "metadata": {
            "tools": {
                "components": [
                    {
                        "type": "application",
                        "name": "ownpg",
                        "version": version,
                    }
                ]
            },
            "component": {
                "type": "application",
                "bom-ref": "ownpg",
                "name": "ownpg",
                "version": version,
                "purl": purl("ownpg", version),
                "licenses": license_choice("MIT OR Apache-2.0"),
            }
        },
        "components": components,
        "dependencies": dependencies,
    })
}

pub(crate) fn print() -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&document()).unwrap_or_default();
    emit(|out| {
        out.write_all(text.as_bytes())?;
        out.write_all(b"\n")
    })
}

fn package_reference(package: &Locked) -> String {
    if package.name == "ownpg" && package.source.is_none() {
        "ownpg".to_owned()
    } else {
        purl(&package.name, &package.version)
    }
}

fn purl(name: &str, version: &str) -> String {
    format!("pkg:cargo/{name}@{version}")
}

fn resolve_dependency(
    spec: &str,
    references_by_name: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let mut parts = spec.split_whitespace();
    let name = parts.next()?;
    let version = parts.next();
    let candidates = references_by_name.get(name)?;
    if let Some(version) = version {
        let wanted = purl(name, version);
        return candidates
            .iter()
            .find(|reference| **reference == wanted)
            .cloned();
    }
    if candidates.len() == 1 {
        candidates.first().cloned()
    } else {
        None
    }
}

fn component(package: &Locked, licenses: &BTreeMap<String, String>) -> Value {
    let reference = package_reference(package);
    let mut component = json!({
        "type": "library",
        "bom-ref": reference.clone(),
        "name": package.name,
        "version": package.version,
        "purl": reference,
    });
    if let Some(checksum) = &package.checksum
        && let Some(object) = component.as_object_mut()
    {
        object.insert(
            "hashes".to_owned(),
            json!([{ "alg": "SHA-256", "content": checksum }]),
        );
    }
    let key = format!("{}@{}", package.name, package.version);
    if let Some(expression) = licenses
        .get(&key)
        .map(String::as_str)
        .or_else(|| package.source.is_none().then_some("MIT OR Apache-2.0"))
        && let Some(object) = component.as_object_mut()
    {
        object.insert("licenses".to_owned(), license_choice(expression));
    }
    component
}

fn license_choice(expression: &str) -> Value {
    let normalized = expression.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.split_whitespace().count() == 1 && !normalized.contains('/') {
        json!([{ "license": { "id": normalized } }])
    } else {
        json!([{ "expression": normalized }])
    }
}

fn packages(lock: &str) -> Vec<Locked> {
    let mut packages = Vec::new();
    let mut current: Option<Locked> = None;
    let mut in_dependencies = false;
    for line in lock.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            if let Some(package) = current.take() {
                packages.push(package);
            }
            current = Some(Locked::default());
            in_dependencies = false;
            continue;
        }
        let Some(package) = current.as_mut() else {
            continue;
        };
        if in_dependencies {
            if line == "]" {
                in_dependencies = false;
            } else {
                let entry = line.trim_end_matches(',').trim().trim_matches('"');
                if !entry.is_empty() {
                    package.dependencies.push(entry.to_owned());
                }
            }
            continue;
        }
        if line.starts_with("dependencies = [") {
            let rest = line.trim_start_matches("dependencies = [").trim();
            if rest == "]" {
                continue;
            }
            if let Some(inline) = rest.strip_suffix(']') {
                for token in inline.split(',') {
                    let entry = token.trim().trim_matches('"');
                    if !entry.is_empty() {
                        package.dependencies.push(entry.to_owned());
                    }
                }
            } else {
                in_dependencies = true;
            }
            continue;
        }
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
    use std::collections::BTreeSet;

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
        assert_eq!(parsed[0].dependencies, vec!["serde"]);
    }

    #[test]
    fn a_multiline_dependency_list_is_read_in_full() {
        let parsed = packages(
            r#"
[[package]]
name = "ownpg"
version = "2.0.0"
dependencies = [
 "clap",
 "serde 1.0.230",
]
"#,
        );
        assert_eq!(parsed[0].dependencies, vec!["clap", "serde 1.0.230"]);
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

    #[test]
    fn the_document_is_cyclonedx_1_7_with_tools_licenses_and_a_graph() {
        let document = document();
        assert_eq!(document["specVersion"], "1.7");
        let tools = document["metadata"]["tools"]["components"]
            .as_array()
            .expect("tools");
        assert_eq!(tools[0]["name"], "ownpg");
        let components = document["components"].as_array().expect("components");
        assert!(components.iter().all(|component| {
            component["bom-ref"].is_string()
                && component["licenses"]
                    .as_array()
                    .is_some_and(|licenses| !licenses.is_empty())
        }));
        let dependencies = document["dependencies"].as_array().expect("dependencies");
        let references: BTreeSet<&str> = dependencies
            .iter()
            .filter_map(|entry| entry["ref"].as_str())
            .collect();
        assert!(references.contains("ownpg"));
        for component in components {
            let reference = component["bom-ref"].as_str().expect("bom-ref");
            assert!(references.contains(reference), "{reference}");
        }
        for entry in dependencies {
            for dependency in entry["dependsOn"].as_array().expect("dependsOn") {
                let reference = dependency.as_str().expect("dependsOn item");
                assert!(references.contains(reference), "{reference}");
            }
        }
        let root = dependencies
            .iter()
            .find(|entry| entry["ref"] == "ownpg")
            .expect("root");
        assert!(
            root["dependsOn"]
                .as_array()
                .expect("dependsOn")
                .iter()
                .any(|item| {
                    item.as_str() == Some(&format!("pkg:cargo/ownpg-core@{}", ownpg_core::VERSION))
                })
        );
        let serde = components
            .iter()
            .find(|component| component["name"] == "serde")
            .expect("serde");
        assert_eq!(
            serde["licenses"],
            json!([{ "expression": "MIT OR Apache-2.0" }])
        );
    }

    #[test]
    fn a_license_expression_with_one_identifier_uses_the_license_id() {
        assert_eq!(
            license_choice("MIT"),
            json!([{ "license": { "id": "MIT" } }])
        );
        assert_eq!(
            license_choice("MIT  OR  Apache-2.0"),
            json!([{ "expression": "MIT OR Apache-2.0" }])
        );
    }
}
