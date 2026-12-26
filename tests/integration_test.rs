//! Integration tests for the `sigmaos-apt-cacher-ng` CLI.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sigmaos-apt-cacher-ng"))
}

#[test]
fn help_version_and_bad_command() {
    // Arrange / Act / Assert
    assert!(bin().arg("--help").output().unwrap().status.success());
    assert!(bin().arg("--version").output().unwrap().status.success());
    let bad = bin().arg("frobnicate").output().unwrap();
    assert!(!bad.status.success());
}

#[test]
fn check_validates_config_and_reports() {
    // Arrange
    let dir = std::env::temp_dir().join(format!("acng-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("acng.conf");
    std::fs::write(
        &conf,
        "BindAddress 127.0.0.1\nPort 4123\nCacheDir /tmp/acng-cache\nMaxAge 2h\n",
    )
    .unwrap();
    // Act
    let out = bin()
        .args(["check", "--config", conf.to_str().unwrap()])
        .output()
        .unwrap();
    // Assert
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("127.0.0.1:4123"));
    assert!(s.contains("/tmp/acng-cache"));
}

#[test]
fn check_missing_config_uses_defaults() {
    // Arrange — load_config tolerates a missing file.
    let conf = "/nonexistent/definitely-not-here.conf";
    // Act
    let out = bin().args(["check", "--config", conf]).output().unwrap();
    // Assert
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("3142"));
}

#[test]
fn invalid_port_config_fails() {
    // Arrange
    let dir = std::env::temp_dir().join(format!("acng-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("bad.conf");
    std::fs::write(&conf, "Port banana\n").unwrap();
    // Act
    let out = bin()
        .args(["check", "--config", conf.to_str().unwrap()])
        .output()
        .unwrap();
    // Assert
    assert!(!out.status.success());
}

#[test]
fn sweep_empty_cache_reports_json() {
    // Arrange
    let dir = std::env::temp_dir().join(format!("acng-sweep-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Act
    let out = bin()
        .args([
            "sweep",
            "--cache-dir",
            dir.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    // Assert
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("\"dry_run\":true"));
    assert!(s.contains("\"scanned\":0"));
}
