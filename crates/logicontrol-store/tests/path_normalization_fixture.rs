// SPDX-License-Identifier: GPL-3.0-or-later

//! `fixtures/legacy/path_normalization.json`. This binary holds a single test
//! because it changes the process current directory, which the fixture's
//! `cwd_dependent` rows are defined against (`{BASE}\cwd\work`).

mod common;

use common::fixture;
use logicontrol_store::{PathError, eq_ordinal_ignore_case, normalize_executable_path};
use serde_json::Value;

fn expected_error(type_name: &str) -> &'static [PathError] {
    match type_name {
        "System.ArgumentException" => &[
            PathError::Required,
            PathError::InvalidCharacter,
            PathError::NotExecutable,
        ],
        "System.ArgumentOutOfRangeException" => &[PathError::TooLong],
        other => panic!("unexpected error type {other}"),
    }
}

#[test]
fn path_normalization_matches_legacy_fixture() {
    let fixture: Value =
        serde_json::from_slice(&std::fs::read(fixture("path_normalization.json")).unwrap())
            .unwrap();
    let base = tempfile::tempdir().unwrap();
    let base_path = std::fs::canonicalize(base.path()).unwrap();
    // `canonicalize` yields a `\\?\` path; strip it for textual substitution.
    let base_text = base_path
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned();
    let cwd = format!(r"{base_text}\cwd\work");
    std::fs::create_dir_all(&cwd).unwrap();
    std::env::set_current_dir(&cwd).unwrap();
    let drive = &cwd[..2];

    let mut checked = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let mut input = case["input"].as_str().unwrap().to_owned();
        let note = case["note"].as_str().unwrap();
        let cwd_dependent = case["cwd_dependent"].as_bool().unwrap();
        // "drive-relative on the cwd drive" was recorded with a C: cwd.
        if cwd_dependent && input.starts_with("C:") && !input.starts_with(r"C:\") {
            input = format!("{drive}{}", &input[2..]);
        }
        let result = normalize_executable_path(&input);
        match (&case["normalized"], &case["error"]) {
            (Value::String(expected), Value::Null) => {
                let expected = expected
                    .replace(r"{BASE}\cwd", &format!(r"{base_text}\cwd"))
                    .replace("{CWD_DRIVE}", drive)
                    .replace("{CWD}", &cwd)
                    .replace("{BASE}", &base_text);
                assert_eq!(
                    result.as_deref(),
                    Ok(expected.as_str()),
                    "{note}: {input:?}"
                );
            }
            (Value::Null, Value::Object(error)) => {
                let allowed = expected_error(error["type"].as_str().unwrap());
                match result {
                    Err(actual) => assert!(
                        allowed.contains(&actual),
                        "{note}: {input:?} gave {actual:?}, legacy {error:?}"
                    ),
                    Ok(value) => panic!("{note}: {input:?} gave {value:?}, legacy {error:?}"),
                }
            }
            other => panic!("malformed case {other:?}"),
        }
        checked += 1;
    }

    let mut pairs = 0;
    for pair in fixture["case_insensitive_equal"].as_array().unwrap() {
        let a = normalize_executable_path(pair["a"].as_str().unwrap()).unwrap();
        let b = normalize_executable_path(pair["b"].as_str().unwrap()).unwrap();
        assert_eq!(a, pair["normalized_a"].as_str().unwrap());
        assert_eq!(b, pair["normalized_b"].as_str().unwrap());
        let equal = eq_ordinal_ignore_case(&a, &b);
        assert_eq!(
            equal,
            pair["ordinal_ignore_case_equal"].as_bool().unwrap(),
            "{a:?} vs {b:?}"
        );
        assert_eq!(
            equal,
            pair["same_executable"].as_bool().unwrap(),
            "{a:?} vs {b:?}"
        );
        pairs += 1;
    }
    std::env::set_current_dir(env!("CARGO_MANIFEST_DIR")).unwrap();
    println!("path cases checked: {checked}, equality pairs: {pairs}");
}
