//! The binary as a shell sees it: exit codes, pipes, stderr.

use std::process::{Command, Output, Stdio};

/// `mademind <args>` with no config of this machine in reach.
fn mademind(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mademind"));
    c.args(args)
        .env_clear()
        .env("MADEMIND_CLIENT_CONFIG", "/nonexistent/client.json")
        .env("MADEMIND_SIGN_KEY_FILE", "/nonexistent/key")
        .env("MADEMIND_URL", "http://127.0.0.1:1");
    c
}

fn run(args: &[&str]) -> (Output, String) {
    let out = mademind(args).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    (out, err)
}

#[test]
fn help_after_any_command() {
    for cmd in ["search", "get", "genkey", "serve", "healthcheck", "embed"] {
        for flag in ["-h", "--help"] {
            let (out, err) = run(&[cmd, flag]);
            assert!(out.status.success(), "{cmd} {flag}: {err}");
            assert!(String::from_utf8_lossy(&out.stdout).contains("Search options:"));
        }
    }
}

#[test]
fn unknown_options_fail() {
    for args in [
        &["search", "--colection", "notes", "x"][..],
        &["serve", "--port", "1"],
        &["healthcheck", "-n", "1"],
    ] {
        let (out, err) = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(err.contains("unknown option"), "{err}");
    }
}

#[test]
fn a_closed_pipe_ends_it_quietly() {
    let mut child = mademind(&["--help"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

#[test]
fn an_unreadable_key_is_reported() {
    let request = ["request", "GET", "/healthz"];
    let dir = env!("CARGO_MANIFEST_DIR"); // exists, but is no file
    let out = mademind(&request)
        .env("MADEMIND_SIGN_KEY_FILE", dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cannot read the signing key"), "{err}");
    let (_, err) = run(&request);
    assert!(!err.contains("signing key"), "a missing key is fine: {err}");
}
