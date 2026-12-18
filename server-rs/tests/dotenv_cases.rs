//! The port of dotenv's parser against what the real package reads: `fixtures/dotenv-cases.json`
//! is written by `tools/dotenv-cases.js` with the dotenv the Node server uses, and
//! `test/dotenv-cases.test.js` fails when the installed package no longer agrees with it.

use lepsi_rozvrh_server::dotenv;
use serde_json::Value;
use std::collections::BTreeMap;

fn cases() -> Vec<(String, BTreeMap<String, String>)> {
    let text = include_str!("fixtures/dotenv-cases.json");
    let cases: Vec<Value> = serde_json::from_str(text).expect("the fixture is JSON");
    cases
        .into_iter()
        .map(|case| {
            let src = case["src"].as_str().expect("src").to_string();
            let parsed = case["parsed"]
                .as_object()
                .expect("parsed")
                .iter()
                .map(|(key, value)| (key.clone(), value.as_str().expect("a string value").to_string()))
                .collect();
            (src, parsed)
        })
        .collect()
}

#[test]
fn every_case_reads_as_the_node_package_reads_it() {
    let cases = cases();
    assert!(cases.len() > 2000, "the fixture is whole: {}", cases.len());
    let mut wrong = Vec::new();
    for (src, expected) in &cases {
        let got: BTreeMap<String, String> = dotenv::parse(src).expect("no case holds U+2028/U+2029").into_iter().collect();
        if &got != expected {
            wrong.push(format!("{src:?}\n  dotenv: {expected:?}\n  here:   {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{} of {} cases differ:\n{}", wrong.len(), cases.len(), wrong[..wrong.len().min(15)].join("\n"));
}

#[test]
fn the_order_of_first_appearance_is_kept() {
    let pairs = dotenv::parse("B=1\nA=2\nB=3\n").unwrap();
    assert_eq!(pairs, vec![("B".to_string(), "3".to_string()), ("A".to_string(), "2".to_string())]);
}
