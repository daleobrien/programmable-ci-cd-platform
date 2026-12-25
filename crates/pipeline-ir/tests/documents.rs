//! Whole documents: eCad's pipelines are read, and broken ones refused.

use std::fs;
use std::path::{Path, PathBuf};

use pipeline_ir::{Error, canonical, digest, parse, schema};
use serde_json::Value;

fn files(folder: &str) -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(folder);
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no files in {folder}");
    let name = |p: &PathBuf| p.file_stem().unwrap().to_str().unwrap().to_string();
    paths
        .iter()
        .map(|p| (name(p), fs::read_to_string(p).unwrap()))
        .collect()
}

#[test]
fn ecad_pipelines_are_valid() {
    let schema = jsonschema::validator_for(&schema()).unwrap();
    for (name, text) in files("valid") {
        let pipeline = parse(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(
            schema.is_valid(&value),
            "{name}: {:?}",
            schema.iter_errors(&value).next()
        );
        assert_eq!(
            serde_json::to_value(&pipeline).unwrap(),
            value,
            "{name} changed when written back"
        );
    }
}

/// Each case says what it should be refused for, and nothing else may be
/// wrong with it. `shape` cases must fail the JSON Schema as well.
#[test]
fn broken_documents_are_refused_for_the_right_reason() {
    let schema = jsonschema::validator_for(&schema()).unwrap();
    for (name, text) in files("invalid") {
        let case: Value = serde_json::from_str(&text).unwrap();
        let (expect, document) = (case["expect"].as_str().unwrap(), &case["document"]);
        let error = parse(&document.to_string()).expect_err(&name);
        if let Error::Invalid(problems) = &error {
            assert_eq!(problems.len(), 1, "{name}: {error}");
        }
        assert!(
            error.to_string().contains(expect),
            "{name}: expected {expect:?}, got: {error}"
        );
        let shape = !matches!(error, Error::Invalid(_));
        assert_eq!(
            !schema.is_valid(document),
            shape,
            "{name}: the schema and the parser disagree"
        );
    }
}

#[test]
fn a_key_given_twice_is_refused() {
    let (_, text) = files("valid").remove(0);
    let twice = text.replacen("\"web\": {", "\"core-arm\": {", 1);
    assert_ne!(text, twice);
    assert!(
        parse(&twice)
            .unwrap_err()
            .to_string()
            .contains("duplicate key 'core-arm'")
    );
}

#[test]
fn the_digest_ignores_layout_and_nothing_else() {
    let (_, text) = files("valid").remove(0);
    let pipeline = parse(&text).unwrap();
    let compact = parse(&canonical(&pipeline)).unwrap();
    assert_eq!(digest(&pipeline), digest(&compact));
    let mut changed = pipeline.clone();
    changed.jobs.values_mut().next().unwrap().timeout_seconds += 1;
    assert_ne!(digest(&pipeline), digest(&changed));
}

/// A change to this value breaks every stored digest: it needs a new IR
/// version.
#[test]
fn the_digest_is_stable() {
    let (_, text) = files("valid")
        .into_iter()
        .find(|(n, _)| n == "ecad-publish-web")
        .unwrap();
    assert_eq!(
        digest(&parse(&text).unwrap()),
        include_str!("ecad-publish-web.digest").trim()
    );
}

#[test]
fn the_committed_schema_is_current() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("pipeline-ir-0.1.schema.json");
    let committed: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(
        committed,
        schema(),
        "run: cargo run -p pipeline-ir --example schema > crates/pipeline-ir/pipeline-ir-0.1.schema.json"
    );
}
