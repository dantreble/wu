//! Checks the `extensions/unreal` assets with Wu's own parsers, since the
//! extension itself only runs inside Wu.

use serde_json::Value;
use std::path::PathBuf;

fn extension_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extensions/unreal")
}

#[test]
fn snippets_parse_with_wus_snippet_parser() {
    let contents = std::fs::read_to_string(extension_dir().join("snippets/c++.json")).unwrap();
    let file: serde_json::Map<String, Value> = serde_json_lenient::from_str(&contents).unwrap();
    assert!(file.len() >= 10);
    for (name, snippet) in file {
        assert!(snippet["prefix"].is_string(), "{name}: prefix");
        let body = match &snippet["body"] {
            Value::String(body) => body.clone(),
            Value::Array(lines) => lines
                .iter()
                .map(|line| line.as_str().unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
            other => panic!("{name}: unexpected body {other}"),
        };
        snippet::Snippet::parse(&body).unwrap_or_else(|err| panic!("{name}: {err}"));
    }
}

#[test]
fn specifier_completions_are_valid_snippets() {
    for insert in ["meta = ($1)", "Category = \"$1\"", "EditAnywhere"] {
        snippet::Snippet::parse(insert).unwrap();
    }
}

#[test]
fn schemas_are_valid_json() {
    for name in ["uproject", "uplugin"] {
        let path = extension_dir().join(format!("schemas/{name}.schema.json"));
        let schema: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["Modules"].is_object());
    }
}

#[test]
fn manifest_declares_cpp_language_server_and_snippets() {
    let manifest = std::fs::read_to_string(extension_dir().join("extension.toml")).unwrap();
    assert!(manifest.contains("[language_servers.unreal-ls]"));
    assert!(manifest.contains("languages = [\"C++\"]"));
    assert!(manifest.contains("snippets = \"./snippets/c++.json\""));
    assert!(extension_dir().join("snippets/c++.json").exists());
}
