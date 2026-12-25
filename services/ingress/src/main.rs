// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `aledgent-ingress`: the one process every command and query reaches aledgent through
//! (`F-009`).
//!
//! ```text
//! aledgent-ingress serve --config <file>       run a replica
//! aledgent-ingress openapi                     print the OpenAPI 3.1 document
//! aledgent-ingress founded --config <file>     print what genesis founds (the operator's
//!                                              identity and credential, the issuance account):
//!                                              what the operator's entry in `tokens` names
//! aledgent-ingress clerk-public                the public half of ALEDGENT_CLERK_KEY: the
//!                                              settlement contract's attestation key
//! aledgent-ingress issuance-refusals --config <file>
//!                                              the refused issues and redemptions no one has
//!                                              confirmed, as JSON (T-018-16)
//! aledgent-ingress confirm-issuance-refusal --config <file> <id> <name>
//!                                              name confirms that refusal id was looked into
//!                                              (ops/runbooks/release/issuance-limits.md)
//! aledgent-ingress holds status --config <file>
//!                                              which new holds the ledger refuses, and the last
//!                                              change (REQ-CS-11)
//! aledgent-ingress holds close --config <file> --what all|withdrawals --by <who> --reason <text>
//!                                              stop taking new holds, in every copy at once, and
//!                                              wait up to 60 s for those logged before to be
//!                                              decided (ops/runbooks/release/new-holds.md)
//! aledgent-ingress holds open --config <file> --by <who> --reason <text>
//!                                              take new holds again
//! aledgent-ingress holds reread --config <file>
//!                                              read the open holds whole from the core at the next
//!                                              read: after the store is restored (REQ-CS-12)
//! aledgent-ingress account-ref <account>       the account reference a deposit to that ledger
//!                                              account names on the settlement layer (REQ-SL-7)
//! aledgent-ingress recipient --config <file> --principal <did> --endpoint <url>
//!                            (--secret-env <VAR> | --secret-stdin)
//!                                              register a recipient; the secret is read from VAR,
//!                                              or from one line of standard input (for a process
//!                                              that cannot take an environment: ECS Exec)
//! aledgent-ingress migrate --config <file> --status
//!                                              every migration: applied/ok, applied/backfillable,
//!                                              pending, mismatch or applied/unknown (T-009-26);
//!                                              exits non-zero on a mismatch
//! aledgent-ingress migrate --config <file> --apply
//!                                              apply the pending migrations and exit
//! aledgent-ingress health --config <file>      exit 0 when the replica at the configuration's
//!                                              `listen` answers HTTP: the image's HEALTHCHECK
//! ```
//!
//! `serve` applies pending migrations at start unless the configuration's `migrations.on_start`
//! is `"verify"`, under which it refuses to start while one is pending or differs.
//!
//! Secrets come from the environment only, and none has a default: the PostgreSQL URL
//! (`ALEDGENT_INGRESS_DATABASE_URL`), the recipients' sealing key (`ALEDGENT_INGRESS_SEALING_KEY`)
//! and the in-process core's key-ring root (`ALEDGENT_CORE_ROOT`). A missing one stops the
//! process before it serves anything (`REQ-AU-8`).
//!
//! With `core_endpoint` set, the core is the core Agent's host (`F-005`, `aledgent-core-host
//! serve`), reached over a local socket ([`ingress::remote`]); the core's root and clerk key are
//! then that process's, and ingress reads neither. Without a `stream` section that link is the
//! legacy one (`F-038` §12 step 0): rows go as `apply_batch`, exactly as before `F-038`, with no
//! feed, feed lease, roster or signature, so a core host of an earlier release keeps deciding.
//! A `stream` section switches it to the sequenced feed, signed with `stream.feed_key`. A start-up
//! log line names the link in use.
//!
//! With `stream.listen` set (`F-038`, `DEC-27`), ingress runs apart from every core: it listens
//! for the core hosts that dial out to it ([`ingress::stream`]), acknowledges with no core
//! connected, and signs every forwarded command with `stream.feed_key` (the signer service). On
//! `SIGTERM` (or `SIGINT`) it drains: `GET /ready` turns 503, the feed in flight finishes, the
//! feed lease is released, every core gets a go-away, and clients are answered for
//! `stream.drain_ms` before the process exits. `readiness_listen` serves `/ready` and `/live` on
//! a port of its own ([`ingress::readiness`]).

use std::sync::Arc;

use ingress::auth::Authenticator;
use ingress::boundary::Core;
use ingress::clock::{Clock as _, SharedClock, SystemClock};
use ingress::config::{
    DeploymentConfig, ENV_AUTHN_KEY, ENV_CLERK_KEY, ENV_CORE_LINK_TOKEN, ENV_CORE_ROOT,
    ENV_DATABASE_URL, ENV_SEALING_KEY, secret_hex32,
};
use ingress::inprocess::{BOOK_CACHE_BYTES, FileJournal, InProcessCore};
use ingress::remote::{Endpoint, LinkToken, RemoteCore};
use ingress::service::{ForwardLink, SharedFeedSigner};
use ingress::store::pg::{PgOptions, PgStore};
use ingress::store::{HoldsClosed, Store};
use ingress::stream::StreamCore;
use ingress::{delivery, openapi, readiness, service, store, surface};

fn arg(args: &[String], name: &str) -> Result<String, String> {
    args.windows(2)
        .find(|w| w[0] == name)
        .map(|w| w[1].clone())
        .ok_or_else(|| format!("missing {name}"))
}

fn config(args: &[String]) -> Result<DeploymentConfig, String> {
    let path = arg(args, "--config")?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))
}

fn database_url() -> Result<String, String> {
    std::env::var(ENV_DATABASE_URL)
        .map_err(|_| format!("{ENV_DATABASE_URL} is not set: refusing to start"))
}

async fn connect(c: &DeploymentConfig) -> Result<PgStore, String> {
    PgStore::connect_with(
        PgOptions {
            url: database_url()?,
            sealing_key: secret_hex32(ENV_SEALING_KEY)?,
            require_sync_standby: c.require_sync_standby,
            profile: c.profile,
            pool_size: 16,
        },
        &c.migrations,
    )
    .await
    .map_err(|e| e.to_string())
}

/// T-009-26: `migrate --status` or `migrate --apply`, with `serve`'s configuration and database
/// URL. Needs no sealing key: it reads and changes the schema only.
async fn migrate(args: &[String]) -> Result<(), String> {
    use ingress::store::migrate::{self, MIGRATIONS};
    let c = config(args)?;
    let lock_timeout = c.migrations.lock_timeout()?;
    let flag = |f: &str| args.iter().any(|a| a == f);
    let (status, apply) = (flag("--status"), flag("--apply"));
    if status == apply {
        return Err("usage: aledgent-ingress migrate --config <file> --status|--apply".into());
    }
    let mut client = migrate::connect(&database_url()?, c.profile)
        .await
        .map_err(|e| e.to_string())?;
    if apply {
        let done = migrate::apply(&mut client, MIGRATIONS, lock_timeout)
            .await
            .map_err(|e| e.to_string())?;
        println!(
            "applied {:?}, checksums backfilled {:?}",
            done.applied, done.backfilled
        );
    }
    let s = migrate::status(&client, MIGRATIONS)
        .await
        .map_err(|e| e.to_string())?;
    print!("{s}");
    // A script reading the exit status sees an edited migration without parsing the table.
    let mismatched = s.mismatched();
    if !mismatched.is_empty() {
        return Err(format!(
            "migrations {mismatched:?} differ from what was applied (state mismatch)"
        ));
    }
    Ok(())
}

/// The image's health check (deploy/docker/services.Dockerfile): the replica at `listen` answers
/// `GET /openapi.json` with anything below 500. It binds its listener only once the store is
/// connected, the core started and the replica running, so an answer means ready. The document
/// is public (`NFR-7`, amendment 0044), so with no credential it answers 200. Needs no secret.
fn health(args: &[String]) -> Result<(), String> {
    let c = config(args)?;
    let addr = ingress::probe::address(&c.listen)?;
    match ingress::probe::status(addr, "/openapi.json", std::time::Duration::from_secs(5))? {
        code if code < 500 => Ok(()),
        code => Err(format!("{addr}: GET /openapi.json answered {code}")),
    }
}

/// How long ingress waits for the core in another process to answer one request. A decision
/// through the core Agent takes seconds today (`notes/MEASUREMENTS-F005.md`).
const REMOTE_CORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Say, once at start, which link forwards to the core (`F-038` §12): the operator reads from the
/// log alone whether this instance speaks the new link or the legacy one.
fn log_link(c: &DeploymentConfig) {
    let listen = c.stream.as_ref().and_then(|s| s.listen.as_deref());
    let signed = c.has_feed_key()
        || c.stream
            .as_ref()
            .is_some_and(|s| s.development_feed_key.is_some());
    match (listen, c.forward_link(), c.core_endpoint.as_deref()) {
        (Some(listen), _, _) => tracing::info!(
            listen,
            signed,
            "core link: the core stream (F-038): a sequenced feed under the feed lease, the roster"
        ),
        (None, ForwardLink::Sequenced, Some(endpoint)) => tracing::info!(
            endpoint,
            signed,
            "core link: the socket with the sequenced feed (F-038 §12): under the feed lease"
        ),
        (None, ForwardLink::Legacy, Some(endpoint)) => tracing::info!(
            endpoint,
            "core link: legacy socket (F-038 §12 step 0): apply and apply_batch as before F-038, \
             no feed, no feed lease, no roster, no signature; a stream section switches it"
        ),
        (None, link, None) => tracing::info!(?link, "core link: the in-process core"),
    }
}

async fn serve(args: &[String]) -> Result<(), String> {
    let c = config(args)?;
    c.check_stream()?;
    // F-038 §5, §12: in production, what goes to a core in another process on the new link is
    // signed; the legacy socket link (no `stream` section) neither signs nor needs a feed key.
    c.check_forward_signing()?;
    // REQ-CS-12: no ceiling of open holds, no start.
    c.check_holds_ceiling()?;
    log_link(&c);
    let store = connect(&c).await?;
    // F-038: the stream, when ingress listens for cores; the socket link otherwise.
    if let Some(s) = c.stream.clone().filter(|s| s.listen.is_some()) {
        let signer = c.feed_signer()?;
        let listen = s.bind().await?.ok_or("stream.listen")?;
        let core = StreamCore::new(&c.replica, s.timings());
        let hub = core.clone();
        tokio::spawn(async move {
            if let Err(e) = hub.serve(listen).await {
                tracing::error!(error = %e, "the core stream's listener stopped");
            }
        });
        // T-038-21: this instance in the fleet's roster, at the address its region's cores reach.
        let address = s.advertised_address()?;
        tracing::info!(%address, "advertising this instance to the cores");
        tokio::spawn(ingress::stream::advertise(
            store.clone(),
            core.clone(),
            address,
        ));
        let drain = s.drain();
        return run(c, store, core.clone(), signer, Some((core, drain))).await;
    }
    // The socket link signs too once a feed key is configured: the transition (`F-038` §12).
    let signer = c.feed_signer()?;
    if let Some(e) = &c.core_endpoint {
        let endpoint = Endpoint::parse(e)
            .ok_or_else(|| format!("core_endpoint {e}: unix:<path> or tcp:<addr>"))?;
        // F-035: the core link is authenticated; no token, no start.
        if c.core_link.is_none() {
            return Err("core_endpoint needs core_link (F-035): refusing to start".into());
        }
        let token = std::env::var(ENV_CORE_LINK_TOKEN)
            .map_err(|_| format!("{ENV_CORE_LINK_TOKEN} is not set: refusing to start"))
            .and_then(|t| LinkToken::new(&t))?;
        return run(
            c,
            store,
            RemoteCore::new(endpoint, REMOTE_CORE_TIMEOUT, token),
            signer,
            None,
        )
        .await;
    }
    // F-035: the in-process core holds the key-ring root in this process, which guardrail 13
    // rules out for production: development, the tests and the stress suite only.
    tracing::warn!(
        "the in-process core holds the key-ring root: development only (NFR-8); production runs \
         the core host over the signer service"
    );
    let genesis = c.genesis.core_genesis(secret_hex32(ENV_CORE_ROOT)?)?;
    let journal = FileJournal::open(&c.core_journal)?;
    // T-031-14: the book's leaves in memory, unless `core_book` names a file (opt-in).
    match c.core_book_path() {
        Some(path) => {
            let core = InProcessCore::on_disk(genesis, journal, path, BOOK_CACHE_BYTES);
            let core = with_audit(with_clerk(core)?, &c)?;
            core.start()?;
            run(c, store, core, None, None).await
        }
        None => {
            let core = with_audit(with_clerk(InProcessCore::in_memory(genesis, journal))?, &c)?;
            core.start()?;
            run(c, store, core, None, None).await
        }
    }
}

/// T-013-13: ship the audit trail to the configured audit store, which must live apart from the
/// core's journal. Without one, nothing ships, and `F-018` pages (`AledgentAuditNotShipped`).
fn with_audit<S, V>(
    core: InProcessCore<S, V>,
    c: &DeploymentConfig,
) -> Result<InProcessCore<S, V>, String>
where
    S: ledger_kernel::store::LeafStore + Send + Sync + 'static,
    V: ledger_kernel::vault::VaultBackend + Send + Sync + 'static,
{
    let Some(section) = &c.audit_store else {
        eprintln!(
            "aledgent-ingress: WARNING: no audit_store is configured; the audit trail is not shipped \
             (REQ-AT-2, NFR-6)"
        );
        return Ok(core);
    };
    let journal = std::path::Path::new(&c.core_journal);
    let book_dir = journal
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let sink = section.open(book_dir)?;
    core.with_audit(Box::new(sink), section.max_unshipped())
}

/// F-017: the clerk key, a secret like the core's root: read once, never logged.
fn with_clerk<S, V>(core: InProcessCore<S, V>) -> Result<InProcessCore<S, V>, String>
where
    S: ledger_kernel::store::LeafStore + Send + Sync + 'static,
    V: ledger_kernel::vault::VaultBackend + Send + Sync + 'static,
{
    if std::env::var_os(ENV_CLERK_KEY).is_none() {
        return Ok(core);
    }
    let clerk =
        ledger_core::anchor::clerk::InProcessClerk::from_secret(secret_hex32(ENV_CLERK_KEY)?)
            .ok_or_else(|| format!("{ENV_CLERK_KEY} is not a canonical scalar"))?;
    Ok(core.with_clerk(Arc::new(clerk)))
}

/// The signal a replica drains on: `SIGTERM` (an orchestrator's stop) or `SIGINT`.
async fn stop_signal() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = term => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

async fn run<C: Core + Clone>(
    c: DeploymentConfig,
    store: PgStore,
    core: C,
    feed_signer: Option<SharedFeedSigner>,
    stream: Option<(StreamCore, std::time::Duration)>,
) -> Result<(), String> {
    let auth = Authenticator::new();
    auth.allow_holders(c.allow_holder_credentials);
    // T-031-13: the API-key cache's TTL, never above NFR-20's bound.
    if let Some(ms) = c.api_key_cache_ms {
        auth.verifiers()
            .set_ttl(std::time::Duration::from_millis(ms))?;
    }
    // F-028: passkeys, with their key from the environment; no key, no start (REQ-AU-8).
    if let Some(p) = &c.passkeys {
        let key =
            std::env::var(ENV_AUTHN_KEY).map_err(|_| format!("{ENV_AUTHN_KEY} is not set"))?;
        // Amendment 0037: the approval setting is built with the passkeys; the book's identity
        // is genesis's.
        auth.set_passkeys(p.passkeys(
            authn::token::AuthnKey::from_hex(&key)?,
            &c.genesis.deployment,
        )?);
    }
    for t in &c.tokens {
        auth.add(t)?;
    }
    let transport = delivery::HttpTransport::new(std::time::Duration::from_secs(10))?;
    let clock: SharedClock = Arc::new(SystemClock);
    // REQ-RC-7: the archived identifiers, checked against their digest before anything serves.
    let mut service = c.service();
    service.archived = Arc::new(c.archived()?);
    if !service.archived.is_empty() {
        tracing::info!(
            archived = service.archived.len(),
            "archived identifiers answer ERR-IdentifierArchived"
        );
    }
    // F-038: every forwarded command signed, on either link, once a feed key is configured.
    service.feed_signer = feed_signer;
    let replica = service::Replica::start(store, core, clock, auth, Arc::new(transport), service);
    let app = surface::router(Arc::clone(&replica.shared));
    // F-038 §10: readiness on a port of its own, apart from the client surface.
    if let Some(addr) = &c.readiness_listen {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("readiness_listen {addr}: {e}"))?;
        let router = readiness::router(Arc::clone(&replica.shared));
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                tracing::error!(error = %e, "the readiness listener stopped");
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(&c.listen)
        .await
        .map_err(|e| format!("{}: {e}", c.listen))?;
    tracing::info!(listen = %c.listen, replica = %c.replica, "serving");
    let shared = Arc::clone(&replica.shared);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            stop_signal().await;
            // F-038 §9: not ready, the feed in flight finished, the lease released, every core
            // sent away; clients answered meanwhile, then for the drain period.
            let drain = stream
                .as_ref()
                .map_or(ingress::config::DEFAULT_DRAIN, |(_, d)| *d);
            tracing::info!(?drain, "draining");
            service::drain(&shared, drain).await;
            if let Some((hub, _)) = &stream {
                // Out of the roster first, so the cores the go-away sends to re-read it drop
                // this instance (`T-038-21`).
                if let Err(e) = shared.store.withdraw(hub.instance()).await {
                    tracing::warn!(error = %e, "the roster entry was not withdrawn; it lapses");
                }
                hub.go_away("draining");
                tokio::time::sleep(drain).await;
            }
        })
        .await
        .map_err(|e| e.to_string())
}

/// The longest secret `--secret-stdin` accepts, in bytes (an HMAC key has no use for more).
const MAX_STDIN_SECRET: usize = 4096;

/// Where `recipient` reads the secret from: exactly one of `--secret-env <VAR>` or
/// `--secret-stdin`. Neither the value nor, for stdin, any part of it ever appears in an error.
fn recipient_secret(
    args: &[String],
    lookup: impl Fn(&str) -> Option<String>,
    stdin: impl std::io::BufRead,
) -> Result<String, String> {
    let env = args.iter().any(|a| a == "--secret-env");
    let from_stdin = args.iter().any(|a| a == "--secret-stdin");
    match (env, from_stdin) {
        (true, true) => Err("give exactly one of --secret-env and --secret-stdin, not both".into()),
        (false, false) => Err("missing --secret-env <VAR> or --secret-stdin".into()),
        (true, false) => {
            let var = arg(args, "--secret-env")?;
            lookup(&var).ok_or_else(|| format!("{var} is not set"))
        }
        (false, true) => {
            // Bounded: at most one line, and no more than MAX_STDIN_SECRET bytes plus its
            // terminator, so a stream with no newline cannot grow the buffer without end.
            let mut line = String::new();
            std::io::BufRead::read_line(
                &mut std::io::Read::take(stdin, MAX_STDIN_SECRET as u64 + 2),
                &mut line,
            )
            .map_err(|_| "the secret could not be read from standard input".to_string())?;
            let line = line.strip_suffix('\n').unwrap_or(&line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.len() > MAX_STDIN_SECRET {
                return Err(format!(
                    "the secret on standard input is longer than {MAX_STDIN_SECRET} bytes"
                ));
            }
            Ok(line.to_string())
        }
    }
}

async fn recipient(args: &[String]) -> Result<(), String> {
    let c = config(args)?;
    let secret = recipient_secret(args, |v| std::env::var(v).ok(), std::io::stdin().lock())?;
    let recipient =
        store::Recipient::with_secret(arg(args, "--principal")?, arg(args, "--endpoint")?, secret)?;
    let s = connect(&c).await?;
    s.put_recipient(recipient).await.map_err(|e| e.to_string())
}

/// The issues and redemptions refused that no one has confirmed, as JSON (`T-018-16`).
async fn issuance_refusals(args: &[String]) -> Result<(), String> {
    let s = connect(&config(args)?).await?;
    let open = ingress::issuance::open(&s).await?;
    let text = serde_json::to_string_pretty(&open).map_err(|e| e.to_string())?;
    println!("{text}");
    Ok(())
}

/// The number and the name of `confirm-issuance-refusal`: the two arguments that are not the
/// configuration's.
fn confirmation(args: &[String]) -> Result<(u64, String), String> {
    let mut rest = Vec::new();
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        if a == "--config" {
            it.next();
        } else {
            rest.push(a);
        }
    }
    let [id, by] = rest[..] else {
        return Err(
            "usage: aledgent-ingress confirm-issuance-refusal --config <file> <id> <name>".into(),
        );
    };
    let id = id
        .parse()
        .map_err(|_| format!("{id}: not a refusal's number"))?;
    Ok((id, by.clone()))
}

async fn confirm_issuance_refusal(args: &[String]) -> Result<(), String> {
    let (id, by) = confirmation(args)?;
    let s = connect(&config(args)?).await?;
    ingress::issuance::confirm(&s, id, &by, SystemClock.now()).await?;
    tracing::warn!(refusal = id, by = %by, "the issuance refusal is confirmed");
    println!("confirmed issuance refusal {id}, by {by}");

    Ok(())
}

/// `holds status|close|open` (`REQ-CS-11`) and `holds reread` (`REQ-CS-12`).
async fn holds_command(args: &[String]) -> Result<(), String> {
    use ingress::holds;
    let verb = args.get(2).map(String::as_str);
    if verb == Some("reread") {
        let s = connect(&config(args)?).await?;
        s.forget_open_holds_read()
            .await
            .map_err(|e| e.to_string())?;
        println!("the open holds are read whole from the core at the next read");
        return Ok(());
    }
    // Every argument is checked before the database is asked for anything.
    let change = match verb {
        Some("status") => None,
        Some("close") => {
            let what = arg(args, "--what")?;
            let closed = HoldsClosed::parse(&what)
                .filter(|c| *c != HoldsClosed::None)
                .ok_or_else(|| format!("--what {what}: all or withdrawals"))?;
            Some((closed, arg(args, "--by")?, arg(args, "--reason")?))
        }
        Some("open") => Some((
            HoldsClosed::None,
            arg(args, "--by")?,
            arg(args, "--reason")?,
        )),
        _ => {
            return Err(
                "usage: aledgent-ingress holds status|close|open|reread (see the crate docs)"
                    .into(),
            );
        }
    };
    let s = connect(&config(args)?).await?;
    match change {
        None => {
            let d = s.new_holds().await.map_err(|e| e.to_string())?;
            println!(
                "new holds refused: {} (changed at {} ms by {:?}: {:?})",
                d.closed.as_str(),
                d.changed_at,
                d.changed_by,
                d.reason
            );
        }
        Some((HoldsClosed::None, by, reason)) => {
            holds::open(&s, &by, &reason, SystemClock.now(), holds::WAIT).await?;
            tracing::warn!(by = %by, "new holds are taken again");
            println!("new holds refused: none");
        }
        Some((closed, by, reason)) => {
            let seen =
                holds::close(&s, closed, &by, &reason, SystemClock.now(), holds::WAIT).await?;
            tracing::warn!(closed = closed.as_str(), by = %by, "new holds are refused");
            println!("new holds refused: {}", closed.as_str());
            println!("{seen}");
        }
    }
    Ok(())
}

/// What genesis founds, as JSON: public identifiers only, read from the file (no secret).
fn founded(args: &[String]) -> Result<(), String> {
    let f = config(args)?.genesis.founded()?;
    println!(
        "{}",
        serde_json::json!({
            "operator": f.operator.to_did(),
            "operator_credential": f.operator_credential.to_did(),
            "issuance": f.issuance.to_did(),
        })
    );
    Ok(())
}

/// The clerk key's public half, hex (`F-017`): what the settlement contract checks anchors
/// against (its attestation key). The secret is read from the environment and never printed.
fn clerk_public() -> Result<(), String> {
    use ledger_core::anchor::clerk::ClerkSigner as _;
    let clerk =
        ledger_core::anchor::clerk::InProcessClerk::from_secret(secret_hex32(ENV_CLERK_KEY)?)
            .ok_or_else(|| format!("{ENV_CLERK_KEY} is not a canonical scalar"))?;
    println!("{}", hex::encode(clerk.public_key()));
    Ok(())
}

/// The opaque account reference of a ledger account (`REQ-SL-7`), hex with `0x`: what a
/// depositor passes to the settlement contract's `deposit`. Public, derived from the account's
/// identifier alone.
fn account_ref(args: &[String]) -> Result<(), String> {
    let account = args
        .get(2)
        .ok_or("usage: aledgent-ingress account-ref <did:aledgent:acct:…>")?;
    let id = ledger_core::id::AccountId::parse(account)
        .map_err(|e| format!("{account}: not a ledger account ({e:?})"))?;
    println!("0x{}", hex::encode(ledger_core::id::account_reference(&id)));
    Ok(())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("serve") => serve(&args).await,
        Some("openapi") => {
            print!("{}", openapi::document_text());
            Ok(())
        }
        Some("recipient") => recipient(&args).await,
        Some("migrate") => migrate(&args).await,
        Some("founded") => founded(&args),
        Some("clerk-public") => clerk_public(),
        Some("account-ref") => account_ref(&args),
        Some("holds") => holds_command(&args).await,
        Some("health") => health(&args),
        Some("issuance-refusals") => issuance_refusals(&args).await,
        Some("confirm-issuance-refusal") => confirm_issuance_refusal(&args).await,
        _ => Err(
            "usage: aledgent-ingress serve|openapi|recipient|migrate|founded|clerk-public|\
             account-ref|health|issuance-refusals|confirm-issuance-refusal|holds (see the crate docs)"
                .into(),
        ),
    };
    if let Err(e) = result {
        eprintln!("aledgent-ingress: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::recipient_secret;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn env(name: &str) -> Option<String> {
        (name == "SECRET_VAR").then(|| "from-env".to_string())
    }

    #[test]
    fn stdin_secret_is_read_and_the_newline_stripped() {
        let got = recipient_secret(&args(&["--secret-stdin"]), env, &b"s3cret\n"[..]);
        assert_eq!(got.as_deref(), Ok("s3cret"));
        let got = recipient_secret(&args(&["--secret-stdin"]), env, &b"s3cret\r\n"[..]);
        assert_eq!(got.as_deref(), Ok("s3cret"));
        let got = recipient_secret(&args(&["--secret-stdin"]), env, &b"s3cret"[..]);
        assert_eq!(got.as_deref(), Ok("s3cret"));
    }

    #[test]
    fn stdin_is_bounded_and_the_error_has_no_secret() {
        let ok = format!("{}\r\n", "a".repeat(super::MAX_STDIN_SECRET));
        let got = recipient_secret(&args(&["--secret-stdin"]), env, ok.as_bytes());
        assert_eq!(got.map(|s| s.len()), Ok(super::MAX_STDIN_SECRET));
        for input in [
            format!("{}\n", "Z".repeat(super::MAX_STDIN_SECRET + 1)),
            "Z".repeat(super::MAX_STDIN_SECRET * 4),
        ] {
            let err =
                recipient_secret(&args(&["--secret-stdin"]), env, input.as_bytes()).unwrap_err();
            assert!(err.contains("longer than") && !err.contains('Z'));
        }
    }

    #[test]
    fn stdin_reads_one_line_only() {
        let got = recipient_secret(&args(&["--secret-stdin"]), env, &b"one\ntwo\n"[..]);
        assert_eq!(got.as_deref(), Ok("one"));
    }

    #[test]
    fn empty_stdin_is_rejected_by_the_shared_validation() {
        for input in [&b""[..], &b"\n"[..]] {
            let secret = recipient_secret(&args(&["--secret-stdin"]), env, input).unwrap();
            let err =
                ingress::store::Recipient::with_secret("did:x".into(), "http://e".into(), secret)
                    .err()
                    .expect("empty secret rejected");
            assert_eq!(err, "the secret is empty");
        }
    }

    #[test]
    fn both_flags_are_rejected_and_the_error_has_no_secret() {
        let err = recipient_secret(
            &args(&["--secret-env", "SECRET_VAR", "--secret-stdin"]),
            env,
            &b"hunter2\n"[..],
        )
        .unwrap_err();
        assert!(err.contains("exactly one"));
        assert!(!err.contains("hunter2") && !err.contains("from-env"));
    }

    #[test]
    fn neither_flag_is_rejected() {
        let err = recipient_secret(&args(&["--principal", "did:x"]), env, &b"s\n"[..]).unwrap_err();
        assert!(err.contains("--secret-stdin"));
    }

    #[test]
    fn env_path_is_unchanged() {
        let got = recipient_secret(&args(&["--secret-env", "SECRET_VAR"]), env, &b""[..]);
        assert_eq!(got.as_deref(), Ok("from-env"));
        let err = recipient_secret(&args(&["--secret-env", "NOPE"]), env, &b""[..]).unwrap_err();
        assert_eq!(err, "NOPE is not set");
    }
}
