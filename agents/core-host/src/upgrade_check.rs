// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: AGPL-3.0-or-later
//! `check-upgrade`: the real-package check of a core upgrade, before it is published (`T-037-12`,
//! `T-037-19`'s precondition; owner ruling of 2026-10-27, bloque-app/bloque-ledgent#286; D18).
//!
//! The core release job (`.github/workflows/core-release.yml`) builds the next generation's
//! package *N* claiming the state of the package in force *P* (`package --previous`). Before it
//! publishes *N*, this check runs the recorded book of the `code-history` gate
//! (`crates/core-binding/tests/fixtures/code-history`) through the real packages, under the
//! runtime the book runs on, in this process's VOS:
//!
//! 1. **The state *P* recorded, carried by *N*.** The book is founded under *P* and every input of
//!    the generation *P* is of is re-sent to it; at the input the recorded upgrade takes effect,
//!    *N* is installed in place over *P*'s state, by the same stateful upgrade the node takes
//!    (`Runtime::upgrade_actor`, the producer's claim), and every input of *N*'s generation is
//!    re-sent to *N*. Every input must reach its archived log hash (`roll_forward_agent` checks
//!    each), and the switch must have been taken exactly once.
//! 2. **D18 with both packages.** For every way-out input at an upgrade's input in *P*'s
//!    generation, the book is brought to the input before it under *P*, *N* is installed over that
//!    state as if the switch had already been made, and *N* decides the way out: it must reach
//!    the same archived log hash *P* reached.
//!
//! Where the recorded book ran generations before *P*'s, their packages are given with `--earlier`
//! (one per generation, repeatable): the book is founded under the lowest, and each is installed in
//! place at its recorded upgrade, as a replay of the book takes them, up to *P* and then *N*. A
//! generation the book ran whose package is not given is refused. So the upgrade from 1 to 2 runs
//! with the genesis package as `--earlier`, and the one from 0 to 1 needs none. The
//! history is the gate's, not a deployment's archive: the release job holds no credential to read
//! one. The keys are test keys, as every check of this binary uses; the host that drives the
//! packages is this tree's.

use std::collections::BTreeMap;
use std::path::Path;

use core_binding::code_map::CodeMap;
use core_binding::envelope::{BlobKey, decode};
use core_binding::fence::{WriterCode, way_out_input};
use core_binding::host::{AgentPort, DRIVER, HostKeys, PortError, ReplicaStores};
use core_binding::hot::{Hot, Limits, RingEntry};
use core_ingress::core::{
    AgentCore, FileLog, Founding, HostLog as _, RolledForward, roll_forward_agent,
};
use ingress::boundary::{Core as _, CoreInput, InputBody, InputKey};
use ledger_core::code::artefact_digest;
use ledger_core::id::OperationId;
use ledger_core::ledger::Genesis;
use vos::agent::package_admission::AdmittedActorPackage;

use crate::driver::{AgentKeys, Runtime};
use crate::port::VosPort;
use crate::serve::{ACTOR_NAME, Saved};

/// What the recorded book is founded on: the genesis, its operation reference and time, and the
/// key-ring root of the test keys it runs over (`tests/code_history.rs`'s `Head`).
type Head = (Genesis, OperationId, u64, [u8; 32]);

/// The recorded book of the `code-history` gate.
pub struct History {
    /// What it is founded on.
    pub founding: Founding,
    /// Its archived entries, in order.
    pub entries: Vec<RingEntry>,
    /// The code map they were recorded under.
    pub map: CodeMap,
}

/// Read the recorded book in `dir`.
///
/// # Errors
///
/// A file is missing or does not decode.
pub fn read_history(dir: &Path) -> Result<History, String> {
    let read = |name: &str| {
        std::fs::read(dir.join(name)).map_err(|e| format!("{}: {e}", dir.join(name).display()))
    };
    let (genesis, op, at, root) =
        decode::<Head>(&read("founding.bin")?).map_err(|e| format!("founding.bin: {e}"))?;
    let bytes = read("entries.bin")?;
    let mut entries = Vec::new();
    let mut at_byte = 0usize;
    while at_byte < bytes.len() {
        let head = bytes
            .get(at_byte..at_byte + 4)
            .ok_or("entries.bin: a frame's length is cut")?;
        let len = u32::from_le_bytes(head.try_into().map_err(|_| "entries.bin")?) as usize;
        let body = bytes
            .get(at_byte + 4..at_byte + 4 + len)
            .ok_or("entries.bin: a frame is cut")?;
        entries.push(decode::<RingEntry>(body).map_err(|e| format!("entries.bin: {e}"))?);
        at_byte += 4 + len;
    }
    let map: CodeMap = serde_json::from_slice(&read("code-map.json")?)
        .map_err(|e| format!("code-map.json: {e}"))?;
    Ok(History {
        founding: Founding {
            genesis,
            op,
            at,
            keys: HostKeys::local(root, None),
            limits: Limits::DEFAULT,
            genesis_roots: None,
        },
        entries,
        map,
    })
}

/// What the check runs: how many of the recorded inputs, and where the upgrade takes effect.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// The recorded inputs re-sent: those of the predecessor's generation and the next.
    pub inputs: usize,
    /// The first input of the next generation: where *N* is installed over *P*'s state.
    pub switch_at: u64,
}

/// Which of the recorded inputs the packages of generations `earliest` to `previous + 1` can run:
/// `earliest` is the lowest generation a package is given of, `previous` itself when no earlier
/// one is.
///
/// # Errors
///
/// The book ran a generation before `earliest` (its package is not given), or it records no
/// range of `previous` or of the next generation.
pub fn plan(map: &CodeMap, earliest: u64, previous: u64) -> Result<Plan, String> {
    let next = previous + 1;
    if let Some(r) = map.ranges.iter().find(|r| r.generation < earliest) {
        return Err(format!(
            "the recorded book's inputs {}..={} ran generation {}, before the code in force's {previous}: \
             the check needs the package of every earlier generation, which is not given (--earlier)",
            r.from, r.to, r.generation
        ));
    }
    if !map.ranges.iter().any(|r| r.generation == previous) {
        return Err(format!(
            "the recorded book has no input of generation {previous}: extend it (T-037-12)"
        ));
    }
    let switch_at = map
        .ranges
        .iter()
        .find(|r| r.generation == next)
        .map(|r| r.from)
        .ok_or_else(|| {
            format!("the recorded book has no input of generation {next}: extend it (T-037-12)")
        })?;
    let last = map
        .ranges
        .iter()
        .filter(|r| r.generation <= next)
        .map(|r| r.to)
        .max()
        .unwrap_or(0);
    Ok(Plan {
        inputs: usize::try_from(last).map_err(|e| e.to_string())?,
        switch_at,
    })
}

/// The packages by generation, and a port over the real runtime that installs, at each switch,
/// the package of the generation the recorded code map names for the input: in place, over the
/// state the one before wrote (`T-037-19`).
struct Upgrading {
    port: VosPort,
    generation_of: BTreeMap<[u8; 32], u64>,
    packages: BTreeMap<u64, AdmittedActorPackage>,
    installed: u64,
    /// Install nothing more: D18's case, where *N* decides an input the map gives *P*.
    pinned: bool,
    /// The generations installed by a switch, in order.
    installs: Vec<u64>,
}

impl Upgrading {
    fn switch_generation(&mut self, generation: u64) -> Result<(), String> {
        let package = self
            .packages
            .get(&generation)
            .ok_or_else(|| format!("no package of generation {generation} is given"))?;
        self.port
            .upgrade_actor(package, ACTOR_NAME)
            .map_err(|e| format!("installing generation {generation} in place: {e}"))?;
        self.installed = generation;
        self.installs.push(generation);
        Ok(())
    }
}

impl AgentPort for Upgrading {
    fn invoke(&mut self, message: Vec<u8>, blobs: Vec<Vec<u8>>) -> Result<Vec<u8>, PortError> {
        self.port.invoke(message, blobs)
    }
    fn blob_key(&self, bytes: &[u8]) -> BlobKey {
        self.port.blob_key(bytes)
    }
    fn hot(&mut self) -> Result<Option<Hot>, PortError> {
        self.port.hot()
    }
    fn entry(&mut self, seq: u64) -> Result<Option<RingEntry>, PortError> {
        self.port.entry(seq)
    }
    fn unacknowledged(&self) -> Option<u64> {
        self.port.unacknowledged()
    }
    fn holds_code(&self, code: &[u8; 32]) -> bool {
        self.generation_of
            .get(code)
            .is_some_and(|g| self.packages.contains_key(g))
    }
    fn switch_to(&mut self, code: [u8; 32]) -> Result<(), String> {
        if self.pinned {
            return Ok(());
        }
        let g = *self
            .generation_of
            .get(&code)
            .ok_or("a code version the recorded code map does not name")?;
        if g == self.installed {
            return Ok(());
        }
        self.switch_generation(g)
    }
}

/// The Agent's test keys: those of every check of this binary (`main.rs`).
fn keys() -> AgentKeys {
    AgentKeys {
        package: crate::keys::test_key(0x71),
        authority: crate::keys::test_key(0x72),
        discriminator: 0x40,
    }
}

/// A fresh Agent with the package of generation `first` installed, not founded.
fn fresh(
    runtime: &[u8],
    packages: &BTreeMap<u64, AdmittedActorPackage>,
    map: &CodeMap,
    first: u64,
) -> Result<Upgrading, String> {
    let mut rt = Runtime::create(runtime, &keys()).map_err(|e| format!("runtime: {e:?}"))?;
    let package = packages
        .get(&first)
        .ok_or_else(|| format!("no package of generation {first}"))?;
    let actor = rt
        .install(package, ACTOR_NAME, None)
        .map_err(|e| format!("install: {e:?}"))?;
    let mut port = VosPort::new(rt, actor, DRIVER);
    port.keep_samples(false);
    Ok(Upgrading {
        port,
        generation_of: map.versions(),
        packages: packages.clone(),
        installed: first,
        pinned: false,
        installs: Vec::new(),
    })
}

/// The Agent a host left in `dir` ([`leave`]) part way through the book: its saved state restored,
/// and the package of `installed`, the generation of the last input it took, attached.
fn taken(
    runtime: &[u8],
    packages: &BTreeMap<u64, AdmittedActorPackage>,
    map: &CodeMap,
    installed: u64,
    dir: &Path,
) -> Result<Upgrading, String> {
    let saved = Saved::load(dir)?.ok_or("no agent.state was left")?;
    let mut rt = Runtime::create(runtime, &keys()).map_err(|e| format!("runtime: {e:?}"))?;
    rt.restore(saved.state, saved.linear, saved.control, saved.slot);
    let package = packages
        .get(&installed)
        .ok_or_else(|| format!("no package of generation {installed}"))?;
    let actor = rt
        .attach(package, ACTOR_NAME, None)
        .map_err(|e| format!("attach: {e:?}"))?;
    let mut port = VosPort::new(rt, actor, DRIVER);
    port.keep_samples(false);
    Ok(Upgrading {
        port,
        generation_of: map.versions(),
        packages: packages.clone(),
        installed,
        pinned: false,
        installs: Vec::new(),
    })
}

/// Leave in `dir` what a node holds after `entries`: the Agent's state and the log, in the files
/// `serve` writes them to (the replica's are there already).
fn leave(port: &Upgrading, entries: &[RingEntry], dir: &Path) -> Result<(), String> {
    let rt = port.port.runtime();
    let (linear, control) = rt.positions();
    let mut log = FileLog::open(dir)?;
    log.push_entries(entries)?;
    Saved {
        state: rt.state.clone(),
        linear,
        control,
        slot: rt.slot(),
    }
    .store(dir)
}

/// What a book ends on: its log head, its roots, and a digest of the Agent's whole committed state.
fn end(name: &str, port: &Upgrading, r: &RolledForward) {
    let state = &port.port.runtime().state;
    let mut all = Vec::new();
    for part in [&state.control, &state.linear, &state.merge, &state.local] {
        all.extend_from_slice(&(part.len() as u64).to_be_bytes());
        all.extend_from_slice(part);
    }
    println!(
        "end {name}: input {}, log {}, roots {:?}, state {} ({} bytes)",
        r.to,
        hex::encode(r.log_head),
        r.roots,
        hex::encode(artefact_digest(&all)),
        all.len()
    );
}

/// Send `n` ticks to an open node one after another, as ingress does: an input answered
/// `Unavailable` goes again, first, with the rest behind it. The node is opened a second time, on
/// the same files, if it gives its place up.
fn live<F: Fn() -> Result<AgentCore<Upgrading>, String>>(
    name: &str,
    node: AgentCore<Upgrading>,
    n: usize,
    again: F,
) -> Result<(), String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let mut node = node;
    let mut from = 0;
    rt.block_on(async {
        for start in 0..2 {
            let last = node.last_tick().await.map_err(|e| format!("{e:?}"))?;
            let inputs: Vec<CoreInput> = (from..n)
                .map(|k| CoreInput {
                    key: InputKey([0xA0 + k as u8; 16]),
                    body: InputBody::Tick {
                        now: last.unwrap_or(1_000) + 1_000 * (k - from + 1) as u64,
                    },
                })
                .collect();
            println!(
                "live {name}: start {start}, last tick {last:?}, {} to send",
                inputs.len()
            );
            let mut next = 0;
            for turn in 1..=6 {
                if next == inputs.len() {
                    break;
                }
                let r = node.apply_batch(&inputs[next..]).await;
                let done = r.iter().take_while(|r| r.is_ok()).count();
                next += done;
                println!(
                    "live {name}: turn {turn}: {done} decided, first is now tick {}, stopped {:?}, \
                     first refusal {:?}",
                    from + next + 1,
                    node.stopped(),
                    r.get(done)
                );
            }
            let inputs = node
                .with_port(|p| p.hot())
                .map(|h| h.map(|h| h.map(|h| h.inputs)));
            println!("live {name}: the Agent holds {inputs:?} inputs");
            from += next;
            if node.stopped().is_none() {
                return Ok(());
            }
            if start == 0 {
                node = again()?;
            }
        }
        Ok(())
    })
}

/// `check-upgrade --runtime <pvm> --previous <vos> --package <vos> --history <dir>
/// [--earlier <vos>]... [--out <file>]` (module documentation). Prints its report as JSON, and
/// writes it to `--out`.
///
/// # Errors
///
/// Why the upgrade must not be published.
pub fn check_upgrade(args: &[String]) -> Result<(), String> {
    let need = |name: &str| -> Result<String, String> {
        let i = args
            .iter()
            .position(|a| a == name)
            .ok_or_else(|| format!("{name} is required"))?;
        args.get(i + 1)
            .filter(|v| !v.starts_with("--"))
            .cloned()
            .ok_or_else(|| format!("{name}: a value is required"))
    };
    let read = |name: &str| -> Result<Vec<u8>, String> {
        let p = need(name)?;
        std::fs::read(&p).map_err(|e| format!("{name} {p}: {e}"))
    };
    let runtime = read("--runtime")?;
    let (previous, package) = (read("--previous")?, read("--package")?);
    let history = read_history(Path::new(&need("--history")?))?;
    let gp = crate::code::package_generation(&previous)?;
    let gn = crate::code::package_generation(&package)?;
    if gp.checked_add(1) != Some(gn) {
        return Err(format!(
            "the package is generation {gn} and the code in force {gp}: an upgrade is the next generation"
        ));
    }
    let admit =
        |b: &[u8], what: &str| crate::package::admit_actor(b).map_err(|e| format!("{what}: {e:?}"));
    let mut packages: BTreeMap<u64, AdmittedActorPackage> = [
        (gp, admit(&previous, "--previous")?),
        (gn, admit(&package, "--package")?),
    ]
    .into_iter()
    .collect();
    // The packages of the generations before P's, one each.
    for (i, a) in args.iter().enumerate() {
        if a != "--earlier" {
            continue;
        }
        let p = args
            .get(i + 1)
            .filter(|v| !v.starts_with("--"))
            .ok_or("--earlier: a package is required")?;
        let bytes = std::fs::read(p).map_err(|e| format!("--earlier {p}: {e}"))?;
        let g = crate::code::package_generation(&bytes)?;
        if g >= gp {
            // Not earlier than the code in force (a release whose predecessor is the genesis
            // itself): nothing to add.
            eprintln!(
                "aledgent-core-host: check-upgrade: --earlier {p} is generation {g}: not before {gp}, left out"
            );
            continue;
        }
        if packages.contains_key(&g) {
            return Err(format!(
                "--earlier {p} is generation {g}: one package of each earlier generation is taken"
            ));
        }
        packages.insert(g, admit(&bytes, "--earlier")?);
    }
    let earliest = *packages.keys().next().unwrap_or(&gp);
    if let Some(g) = (earliest..gp).find(|g| !packages.contains_key(g)) {
        return Err(format!(
            "no package of generation {g} is given, between the earliest {earliest} and the code in \
             force's {gp}"
        ));
    }
    let plan = plan(&history.map, earliest, gp)?;
    let entries = history.entries.get(..plan.inputs).ok_or_else(|| {
        format!(
            "the recorded code map names {} inputs and entries.bin holds {}: the book is cut",
            plan.inputs,
            history.entries.len()
        )
    })?;
    let started = std::time::Instant::now();

    // 1. P's state, carried by N: the whole of the recorded inputs up to N's generation, each
    // earlier generation installed in place at its recorded upgrade.
    let port = fresh(&runtime, &packages, &history.map, earliest)?;
    let (port, rolled) =
        roll_forward_agent(port, &history.founding, entries, &ReplicaStores::Memory)
            .map_err(|e| format!("the recorded book does not replay through the packages: {e}"))?;
    if usize::try_from(rolled.to).ok() != Some(plan.inputs) {
        return Err(format!(
            "the replay ended at input {}, not at the {} inputs the plan re-sends",
            rolled.to, plan.inputs
        ));
    }
    let expected: Vec<u64> = (earliest + 1..=gn).collect();
    if port.installs != expected {
        return Err(format!(
            "the switches taken were to generations {:?}, not one to each of {expected:?}",
            port.installs
        ));
    }
    eprintln!(
        "aledgent-core-host: check-upgrade: {} recorded inputs replayed, generation {gp} then {gn} \
         installed in place at input {}",
        rolled.to, plan.switch_at
    );

    // 2. D18: every way out at an upgrade's input in P's generation, decided by N too.
    let mut way_outs = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        match way_out_input(&e.calls, e.deliveries.len()) {
            Ok(true) => {}
            Ok(false) => continue,
            // A recorded input that mixes a way out with anything else: the book never commits one
            // (it is refused whole), so a history that holds one is not a history to check against.
            Err(why) => {
                return Err(format!(
                    "recorded input {} is a malformed way out ({why:?}): the recorded book is not one \
                     a writer committed",
                    e.seq
                ));
            }
        }
        if history.map.range_of(e.seq).map(|r| r.generation) != Some(gp) {
            continue;
        }
        let port = fresh(&runtime, &packages, &history.map, earliest)?;
        let (mut port, _) = roll_forward_agent(
            port,
            &history.founding,
            &entries[..i],
            &ReplicaStores::Memory,
        )
        .map_err(|e| format!("D18, before input {}: {e}", i + 1))?;
        let hot = port
            .hot()
            .map_err(|e| format!("{e:?}"))?
            .ok_or("D18: the Agent is not founded")?;
        if !WriterCode::of(&hot).due(e.seq) {
            continue;
        }
        port.switch_generation(gn)?;
        port.pinned = true;
        roll_forward_agent(
            port,
            &history.founding,
            &entries[..=i],
            &ReplicaStores::Memory,
        )
        .map_err(|why| {
            format!(
                "D18: input {} (a way out at an upgrade's input) is not decided by generation {gn} \
                 as generation {gp} decided it: {why}",
                e.seq
            )
        })?;
        way_outs.push(e.seq);
    }
    if way_outs.is_empty() {
        return Err(format!(
            "the recorded book holds no way out at an upgrade's input in generation {gp}: D18 \
             checked nothing"
        ));
    }
    let report = serde_json::json!({
        "previous_generation": gp,
        "earliest_generation": earliest,
        "generation": gn,
        "inputs": rolled.to,
        "switch_at": plan.switch_at,
        "log_head": hex::encode(rolled.log_head),
        "way_outs_decided_by_both": way_outs,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    });
    let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    if let Some(i) = args.iter().position(|a| a == "--out") {
        let p = args.get(i + 1).ok_or("--out: a file is required")?;
        std::fs::write(p, &text).map_err(|e| format!("--out {p}: {e}"))?;
    }
    println!("{text}");
    Ok(())
}

/// `replay-histories --runtime <pvm> --packages <vos>,<vos>,… --histories <dir> [--only <text>]
/// [--max <inputs>] [--leave <dir> | --take <dir>]`: re-send each recorded book under `dir` (one directory a book, in the layout of
/// the `code-history` fixture) to the real packages, one of every generation from the genesis's on,
/// and check that every input reaches its recorded log hash. The host that drives them is this
/// tree's, so a run shows that it serves the packages given: the one a deployment runs now, and
/// the next.
///
/// **The way back.** With `--leave` each book stops half way and its node's files (the Agent's
/// state, the log, the replica) are left under `dir`. With `--take`, run from **another** host's
/// binary, those files are opened as a node opens them at its start, and the rest of the book is
/// sent: a host that can no longer be served by the one before it does not go out.
///
/// Inputs of a generation past the last package's are left out, and so is a book longer than
/// `--max`; both are counted in the report.
///
/// # Errors
///
/// A book did not replay.
pub fn replay_histories(args: &[String]) -> Result<(), String> {
    let get = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let need = |name: &str| get(name).ok_or_else(|| format!("{name}: a value is required"));
    let read = |p: &str| std::fs::read(p).map_err(|e| format!("{p}: {e}"));
    let runtime = read(&need("--runtime")?)?;
    let mut packages: BTreeMap<u64, AdmittedActorPackage> = BTreeMap::new();
    for p in need("--packages")?.split(',') {
        let bytes = read(p)?;
        let g = crate::code::package_generation(&bytes)?;
        let admitted = crate::package::admit_actor(&bytes).map_err(|e| format!("{p}: {e:?}"))?;
        if packages.insert(g, admitted).is_some() {
            return Err(format!("two packages of generation {g}"));
        }
    }
    let (first, last) = match (packages.keys().next(), packages.keys().next_back()) {
        (Some(f), Some(l)) => (*f, *l),
        _ => return Err("--packages: none given".into()),
    };
    let only = get("--only").unwrap_or_default();
    let max = get("--max")
        .map_or(Ok(usize::MAX), |m| m.parse())
        .map_err(|e| format!("--max: {e}"))?;
    let number = |name: &str| -> Result<Option<usize>, String> {
        get(name)
            .map(|v| v.parse().map_err(|e| format!("{name}: {e}")))
            .transpose()
    };
    let (cut, ticks) = (number("--cut")?, number("--ticks")?);
    let dir = need("--histories")?;
    let (left, took) = (get("--leave"), get("--take"));
    let on_disk = |d: &Path| ReplicaStores::Disk {
        dir: d.join("replica"),
        cache_bytes: core_binding::host::REPLICA_CACHE_BYTES,
    };
    let mut books: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{dir}: {e}"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && p.to_string_lossy().contains(&only))
        .collect();
    books.sort();
    let (mut ran, mut inputs, mut long, mut failed) = (0u64, 0usize, 0u64, 0u64);
    for b in &books {
        let name = b
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let h = read_history(b)?;
        if args.iter().any(|a| a == "--show") {
            for e in &h.entries {
                let c = format!("{:?}", e.calls);
                println!(
                    "{name} {}: {}",
                    e.seq,
                    c.chars().take(160).collect::<String>()
                );
            }
            continue;
        }
        let upto = h
            .map
            .ranges
            .iter()
            .filter(|r| r.generation <= last)
            .map(|r| r.to)
            .max()
            .unwrap_or(0);
        let upto = usize::try_from(upto).map_err(|e| e.to_string())?;
        let entries = h.entries.get(..upto).ok_or("entries.bin is cut")?;
        if entries.len() > max {
            long += 1;
            println!("long {name}: {} inputs", entries.len());
            continue;
        }
        let half = cut.unwrap_or(entries.len().div_ceil(2)).min(entries.len());
        let run = || -> Result<(usize, Vec<u64>), String> {
            if let Some(d) = &left {
                let d = Path::new(d).join(&name);
                std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
                let port = fresh(&runtime, &packages, &h.map, first)?;
                let (port, _) =
                    roll_forward_agent(port, &h.founding, &entries[..half], &on_disk(&d))?;
                leave(&port, &entries[..half], &d)?;
                return Ok((half, port.installs));
            }
            if let Some(d) = &took {
                let d = Path::new(d).join(&name);
                let log = FileLog::open(&d)?;
                let held = log.entries()?;
                let last = held.last().ok_or("no log was left")?;
                if held.len() != half || last.log_hash() != entries[half - 1].log_hash() {
                    return Err("the log left is not this book's first half".into());
                }
                let at = (h.map.range_of(last.seq)).map_or(first, |r| r.generation);
                let open = || taken(&runtime, &packages, &h.map, at, &d);
                // The start of a node, whole: the log, the Agent's state and the replica agree.
                let node = AgentCore::open_in(open()?, h.founding.clone(), log, on_disk(&d))
                    .map_err(|e| format!("the node does not open: {e}"))?;
                if let Some(n) = ticks {
                    live(&name, node, n, || {
                        AgentCore::open_in(
                            open()?,
                            h.founding.clone(),
                            FileLog::open(&d)?,
                            on_disk(&d),
                        )
                    })?;
                    return Ok((0, Vec::new()));
                }
                drop(node);
                let (port, r) = roll_forward_agent(open()?, &h.founding, entries, &on_disk(&d))?;
                end(&name, &port, &r);
                return Ok((entries.len() - half, port.installs));
            }
            let port = fresh(&runtime, &packages, &h.map, first)?;
            let (port, r) = roll_forward_agent(port, &h.founding, entries, &ReplicaStores::Memory)?;
            end(&name, &port, &r);
            Ok((entries.len(), port.installs))
        };
        match run() {
            Ok((sent, installs)) => {
                ran += 1;
                inputs += sent;
                println!("ok {name}: {sent} inputs, installed {installs:?}");
            }
            Err(e) => {
                failed += 1;
                println!("FAILED {name}: {e}");
            }
        }
    }
    println!("{ran} books replayed, {inputs} inputs, {failed} failed, {long} longer than --max");
    if failed > 0 || ran == 0 {
        return Err(format!("{failed} books did not replay, {ran} did"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_binding::code_map::CodeRange;

    fn map(gens: &[(u64, u64, u64)]) -> CodeMap {
        CodeMap {
            ranges: gens
                .iter()
                .map(|&(from, to, generation)| CodeRange {
                    from,
                    to,
                    code: [generation as u8; 32],
                    generation,
                })
                .collect(),
        }
    }

    fn history() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/core-binding/tests/fixtures/code-history")
    }

    /// `T-037-12`: the check re-sends the inputs of the code in force's generation and the next,
    /// and installs the package at the next one's first input.
    #[test]
    fn t037_12_the_check_runs_the_two_generations_it_has_packages_for() {
        let m = map(&[(1, 14, 0), (15, 34, 1), (35, 40, 2)]);
        assert_eq!(
            plan(&m, 0, 0),
            Ok(Plan {
                inputs: 34,
                switch_at: 15
            })
        );
        // Generation 1's package alone cannot run the inputs of generation 0.
        assert!(
            plan(&m, 1, 1)
                .unwrap_err()
                .contains("before the code in force's 1")
        );
        // Nothing recorded of the next generation: extend the book first.
        assert!(plan(&m, 0, 2).is_err());
    }

    /// `T-037-12`, the upgrade from 1 to 2: with generation 0's package given earlier, the check
    /// re-sends every input up to generation 2's and installs 2 at its first input; 0 to 1 is as
    /// before.
    #[test]
    fn t037_12_an_upgrade_from_1_to_2_runs_with_the_genesis_package_earlier() {
        let m = map(&[(1, 14, 0), (15, 34, 1), (35, 40, 2), (41, 45, 3)]);
        assert_eq!(
            plan(&m, 0, 1),
            Ok(Plan {
                inputs: 40,
                switch_at: 35
            })
        );
        assert_eq!(plan(&m, 0, 0).map(|p| p.switch_at), Ok(15));
        // The recorded book itself: 0, 1 and 2 are recorded, so 1 to 2 can be checked.
        let h = read_history(&history()).unwrap();
        let p = plan(&h.map, 0, 1).unwrap();
        let first_of_2 = h.map.ranges.iter().find(|r| r.generation == 2).unwrap();
        assert_eq!(p.switch_at, first_of_2.from);
        assert_eq!(p.inputs as u64, first_of_2.to);
        assert!(
            plan(&h.map, 1, 1).is_err(),
            "not without generation 0's package"
        );
    }

    /// `T-037-12`, the upgrade from 2 to 3 (the bounded transitions): the recorded book holds
    /// generations 2 and 3, so with the packages of 0 and 1 given earlier the check re-sends every
    /// input up to generation 3's and installs 3 at its first input; with generation 1's alone
    /// earlier (no genesis package) it is refused.
    #[test]
    fn t037_12_an_upgrade_from_2_to_3_runs_with_both_earlier_packages() {
        let h = read_history(&history()).unwrap();
        let p = plan(&h.map, 0, 2).unwrap();
        let first_of_3 = h.map.ranges.iter().find(|r| r.generation == 3).unwrap();
        assert_eq!(p.switch_at, first_of_3.from);
        assert_eq!(p.inputs as u64, first_of_3.to);
        assert!(
            plan(&h.map, 1, 2).is_err(),
            "not without generation 0's package"
        );
    }

    /// `T-037-12`, the upgrade from 3 to 4 (the match of a late payment with its correction): with
    /// the packages of 0, 1 and 2 given earlier the check re-sends every input up to generation 4's,
    /// the recorded match among them, and installs 4 at its first input; without the genesis package
    /// it is refused.
    #[test]
    fn t037_12_an_upgrade_from_3_to_4_runs_with_the_three_earlier_packages() {
        let h = read_history(&history()).unwrap();
        let p = plan(&h.map, 0, 3).unwrap();
        let first_of_4 = h.map.ranges.iter().find(|r| r.generation == 4).unwrap();
        assert_eq!(p.switch_at, first_of_4.from);
        assert_eq!(p.inputs as u64, first_of_4.to);
        let matches = |c: &ledger_core::call::Call| {
            matches!(c, ledger_core::call::Call::MatchCorrection { .. })
        };
        let recorded: Vec<u64> = h
            .entries
            .iter()
            .filter(|e| e.calls.iter().any(matches))
            .map(|e| e.seq)
            .collect();
        assert_eq!(recorded.len(), 2, "one command of each person");
        assert!(
            recorded
                .iter()
                .all(|n| (p.switch_at..=p.inputs as u64).contains(n))
        );
        assert!(
            plan(&h.map, 1, 3).is_err(),
            "not without generation 0's package"
        );
    }

    /// `T-037-12`: the recorded book reads back, and holds what the check needs for the first
    /// upgrade (generation 0 to 1).
    #[test]
    fn t037_12_the_recorded_book_reads_back() {
        let h = read_history(&history()).unwrap();
        assert_eq!(h.entries.len() as u64, h.map.ranges.last().unwrap().to);
        let p = plan(&h.map, 0, 0).unwrap();
        assert!(p.switch_at > 1 && p.inputs >= p.switch_as_usize());
    }

    impl Plan {
        fn switch_as_usize(&self) -> usize {
            usize::try_from(self.switch_at).unwrap()
        }
    }
}
