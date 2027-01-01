// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The process ends on `SIGTERM` and on `SIGINT`, between two steps (`T-016-14`, `REQ-SA-5`): real
//! signals, sent to real processes.

use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use settle::stop::{Stop, during};

/// Well under what an orchestrator waits before it kills (30 s on ECS).
const SOON: Duration = Duration::from_secs(10);
const SIGNALS: [&str; 2] = ["TERM", "INT"];
/// Where [`a_process_of_steps`] writes what it does; absent, it is not that process.
const STEPS: &str = "ALEDGENT_TEST_STEPS";

fn send(signal: &str, to: &Child) {
    let sent = Command::new("kill")
        .args([format!("-{signal}"), to.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "{signal} was not sent");
}

/// How the process ended, and how long it took; killed, and a failure, past [`SOON`].
fn ended(mut child: Child, what: &str) -> (ExitStatus, Duration) {
    let since = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return (status, since.elapsed());
        }
        if since.elapsed() > SOON {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what}: still running after {SOON:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for(path: &Path, text: &str) {
    let since = Instant::now();
    while !std::fs::read_to_string(path).is_ok_and(|s| s.contains(text)) {
        assert!(since.elapsed() < Duration::from_secs(60), "no {text:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Not a test by itself: the process the next one sends its signals to. Steps of half a second,
/// with the binary's own wait between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_of_steps() {
    let Some(path) = std::env::var_os(STEPS) else {
        return;
    };
    let mut stop = Some(Stop::listen().unwrap());
    let mut done = String::new();
    for n in 0..1_000 {
        if during(&mut stop, tokio::time::sleep(Duration::from_millis(50)))
            .await
            .is_none()
        {
            return;
        }
        done += &format!("begun {n}\n");
        std::fs::write(&path, &done).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        done += &format!("finished {n}\n");
        std::fs::write(&path, &done).unwrap();
    }
    panic!("no signal arrived");
}

/// A signal that arrives inside a step is kept: the step ends whole, no other begins, and the
/// process ends with code 0.
#[test]
fn req_sa_5_a_signal_inside_a_step_ends_the_process_when_the_step_does() {
    for signal in SIGNALS {
        let dir = tempfile::tempdir().unwrap();
        let steps = dir.path().join("steps");
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_process_of_steps"])
            .env(STEPS, &steps)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        wait_for(&steps, "begun 1\n");
        send(signal, &child);
        let (status, took) = ended(child, signal);
        assert_eq!(status.code(), Some(0), "{signal}: {status}");
        assert_eq!(
            std::fs::read_to_string(&steps).unwrap(),
            "begun 0\nfinished 0\nbegun 1\nfinished 1\n",
            "{signal}, after {took:?}"
        );
    }
}

/// The adapter's own binary, while it waits for a settlement layer that never answers: it has begun
/// nothing, and ends at once with code 0.
#[cfg(all(feature = "light-client", feature = "http", feature = "postgres"))]
#[test]
fn req_sa_5_the_adapter_ends_on_a_signal_before_the_layer_answers() {
    for signal in SIGNALS {
        let dir = tempfile::tempdir().unwrap();
        let layer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = dir.path().join("settle.json");
        let key = dir.path().join("lane.key");
        std::fs::write(&key, "11".repeat(32)).unwrap();
        let readme = include_str!("../README.md");
        let start = readme.find("```json\n").unwrap() + "```json\n".len();
        let end = start + readme[start..].find("```").unwrap();
        let mut c: serde_json::Value = serde_json::from_str(&readme[start..end]).unwrap();
        c["profile"] = "development".into();
        c["development_keys"] = true.into();
        c["adapter"]["genesis"] = "22".repeat(32).into();
        c["adapter"]["keys"][0]["device"]["file"] = key.to_str().unwrap().into();
        c["connection"] = "rpc".into();
        c["endpoint"] = format!("ws://{}", layer.local_addr().unwrap()).into();
        let fields = c.as_object_mut().unwrap();
        fields.remove("chain_spec");
        fields.remove("relay_chain_spec");
        std::fs::write(&config, c.to_string()).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_aledgent-settle"))
            .arg(&config)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // It connects, and is never answered.
        layer.set_nonblocking(true).unwrap();
        let since = Instant::now();
        let _held = loop {
            match layer.accept() {
                Ok((stream, _)) => break stream,
                Err(_) => assert!(since.elapsed() < Duration::from_secs(60), "no connection"),
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        send(signal, &child);
        let (status, took) = ended(child, signal);
        assert_eq!(status.code(), Some(0), "{signal}: {status}");
        assert!(took < Duration::from_secs(3), "{signal}: {took:?}");
    }
}
