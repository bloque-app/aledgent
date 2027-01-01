// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `opsctl`, the binary (`T-018-01`, `T-018-08`): the runbooks' commands verify a backup and
//! refuse a changed one, say which backups are due, and print the PostgreSQL restore script.

use std::process::Command;

use ops::backup::{self, StoreKind};

fn opsctl(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_opsctl"))
        .args(args)
        .output()
        .expect("opsctl runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn t_018_08_opsctl_verifies_backups_and_says_what_is_due() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (dir, _) =
        backup::write(root, StoreKind::Audit, "a1", 1, &[("x.bin", b"x")], None).unwrap();
    let (ok, out) = opsctl(&["backup", "verify", dir.to_str().unwrap()]);
    assert!(ok, "{out}");
    assert!(out.contains("1 artifacts verified"), "{out}");
    std::fs::write(dir.join("x.bin"), b"y").unwrap();
    let (ok, out) = opsctl(&["backup", "verify", dir.to_str().unwrap()]);
    assert!(!ok && out.contains("checksum"), "{out}");
    // Nothing verified: every store is due.
    let (ok, out) = opsctl(&["backup", "due", "--root", root.to_str().unwrap()]);
    assert!(ok, "{out}");
    for s in StoreKind::ALL {
        assert!(out.lines().any(|l| l == s.as_str()), "{out}");
    }
    let (ok, out) = opsctl(&[
        "restore",
        "pg-script",
        "--pgdata",
        "/pg",
        "--base",
        "/b.tgz",
        "--wal",
        "/w.tgz",
        "--wal-dir",
        "/wal",
        "--start",
        "postgres",
    ]);
    assert!(
        ok && out.contains("recovery.signal") && out.contains("restore_command"),
        "{out}"
    );
    let (ok, _) = opsctl(&["nonsense"]);
    assert!(!ok);
}

/// The exporter ends with code 0 on both signals, with a scraper's connection still open. Killed by
/// the signal instead, it has no code.
#[test]
fn t_018_18_the_exporter_ends_on_a_stop_signal() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    for signal in ["TERM", "INT"] {
        let dir = tempfile::tempdir().unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = free.local_addr().unwrap().to_string();
        drop(free);
        let token = dir.path().join("token");
        std::fs::write(&token, "no-one").unwrap();
        let signals = dir.path().join("signals.json");
        let config = dir.path().join("exporter.toml");
        let text = format!(
            r#"listen = {listen:?}
ingress = "http://127.0.0.1:1"
token_file = {token:?}
adapter_signals = {signals:?}
review_owner = "no-one"
timeout_ms = 500
"#
        );
        std::fs::write(&config, text).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_opsctl"))
            .args(["exporter", "--config", config.to_str().unwrap()])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let since = Instant::now();
        let mut scraper = loop {
            match TcpStream::connect(&listen) {
                Ok(s) => break s,
                Err(_) => assert!(since.elapsed() < Duration::from_secs(60), "not listening"),
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        scraper
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: exporter\r\n\r\n")
            .unwrap();
        let mut first = [0_u8; 12];
        scraper.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"HTTP/1.1 200");

        let sent = Command::new("kill")
            .args([format!("-{signal}"), child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success(), "{signal} was not sent");
        let since = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if since.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{signal}: still running after 10 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(0), "{signal}: {status}");
    }
}
