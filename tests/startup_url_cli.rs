//! Process-level startup URL and local-file parsing without external requests or terminal UI.
#![cfg(feature = "cli")]

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use std::time::Duration;

/// A URL or media file path can accompany global options without bypassing the license preflight.
#[test]
fn startup_url_license_keeps_configuration_and_network_unopened() {
    let directory = tempfile::tempdir().expect("configuration fixture");
    std::fs::write(directory.path().join("config.toml"), "not valid TOML")
        .expect("invalid configuration");
    for target in [
        "https://example.com/",
        "http://127.0.0.1:8000/music/",
        "missing-track.mp3",
    ] {
        cargo_bin_cmd!("youta")
            .timeout(Duration::from_secs(10))
            .arg("--config-dir")
            .arg(directory.path())
            .args([target, "--license"])
            .assert()
            .success()
            .stdout(predicate::eq(youta::LICENSE_TEXT))
            .stderr(predicate::str::is_empty());
    }
}

/// Invalid schemes, credentials, unsupported file types, and extra positional data fail before startup.
#[test]
fn startup_url_invalid_and_ambiguous_arguments_are_rejected() {
    for arguments in [
        vec!["https://example.com/", "tui", "--license"],
        vec!["tui", "https://example.com/", "--license"],
        vec![
            "https://example.com/",
            "https://second.example/",
            "--license",
        ],
        vec!["file.mp3", "tui", "--license"],
        vec!["tui", "file.mp3", "--license"],
        vec!["first.mp3", "second.mp3", "--license"],
        vec!["file:///etc/passwd", "--license"],
        vec!["file:///tmp/file.mp3", "--license"],
        vec!["https://user:secret@example.com/", "--license"],
        vec!["https://user:secret@example.com/file.mp3", "--license"],
        vec!["notes.txt", "--license"],
    ] {
        cargo_bin_cmd!("youta")
            .timeout(Duration::from_secs(10))
            .args(arguments)
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

/// Global options still work before an existing subcommand.
#[test]
fn startup_url_preserves_config_subcommand_with_leading_global_option() {
    let directory = tempfile::tempdir().expect("configuration fixture");
    cargo_bin_cmd!("youta")
        .timeout(Duration::from_secs(10))
        .arg("--config-dir")
        .arg(directory.path())
        .arg("config")
        .assert()
        .success()
        .stdout(predicate::str::contains("config_dir ="));
}

/// Unsupported builds fail explicitly, before malformed configuration or any UI.
#[cfg(not(all(feature = "tui", feature = "web-browser")))]
#[test]
fn startup_url_disabled_capability_reports_the_missing_feature() {
    let directory = tempfile::tempdir().expect("configuration fixture");
    std::fs::write(directory.path().join("config.toml"), "not valid TOML")
        .expect("invalid configuration");
    cargo_bin_cmd!("youta")
        .timeout(Duration::from_secs(10))
        .arg("--config-dir")
        .arg(directory.path())
        .arg("http://127.0.0.1:8000/")
        .assert()
        .failure()
        .stderr(predicate::str::contains(if cfg!(feature = "web-browser") {
            "requires the `tui` feature"
        } else {
            "requires the `web-browser` feature"
        }))
        .stderr(predicate::str::contains("cannot load Youta configuration").not());
}

/// Builds without Local or TUI fail explicitly for startup media files before config or filesystem access.
#[cfg(not(all(feature = "tui", feature = "local-browser")))]
#[test]
fn startup_local_file_disabled_capability_reports_the_missing_feature() {
    let directory = tempfile::tempdir().expect("configuration fixture");
    std::fs::write(directory.path().join("config.toml"), "not valid TOML")
        .expect("invalid configuration");
    cargo_bin_cmd!("youta")
        .timeout(Duration::from_secs(10))
        .arg("--config-dir")
        .arg(directory.path())
        .arg("file.mp3")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            if cfg!(feature = "local-browser") {
                "requires the `tui` feature"
            } else {
                "requires the `local-browser` feature"
            },
        ))
        .stderr(predicate::str::contains("cannot load Youta configuration").not());
}

/// Missing files and directories fail concisely before malformed configuration or crash reporting.
#[cfg(all(feature = "tui", feature = "local-browser"))]
#[test]
fn startup_local_file_missing_or_non_file_fails_concisely_before_config() {
    let directory = tempfile::tempdir().expect("configuration fixture");
    std::fs::write(directory.path().join("config.toml"), "not valid TOML")
        .expect("invalid configuration");
    let missing = directory.path().join("missing.mp3");
    let fake_dir = directory.path().join("folder.mp3");
    std::fs::create_dir(&fake_dir).expect("directory with media suffix");

    for candidate in [&missing, &fake_dir] {
        cargo_bin_cmd!("youta")
            .timeout(Duration::from_secs(10))
            .arg("--config-dir")
            .arg(directory.path())
            .arg(candidate)
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"))
            .stderr(predicate::str::contains("cannot load Youta configuration").not())
            .stderr(predicate::str::contains("Youta diagnostic report").not());
    }
}
