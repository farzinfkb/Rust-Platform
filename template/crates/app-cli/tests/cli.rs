#![allow(clippy::expect_used, reason = "a failed test should panic")]

//! The operations CLI, run as a process.

use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_app-cli"))
        .args(args)
        .env("APP_DEV", "1")
        .output()
        .expect("start app-cli")
}

#[test]
fn gen_writes_the_document_and_its_types() {
    let dir = std::env::temp_dir().join(format!("app-cli-gen-{}", std::process::id()));
    let out = cli(&["gen", dir.to_str().expect("path")]);
    assert!(out.status.success(), "{out:?}");
    let json = std::fs::read_to_string(dir.join("openapi.json")).expect("openapi.json");
    let doc: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(doc, app_server::openapi());
    let ts = std::fs::read_to_string(dir.join("schema.ts")).expect("schema.ts");
    assert!(ts.contains("healthz"));
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn migrate_can_run_again() {
    for _ in 0..2 {
        let out = cli(&["migrate"]);
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn an_unknown_command_fails_with_the_usage() {
    let out = cli(&["deploy"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage: app-cli"));
}
