// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The ingress store in PostgreSQL (accepted proposal of `F-009`): several replicas share one
//! received-log and one uniqueness constraint.
//!
//! - **Commit before reply.** Every connection runs with `synchronous_commit = on`: a commit
//!   returns only once it is flushed, and, where the server names synchronous standbys, once a
//!   standby has it. With [`PgOptions::require_sync_standby`] at [`SyncStandby::Required`], the
//!   store refuses to start unless the server names at least one, so no reply is ever sent before
//!   its row is on the synchronous replica (`T-009-02`, `REQ-AR-7`). At
//!   [`SyncStandby::RdsMultiAz`] it refuses to start unless the server is an Amazon RDS instance,
//!   whose Multi-AZ storage replication it trusts as declared (`T-009-14`).
//! - **TLS in production.** Under [`Profile::Production`] the store refuses a connection string
//!   that does not require TLS ([`check_tls`], `T-009-14`), before it opens any connection.
//! - **No lock outlives a replica that is cut off.** The server ends a session left inside a
//!   transaction for five seconds, so its row locks go even if its connection was never closed
//!   (`T-009-31`).
//! - **Leadership** is a session advisory lock held on a connection of this store's own: a leader
//!   that dies drops its connection, and the lock with it. Each replica connects its own store.
//! - **Secrets at rest.** A recipient's verification secret is sealed with ChaCha20-Poly1305
//!   under the deployment's sealing key, the principal as associated data, and is never stored
//!   in the clear (`REQ-EV-4`, `REQ-AU-8`).
//!
//! Migrations are embedded and, by default, applied in order on connect, each once, each checked
//! against the checksum recorded when it was applied ([`super::migrate`], `T-009-26`).

use std::sync::Arc;
use std::time::Duration;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use deadpool_postgres::{GenericClient, Manager, ManagerConfig, Pool, RecyclingMethod};
use ledger_core::account::Time;
use ledger_core::lifecycle::keys::Surface;
use tokio::sync::Mutex;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Row as PgRow};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::config::{MigrationsConfig, Profile, SyncStandby};

use super::{
    Answering, Appended, Attempt, COMMAND_GRANT, COMMAND_REVOKE, Carried, CommandRow, DecidedRow,
    DoorError, HoldAppend, HoldKind, HoldRefusal, HoldRefusals, HoldRefused, HoldsClosed,
    HoldsDoor, HoldsLearnt, HoldsLogged, HoldsTurn, ISSUANCE_KIND, InputKind, NewRefusal, NewRow,
    OPERATOR_GRANT, OPERATOR_REVOKE, OpenHold, OpenRefusal, OpenRefusals, OperatorRow,
    REFUSALS_PERIOD_MS, Recipient, Row, RowCaller, SUBMISSION, Status, Store, StoreError,
    SubmissionsLogged, UNSUBMITTED_ANSWER_MS, UNSUBMITTED_WITHOUT_PLACE,
};
use crate::boundary::InputKey;
use crate::wire::PassThrough;

/// Amazon RDS's global certificate bundle, as <https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem>
/// served it on 2026-09-30 (111 certificates; SHA-256 `fe45bbeb…a5395c`). RDS signs its servers'
/// certificates with these authorities, which no public root store holds.
const RDS_CA_BUNDLE: &str = include_str!("../../certs/rds-global-bundle.pem");

/// How every connection to PostgreSQL is made, ingress's and the adapter's (`services/settle`
/// uses it too): through rustls, which PostgreSQL uses as the connection string's `sslmode` says:
/// `prefer` (the default) when the server offers TLS, `require` always, `disable` never. Once TLS
/// is used, the server's certificate must chain to the Mozilla roots or to Amazon RDS's global
/// bundle, and name the host connected to. An RDS instance with `rds.force_ssl`
/// takes nothing else, and its connection string carries `sslmode=require`.
pub fn tls() -> Result<MakeRustlsConnect, String> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    for cert in CertificateDer::pem_slice_iter(RDS_CA_BUNDLE.as_bytes()) {
        let cert = cert.map_err(|e| format!("the RDS certificate bundle: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("the RDS certificate bundle: {e}"))?;
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

/// Refuse, under a profile that requires it, a connection that does not require TLS: the
/// connection string must say `sslmode=require` (`T-009-14`, the owner's ruling of 2026-10-02). With [`tls`] a required connection also checks the server's
/// certificate chain and host name, so `require` here is as strong as libpq's `verify-full`. The
/// error names the mode found, never the string, which may carry a password (`REQ-AU-8`).
pub fn check_tls(config: &tokio_postgres::Config, profile: Profile) -> Result<(), String> {
    if !profile.requires_database_tls() {
        return Ok(());
    }
    match config.get_ssl_mode() {
        tokio_postgres::config::SslMode::Require => Ok(()),
        mode => Err(format!(
            "the production profile requires TLS to PostgreSQL: the connection string says \
             sslmode={}, and must say sslmode=require",
            match mode {
                tokio_postgres::config::SslMode::Disable => "disable",
                tokio_postgres::config::SslMode::Prefer => "prefer (the default)",
                _ => "an unknown mode",
            }
        )),
    }
}

/// How long the server lets a transaction of this store wait for its next statement before it ends
/// the session, and the locks with it (`T-009-31`). A connection cut without being closed tells the
/// server nothing, so without this a replica cut off between two statements would keep the feed
/// lease's row, and no other could take the feed. No transaction here waits on anything but the
/// server between its statements.
const IDLE_IN_TRANSACTION: Duration = Duration::from_secs(5);

/// The advisory lock the leader holds: "aledgent" in ASCII.
const LEADER_LOCK: i64 = 0x616c_6564_6765_6e74;

/// The advisory lock of the turn to let a hold in (`REQ-CS-12`): "newholds" in ASCII.
const HOLDS_LOCK: i64 = 0x6e65_7768_6f6c_6473;

const COLUMNS: &str = "seq, op_ref, input_kind, principal, credential, on_behalf_of, surface, \
     client_key, key_derived, body_digest, body, reserves, overtakes, synchronous, received_at, status, \
     forwarded_at, core_input_seq, core_reply, decided_at, client_key_domain, pass_through, \
     arrived_at, replied_at, completed_at, submitted_at, feed_seq";

/// The door for new holds (`REQ-CS-11`).
const DOOR: &str =
    "SELECT closed, changed_at, changed_by, reason FROM new_holds_door WHERE singleton";

/// How the store connects.
#[derive(Clone)]
pub struct PgOptions {
    /// The connection string. It may carry a password: never logged.
    pub url: String,
    /// The key recipients' secrets are sealed with. Never logged.
    pub sealing_key: [u8; 32],
    /// What the server must guarantee before a reply ([`SyncStandby`]).
    pub require_sync_standby: SyncStandby,
    /// Which start-up checks bind the store: TLS is required in production ([`check_tls`]).
    pub profile: Profile,
    /// The pool's size.
    pub pool_size: usize,
}

struct Leader {
    client: Client,
    held: bool,
}

/// The ingress store in PostgreSQL. Clones share the pool and the leader connection; each
/// replica connects its own.
#[derive(Clone)]
pub struct PgStore {
    pool: Pool,
    config: tokio_postgres::Config,
    tls: MakeRustlsConnect,
    leader: Arc<Mutex<Option<Leader>>>,
    /// This copy's queue for the turn to let a hold in: one connection waits, not one a request.
    turn: Arc<Mutex<()>>,
    cipher: Arc<ChaCha20Poly1305>,
}

fn err(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

fn i64_of(v: u64) -> Result<i64, StoreError> {
    i64::try_from(v).map_err(|_| StoreError(format!("{v} does not fit the column")))
}

fn u64_of(v: i64) -> Result<u64, StoreError> {
    u64::try_from(v).map_err(|_| StoreError(format!("{v} is negative")))
}

fn key_of(op_ref: Vec<u8>) -> Result<InputKey, StoreError> {
    let bytes = <[u8; 16]>::try_from(op_ref);
    bytes
        .map(InputKey)
        .map_err(|_| StoreError("an op_ref is not 16 bytes".into()))
}

fn surface_of(code: i16) -> Result<Surface, StoreError> {
    match code {
        1 => Ok(Surface::Command),
        2 => Ok(Surface::Operator),
        _ => Err(StoreError(format!("unknown surface {code}"))),
    }
}

/// A row's pass-through data, checked again on the way out: the column holds only what ingress
/// checked on the way in (`REQ-PO-5`).
fn pass_through_of(r: &PgRow) -> Result<Option<PassThrough>, StoreError> {
    r.try_get::<_, Option<String>>("pass_through")
        .map_err(err)?
        .map(|t| {
            PassThrough::parse(&t).ok_or_else(|| StoreError("pass_through is not one value".into()))
        })
        .transpose()
}

fn row_of(r: &PgRow) -> Result<Row, StoreError> {
    let op_ref: Vec<u8> = r.try_get("op_ref").map_err(err)?;
    let digest: Vec<u8> = r.try_get("body_digest").map_err(err)?;
    let kind: String = r.try_get("input_kind").map_err(err)?;
    let status: String = r.try_get("status").map_err(err)?;
    let principal: Option<String> = r.try_get("principal").map_err(err)?;
    let credential: Option<String> = r.try_get("credential").map_err(err)?;
    let opt = |name: &str| -> Result<Option<u64>, StoreError> {
        r.try_get::<_, Option<i64>>(name)
            .map_err(err)?
            .map(u64_of)
            .transpose()
    };
    Ok(Row {
        seq: u64_of(r.try_get("seq").map_err(err)?)?,
        new: NewRow {
            op_ref: InputKey(
                op_ref
                    .try_into()
                    .map_err(|_| StoreError("op_ref is not 16 bytes".into()))?,
            ),
            kind: InputKind::parse(&kind).ok_or_else(|| StoreError(format!("kind {kind}")))?,
            caller: match (principal, credential) {
                (Some(principal), Some(credential)) => Some(RowCaller {
                    principal,
                    credential,
                    on_behalf_of: r.try_get("on_behalf_of").map_err(err)?,
                }),
                _ => None,
            },
            surface: surface_of(r.try_get("surface").map_err(err)?)?,
            client_key: r.try_get("client_key").map_err(err)?,
            key_domain: r.try_get("client_key_domain").map_err(err)?,
            key_derived: r.try_get("key_derived").map_err(err)?,
            body_digest: digest
                .try_into()
                .map_err(|_| StoreError("body_digest is not 32 bytes".into()))?,
            body: r.try_get("body").map_err(err)?,
            pass_through: pass_through_of(r)?,
            reserves: r.try_get("reserves").map_err(err)?,
            overtakes: r.try_get("overtakes").map_err(err)?,
            synchronous: r.try_get("synchronous").map_err(err)?,
            received_at: u64_of(r.try_get("received_at").map_err(err)?)?,
            arrived_at: opt("arrived_at")?,
        },
        status: Status::parse(&status).ok_or_else(|| StoreError(format!("status {status}")))?,
        forwarded_at: opt("forwarded_at")?,
        core_input_seq: opt("core_input_seq")?,
        core_reply: r.try_get("core_reply").map_err(err)?,
        decided_at: opt("decided_at")?,
        replied_at: opt("replied_at")?,
        completed_at: opt("completed_at")?,
        submitted_at: opt("submitted_at")?,
        feed_seq: opt("feed_seq")?,
    })
}

impl PgStore {
    /// Connect, apply the migrations, and check the commit guarantees.
    pub async fn connect(options: PgOptions) -> Result<PgStore, StoreError> {
        PgStore::connect_with(options, &MigrationsConfig::default()).await
    }

    /// Connect, apply or verify the migrations as `migrations` says ([`super::migrate`]), and
    /// check the commit guarantees.
    pub async fn connect_with(
        options: PgOptions,
        migrations: &MigrationsConfig,
    ) -> Result<PgStore, StoreError> {
        let mut config: tokio_postgres::Config = options.url.parse().map_err(err)?;
        check_tls(&config, options.profile).map_err(StoreError)?;
        config.options(format!(
            "-c synchronous_commit=on -c idle_in_transaction_session_timeout={}",
            IDLE_IN_TRANSACTION.as_millis()
        ));
        let tls = tls().map_err(StoreError)?;
        let manager = Manager::from_config(
            config.clone(),
            tls.clone(),
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );
        let pool = Pool::builder(manager)
            .max_size(options.pool_size.max(1))
            .build()
            .map_err(err)?;
        let store = PgStore {
            pool,
            config,
            tls,
            leader: Arc::new(Mutex::new(None)),
            turn: Arc::default(),
            cipher: Arc::new(ChaCha20Poly1305::new(Key::from_slice(&options.sealing_key))),
        };
        {
            let mut c = store.client().await?;
            super::migrate::on_start(&mut c, migrations).await?;
        }
        store.check_commit(options.require_sync_standby).await?;
        Ok(store)
    }

    async fn client(&self) -> Result<deadpool_postgres::Object, StoreError> {
        self.pool.get().await.map_err(err)
    }

    /// The server's `synchronous_commit` and `synchronous_standby_names` as this store's
    /// connections see them.
    pub async fn commit_settings(&self) -> Result<(String, String), StoreError> {
        let c = self.client().await?;
        let commit: String = c
            .query_one("SHOW synchronous_commit", &[])
            .await
            .map_err(err)?
            .get(0);
        let standbys: String = c
            .query_one("SHOW synchronous_standby_names", &[])
            .await
            .map_err(err)?
            .get(0);
        Ok((commit, standbys))
    }

    async fn check_commit(&self, standby: SyncStandby) -> Result<(), StoreError> {
        let (commit, standbys) = self.commit_settings().await?;
        if !matches!(commit.as_str(), "on" | "remote_write" | "remote_apply") {
            return Err(StoreError(format!(
                "synchronous_commit is {commit}: a reply could precede the commit"
            )));
        }
        match standby {
            SyncStandby::Required if standbys.trim().is_empty() => Err(StoreError(
                "no synchronous standby is named: refusing to start (T-009-02)".into(),
            )),
            SyncStandby::RdsMultiAz if !self.is_rds().await? => Err(StoreError(
                "require_sync_standby is rds-multi-az, and this server is not an Amazon RDS \
                 instance: refusing to start (T-009-14)"
                    .into(),
            )),
            SyncStandby::RdsMultiAz => {
                tracing::info!(
                    "durability rests on the RDS instance's Multi-AZ replication, as configured; \
                     PostgreSQL cannot show it (T-009-14)"
                );
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Whether the server is an Amazon RDS instance: RDS, and nothing else, defines the `rds.*`
    /// parameters (`rds.force_ssl`, `rds.extensions`, …).
    async fn is_rds(&self) -> Result<bool, StoreError> {
        self.exists(
            "SELECT EXISTS (SELECT 1 FROM pg_settings WHERE name LIKE 'rds.%')",
            None,
        )
        .await
    }

    fn seal(&self, principal: &str, secret: &[u8]) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(err)?;
        let sealed = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: secret,
                    aad: principal.as_bytes(),
                },
            )
            .map_err(|_| StoreError("sealing failed".into()))?;
        Ok((nonce.to_vec(), sealed))
    }

    fn open(&self, principal: &str, nonce: &[u8], sealed: &[u8]) -> Result<Vec<u8>, StoreError> {
        if nonce.len() != 12 {
            return Err(StoreError("a sealed secret's nonce is 12 bytes".into()));
        }
        self.cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: sealed,
                    aad: principal.as_bytes(),
                },
            )
            .map_err(|_| StoreError("a sealed secret did not open".into()))
    }

    async fn exists(&self, sql: &str, key: Option<&str>) -> Result<bool, StoreError> {
        let c = self.client().await?;
        let row = match key {
            Some(k) => c.query_one(sql, &[&k]).await,
            None => c.query_one(sql, &[]).await,
        }
        .map_err(err)?;
        Ok(row.get(0))
    }
}

impl PgStore {
    /// [`Store::unfeed`], and, with `raise`, [`Store::unfeed_in_flight`]'s rise of the epoch in the
    /// same transaction. The lease's epoch afterwards.
    async fn give_back(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        from: u64,
        raise: bool,
    ) -> Result<u64, StoreError> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        let held = tx
            .query_opt(
                "SELECT next_seq FROM feed_lease WHERE partition = $1 AND holder = $2 \
                 AND epoch = $3 AND expires_at > clock_timestamp() FOR UPDATE",
                &[&partition, &holder, &i64_of(epoch)?],
            )
            .await
            .map_err(err)?;
        if held.is_none() {
            return Err(StoreError::fenced());
        }
        let from = i64_of(from)?;
        // The tail is undecided by contract (the caller gives back only what certainly did not
        // run), so it is found through the undecided index, never by a scan of the log.
        tx.execute(
            "UPDATE received_log SET feed_seq = NULL, feed_epoch = NULL \
             WHERE status <> 'Decided' AND feed_seq >= $1",
            &[&from],
        )
        .await
        .map_err(err)?;
        let rise: i64 = i64::from(raise);
        let after = tx
            .query_one(
                "UPDATE feed_lease SET next_seq = LEAST(next_seq, $2), epoch = epoch + $3 \
                 WHERE partition = $1 RETURNING epoch",
                &[&partition, &from, &rise],
            )
            .await
            .map_err(err)?;
        tx.commit().await.map_err(err)?;
        let epoch: i64 = after.get(0);
        u64::try_from(epoch).map_err(|_| StoreError("a negative epoch".into()))
    }
}

/// The values of a hold's append, typed, since they are selected from the door's row.
const TYPED: &str = "$1::bytea, $2::text, $3::text, $4::text, $5::text, $6::smallint, $7::text, \
     $8::boolean, $9::bytea, $10::bytea, $11::boolean, $12::boolean, $13::boolean, $14::bigint, \
     'Received', $15::text, $16::text, $17::bigint";

fn door_of(r: &tokio_postgres::Row) -> Result<HoldsDoor, StoreError> {
    let closed: String = r.try_get("closed").map_err(err)?;
    Ok(HoldsDoor {
        closed: HoldsClosed::parse(&closed)
            .ok_or_else(|| StoreError(format!("{closed} is not a state of the door")))?,
        changed_at: u64_of(r.try_get("changed_at").map_err(err)?)?,
        changed_by: r.try_get("changed_by").map_err(err)?,
        reason: r.try_get("reason").map_err(err)?,
    })
}

impl PgStore {
    /// The append, for [`Store::append`] and, with the door read in the same statement,
    /// [`Store::append_hold`].
    async fn insert_row(
        c: &impl GenericClient,
        row: NewRow,
        hold: Option<(HoldKind, Option<u32>)>,
    ) -> Result<HoldAppend, StoreError> {
        let (principal, credential, obo) = match &row.caller {
            Some(x) => (
                Some(x.principal.clone()),
                Some(x.credential.clone()),
                x.on_behalf_of.clone(),
            ),
            None => (None, None, None),
        };
        let surface = i16::from(row.surface.code());
        let received_at = i64_of(row.received_at)?;
        let arrived_at = row.arrived_at.map(i64_of).transpose()?;
        let columns = "INSERT INTO received_log (op_ref, input_kind, principal, credential, on_behalf_of, \
             surface, client_key, key_derived, body_digest, body, reserves, overtakes, synchronous, \
             received_at, status, client_key_domain, pass_through, arrived_at)";
        let values = "$1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, 'Received', \
                      $15, $16, $17";
        // A hold's row is made from the door's row: no row of the door that lets this kind
        // through, no hold. The share lock keeps a change waiting until this append commits, and
        // makes an append that waited for a change read what the change left (`REQ-CS-11`).
        let source = match hold {
            None => format!("VALUES ({values})"),
            Some((kind, ceiling)) => {
                let refusing = match kind {
                    HoldKind::Reserve => "d.closed <> 'all'",
                    HoldKind::Withdraw => "d.closed = 'none'",
                };
                // `REQ-CS-12`: one place for each open hold.
                let left = match ceiling {
                    None => String::new(),
                    // As `places` counts them.
                    Some(_) => format!(
                        "AND (SELECT count(*) - LEAST(count(*) FILTER (WHERE unsubmitted \
                             AND answered_at + {UNSUBMITTED_ANSWER_MS} > $14::bigint), \
                             {UNSUBMITTED_WITHOUT_PLACE}) FROM open_holds) < $18"
                    ),
                };
                format!(
                    "SELECT {TYPED} FROM new_holds_door d WHERE d.singleton AND {refusing} {left} \
                     FOR SHARE OF d"
                )
            }
        };
        let sql = format!("{columns} {source} ON CONFLICT DO NOTHING RETURNING {COLUMNS}");
        // Prepared once per connection (`T-032-13`): one round trip on the acknowledgement's
        // path instead of two.
        let insert = c.prepare_cached(&sql).await.map_err(err)?;
        let (op_ref, kind) = (row.op_ref.0.as_slice(), row.kind.as_str());
        let digest = row.body_digest.as_slice();
        let pass_through = row.pass_through.as_ref().map(PassThrough::get);
        let mut values: Vec<&(dyn ToSql + Sync)> = vec![
            &op_ref,
            &kind,
            &principal,
            &credential,
            &obo,
            &surface,
            &row.client_key,
            &row.key_derived,
            &digest,
            &row.body,
            &row.reserves,
            &row.overtakes,
            &row.synchronous,
            &received_at,
            &row.key_domain,
            &pass_through,
            &arrived_at,
        ];
        let ceiling = hold.and_then(|(_, c)| c).map(i64::from);
        if let Some(c) = &ceiling {
            values.push(c);
        }
        let inserted = c.query_opt(&insert, &values).await.map_err(err)?;
        if let Some(r) = inserted {
            return Ok(HoldAppend::Appended(Appended::New(row_of(&r)?)));
        }
        // A conflict on either command index (`0003`, `0010`): the row that holds the key, the
        // principal's own first, so a repeat of its own request is answered from it. A row under
        // this append's reference is its own, committed by an earlier try whose reply was lost:
        // still the new row it made (an API key is shown on that reply, `F-028`).
        let existing = c
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM received_log WHERE op_ref = $5 \
                     OR (input_kind = 'command' AND surface = $2 AND client_key = $3 \
                         AND (principal = $4 OR client_key_domain = $1)) \
                     ORDER BY op_ref = $5 DESC, (principal IS NOT DISTINCT FROM $4) DESC, seq \
                     LIMIT 1"
                ),
                &[
                    &row.key_domain,
                    &surface,
                    &row.client_key,
                    &principal,
                    &row.op_ref.0.as_slice(),
                ],
            )
            .await
            .map_err(err)?;
        let Some(existing) = existing else {
            // A hold that no row holds was not appended because the door is closed to it, or
            // because no place is left.
            return match hold {
                Some((_, None)) => Ok(HoldAppend::Closed),
                Some((kind, Some(_))) => {
                    let door = c.query_one(DOOR, &[]).await.map_err(err)?;
                    Ok(if door_of(&door)?.closed.refuses(kind) {
                        HoldAppend::Closed
                    } else {
                        HoldAppend::Full
                    })
                }
                None => Err(StoreError("the append conflicted with no row".into())),
            };
        };
        let existing = row_of(&existing)?;
        if existing.new.op_ref == row.op_ref {
            return Ok(HoldAppend::Appended(Appended::New(existing)));
        }
        Ok(HoldAppend::Appended(Appended::Existing(existing)))
    }
}

impl Store for PgStore {
    async fn append(&self, row: NewRow) -> Result<Appended, StoreError> {
        match Self::insert_row(&self.client().await?, row, None).await? {
            HoldAppend::Appended(a) => Ok(a),
            HoldAppend::Closed | HoldAppend::Full => {
                Err(StoreError("an append was refused as a hold".into()))
            }
        }
    }

    async fn append_hold(
        &self,
        row: NewRow,
        kind: HoldKind,
        ceiling: Option<u32>,
    ) -> Result<HoldAppend, StoreError> {
        let mut c = self.client().await?;
        if ceiling.is_none() {
            return Self::insert_row(&c, row, Some((kind, None))).await;
        }
        // One hold at a time: the door's row is locked first, and the append is a statement of its
        // own after it, so it sees every hold that was let in before (`REQ-CS-12`).
        let tx = c.transaction().await.map_err(err)?;
        tx.query_one(&format!("{DOOR} FOR UPDATE"), &[])
            .await
            .map_err(err)?;
        let appended = Self::insert_row(&tx, row, Some((kind, ceiling))).await?;
        if let HoldAppend::Appended(Appended::New(row)) = &appended {
            tx.execute(
                "INSERT INTO open_holds (op_ref, since, answered_at) VALUES ($1, $2, $2) \
                 ON CONFLICT DO NOTHING",
                &[&row.new.op_ref.0.as_slice(), &i64_of(row.new.received_at)?],
            )
            .await
            .map_err(err)?;
        }
        tx.commit().await.map_err(err)?;
        Ok(appended)
    }

    async fn holds_logged(&self) -> Result<HoldsLogged, StoreError> {
        let c = self.client().await?;
        // One statement, so one moment of the log (`HoldsLogged::through`).
        let rows = c
            .query(
                "SELECT m.through, u.op_ref, u.received_at \
                 FROM (SELECT COALESCE(MAX(core_input_seq), 0) AS through FROM received_log) m \
                 LEFT JOIN (SELECT op_ref, received_at FROM received_log \
                            WHERE reserves AND status <> 'Decided') u ON TRUE",
                &[],
            )
            .await
            .map_err(err)?;
        let mut logged = HoldsLogged::default();
        for r in &rows {
            logged.through = u64_of(r.get(0))?;
            if let Some(op) = r.get::<_, Option<Vec<u8>>>(1) {
                logged.undecided.push((key_of(op)?, u64_of(r.get(2))?));
            }
        }
        Ok(logged)
    }

    async fn read_open_holds(&self, now: Time) -> Result<bool, StoreError> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        // Not while a hold is being let in, which counts them.
        tx.query_one(&format!("{DOOR} FOR SHARE"), &[])
            .await
            .map_err(err)?;
        // One statement, so one moment of the log (`HoldsLogged::through`): what is not decided, and
        // what was decided from where it was last read.
        let read = tx
            .execute(
                "WITH last AS (SELECT COALESCE(MAX(core_input_seq), 0) AS through FROM received_log), \
                 added AS (INSERT INTO open_holds (op_ref, since, answered_at) \
                     SELECT op_ref, received_at, $1::bigint FROM received_log \
                     WHERE reserves AND status <> 'Decided' \
                     AND EXISTS (SELECT 1 FROM open_holds_read) \
                     UNION ALL \
                     SELECT op_ref, received_at, $1::bigint FROM received_log \
                     WHERE reserves AND core_input_seq > (SELECT through FROM open_holds_read) \
                     ON CONFLICT DO NOTHING) \
                 UPDATE open_holds_read r SET through = GREATEST(r.through, last.through) \
                 FROM last WHERE r.singleton",
                &[&i64_of(now)?],
            )
            .await
            .map_err(err)?;
        tx.commit().await.map_err(err)?;
        Ok(read > 0)
    }

    async fn forget_open_holds_read(&self) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.batch_execute(
            "BEGIN; DELETE FROM open_holds_read; UPDATE open_holds SET unsubmitted = FALSE; COMMIT",
        )
        .await
        .map_err(err)
    }

    async fn open_holds(&self) -> Result<Vec<OpenHold>, StoreError> {
        let c = self.client().await?;
        c.query(
            "SELECT op_ref, since, answered_at, unsubmitted FROM open_holds \
             ORDER BY since, op_ref",
            &[],
        )
        .await
        .map_err(err)?
        .iter()
        .map(|r| {
            Ok(OpenHold {
                op_ref: key_of(r.get(0))?,
                since: u64_of(r.get(1))?,
                answered_at: u64_of(r.get(2))?,
                unsubmitted: r.get(3),
            })
        })
        .collect()
    }

    async fn submissions_logged(&self, op_ref: InputKey) -> Result<SubmissionsLogged, StoreError> {
        let c = self.client().await?;
        // One statement, so one moment of the log. The core's numbers have no gap, so a log that lacks
        // one it decided, as one restored to an earlier point does, has fewer rows than numbers.
        let rows = c
            .query(
                "WITH h AS (SELECT core_input_seq AS n FROM received_log \
                            WHERE op_ref = $1 AND core_input_seq IS NOT NULL), \
                 l AS (SELECT core_input_seq AS n, received_at FROM received_log \
                       WHERE core_input_seq IS NOT NULL ORDER BY core_input_seq DESC LIMIT 1), \
                 c AS (SELECT count(*) AS n FROM received_log \
                       WHERE core_input_seq >= (SELECT n FROM h)) \
                 SELECT c.n = l.n - h.n + 1, l.received_at, m.body, m.core_reply \
                 FROM h CROSS JOIN l CROSS JOIN c \
                 LEFT JOIN (SELECT body, core_reply FROM received_log \
                            WHERE core_input_seq > (SELECT n FROM h) AND input_kind = 'command' \
                            AND position($2::bytea IN body) > 0 \
                            UNION ALL \
                            SELECT body, core_reply FROM received_log \
                            WHERE status <> 'Decided' AND input_kind = 'command' \
                            AND position($2::bytea IN body) > 0) m ON TRUE",
                &[&op_ref.0.as_slice(), &SUBMISSION.as_bytes()],
            )
            .await
            .map_err(err)?;
        let mut logged = SubmissionsLogged::default();
        for r in &rows {
            logged.complete = r.get(0);
            logged.last = u64_of(r.get(1))?;
            if let Some(body) = r.get::<_, Option<Vec<u8>>>(2) {
                logged.maybe.push((body, r.get(3)));
            }
        }
        Ok(logged)
    }

    async fn update_open_holds(&self, learnt: HoldsLearnt, now: Time) -> Result<(), StoreError> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        let now = i64_of(now)?;
        let keys = |v: &[InputKey]| v.iter().map(|k| k.0.to_vec()).collect::<Vec<_>>();
        for (op, since) in &learnt.open {
            tx.execute(
                "INSERT INTO open_holds (op_ref, since, answered_at) VALUES ($1, $2, $3) \
                 ON CONFLICT DO NOTHING",
                &[&op.0.as_slice(), &i64_of(*since)?, &now],
            )
            .await
            .map_err(err)?;
        }
        for reviewed in [false, true] {
            let of = learnt.answered.iter().filter(|(_, r)| *r == reviewed);
            let of: Vec<_> = of.map(|(op, _)| *op).collect();
            tx.execute(
                "UPDATE open_holds SET answered_at = GREATEST(answered_at, $2), \
                 unsubmitted = unsubmitted AND $3 WHERE op_ref = ANY($1)",
                &[&keys(&of), &now, &reviewed],
            )
            .await
            .map_err(err)?;
        }
        tx.execute(
            "UPDATE open_holds SET unsubmitted = TRUE WHERE op_ref = ANY($1)",
            &[&keys(&learnt.unsubmitted)],
        )
        .await
        .map_err(err)?;
        tx.execute(
            "DELETE FROM open_holds WHERE op_ref = ANY($1)",
            &[&keys(&learnt.ended)],
        )
        .await
        .map_err(err)?;
        if let Some(through) = learnt.through {
            tx.execute(
                "INSERT INTO open_holds_read AS r (singleton, through) VALUES (TRUE, $1) \
                 ON CONFLICT (singleton) DO UPDATE \
                 SET through = GREATEST(r.through, EXCLUDED.through)",
                &[&i64_of(through)?],
            )
            .await
            .map_err(err)?;
        }
        tx.commit().await.map_err(err)
    }

    async fn holds_turn(&self, wait: Duration) -> Result<HoldsTurn, StoreError> {
        let take = async {
            let queued = Arc::clone(&self.turn).lock_owned().await;
            // A connection of its own, so that whatever ends this request gives the lock back.
            let (client, connection) = self.config.connect(self.tls.clone()).await.map_err(err)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client
                .execute("SELECT pg_advisory_lock($1)", &[&HOLDS_LOCK])
                .await
                .map_err(err)?;
            // Dropped in this order: the lock, then this copy's queue.
            Ok(HoldsTurn::new((client, queued)))
        };
        tokio::time::timeout(wait, take)
            .await
            .map_err(|_| StoreError("no turn in time".into()))?
    }

    async fn count_hold_refused(&self, refusal: HoldRefusal, now: Time) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "INSERT INTO new_holds_refused (hour, why, in_review, refused, open_for_ms, last_at) \
             VALUES ($1, $2, $3, 1, $4, $5) ON CONFLICT (hour, why, in_review) DO UPDATE SET \
             refused = new_holds_refused.refused + 1, \
             open_for_ms = GREATEST(new_holds_refused.open_for_ms, EXCLUDED.open_for_ms), \
             last_at = GREATEST(new_holds_refused.last_at, EXCLUDED.last_at)",
            &[
                &i64_of(now / REFUSALS_PERIOD_MS)?,
                &refusal.why.as_str(),
                &refusal.in_review,
                &refusal.open_for.map(i64_of).transpose()?,
                &i64_of(now)?,
            ],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn holds_refused(&self, why: HoldRefused) -> Result<HoldRefusals, StoreError> {
        let c = self.client().await?;
        let r = c
            .query_one(
                "SELECT COALESCE(SUM(refused), 0)::BIGINT, MAX(last_at) FROM new_holds_refused \
                 WHERE why = $1",
                &[&why.as_str()],
            )
            .await
            .map_err(err)?;
        let last_at: Option<i64> = r.get(1);
        Ok(HoldRefusals {
            refused: u64_of(r.get(0))?,
            last_at: last_at.map(u64_of).transpose()?,
        })
    }

    async fn new_holds(&self) -> Result<HoldsDoor, StoreError> {
        let c = self.client().await?;
        let r = c.query_one(DOOR, &[]).await.map_err(err)?;
        door_of(&r)
    }

    async fn set_new_holds(&self, door: HoldsDoor, wait: Duration) -> Result<(), DoorError> {
        use DoorError::{Unchanged, Unknown};
        let mut c = self.client().await.map_err(Unchanged)?;
        let tx = c.transaction().await.map_err(|e| Unchanged(err(e)))?;
        // The table lock waits for every append that holds the row's share lock, and every
        // append that starts now queues behind it, so a steady stream of holds cannot keep a
        // change waiting.
        tx.batch_execute(&format!(
            "SET LOCAL lock_timeout = {}; LOCK TABLE new_holds_door IN EXCLUSIVE MODE",
            wait.as_millis().max(1)
        ))
        .await
        .map_err(|e| Unchanged(err(e)))?;
        let at = i64_of(door.changed_at).map_err(Unchanged)?;
        let values: [&(dyn ToSql + Sync); 4] =
            [&door.closed.as_str(), &at, &door.changed_by, &door.reason];
        tx.execute(
            "UPDATE new_holds_door SET closed = $1, changed_at = $2, changed_by = $3, reason = $4 \
             WHERE singleton",
            &values,
        )
        .await
        .map_err(|e| Unchanged(err(e)))?;
        tx.execute(
            "INSERT INTO new_holds_door_change (closed, changed_at, changed_by, reason) \
             VALUES ($1, $2, $3, $4)",
            &values,
        )
        .await
        .map_err(|e| Unchanged(err(e)))?;
        tx.commit().await.map_err(|e| Unknown(err(e)))
    }

    async fn new_holds_changes(&self) -> Result<Vec<HoldsDoor>, StoreError> {
        let c = self.client().await?;
        c.query(
            "SELECT closed, changed_at, changed_by, reason FROM new_holds_door_change ORDER BY id",
            &[],
        )
        .await
        .map_err(err)?
        .iter()
        .map(door_of)
        .collect()
    }

    async fn undecided_holds(&self) -> Result<u64, StoreError> {
        let c = self.client().await?;
        let v: i64 = c
            .query_one(
                "SELECT count(*) FROM received_log WHERE reserves AND status <> 'Decided'",
                &[],
            )
            .await
            .map_err(err)?
            .get(0);
        u64_of(v)
    }

    async fn sign_count(&self, credential: &str) -> Result<Option<u32>, StoreError> {
        let c = self.client().await?;
        c.query_opt(
            "SELECT count FROM passkey_counters WHERE credential = $1",
            &[&credential],
        )
        .await
        .map_err(err)?
        .map(|r| {
            let v: i64 = r.get(0);
            u32::try_from(v).map_err(|_| StoreError(format!("{v} is not a sign count")))
        })
        .transpose()
    }

    async fn raise_sign_count(&self, credential: &str, count: u32) -> Result<bool, StoreError> {
        let c = self.client().await?;
        // One statement: two replicas racing on one assertion cannot both raise it.
        let raised = c
            .execute(
                "INSERT INTO passkey_counters (credential, count) VALUES ($1, $2) \
                 ON CONFLICT (credential) DO UPDATE SET count = EXCLUDED.count \
                 WHERE passkey_counters.count < EXCLUDED.count",
                &[&credential, &i64::from(count)],
            )
            .await
            .map_err(err)?;
        Ok(raised == 1)
    }

    async fn use_challenge(
        &self,
        nonce: [u8; 16],
        expires_at: Time,
        now: Time,
    ) -> Result<bool, StoreError> {
        let c = self.client().await?;
        c.execute(
            "DELETE FROM used_challenges WHERE expires_at <= $1",
            &[&i64_of(now.saturating_sub(super::SPENT_MARGIN_MS))?],
        )
        .await
        .map_err(err)?;
        let fresh = c
            .execute(
                "INSERT INTO used_challenges (nonce, expires_at) VALUES ($1, $2) \
                 ON CONFLICT (nonce) DO NOTHING",
                &[&nonce.as_slice(), &i64_of(expires_at)?],
            )
            .await
            .map_err(err)?;
        Ok(fresh == 1)
    }

    async fn find(
        &self,
        domain: &str,
        surface: Surface,
        client_key: &str,
    ) -> Result<Option<Row>, StoreError> {
        let c = self.client().await?;
        c.query_opt(
            &format!(
                "SELECT {COLUMNS} FROM received_log WHERE input_kind = 'command' \
                 AND client_key_domain = $1 AND surface = $2 AND client_key = $3"
            ),
            &[&domain, &i16::from(surface.code()), &client_key],
        )
        .await
        .map_err(err)?
        .as_ref()
        .map(row_of)
        .transpose()
    }

    async fn tie_of(&self, principal: &str) -> Result<Option<String>, StoreError> {
        let c = self.client().await?;
        let tie = c
            .prepare_cached("SELECT party FROM party_ties WHERE principal = $1")
            .await
            .map_err(err)?;
        Ok(c.query_opt(&tie, &[&principal])
            .await
            .map_err(err)?
            .map(|r| r.get(0)))
    }

    async fn restore_pass_through(&self, entries: &[Carried]) -> Result<u64, StoreError> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        let mut written = 0;
        for e in entries {
            let row = tx
                .query_opt(
                    "SELECT input_kind, principal, pass_through FROM received_log \
                     WHERE op_ref = $1 FOR UPDATE",
                    &[&e.op_ref.0.as_slice()],
                )
                .await
                .map_err(err)?
                .ok_or_else(|| {
                    StoreError("the received-log has no row for an exported operation".into())
                })?;
            let kind: String = row.try_get("input_kind").map_err(err)?;
            let sender: Option<String> = row.try_get("principal").map_err(err)?;
            if kind != InputKind::Command.as_str() || sender.as_deref() != Some(&e.principal) {
                return Err(StoreError(
                    "an exported operation's row was sent by another principal".into(),
                ));
            }
            match pass_through_of(&row)? {
                Some(p) if p == e.pass_through => {}
                Some(_) => {
                    return Err(StoreError(
                        "a row holds other pass-through data than the export".into(),
                    ));
                }
                None => {
                    tx.execute(
                        "UPDATE received_log SET pass_through = $2 \
                         WHERE op_ref = $1 AND pass_through IS NULL",
                        &[&e.op_ref.0.as_slice(), &e.pass_through.get()],
                    )
                    .await
                    .map_err(err)?;
                    written += 1;
                }
            }
        }
        tx.commit().await.map_err(err)?;
        Ok(written)
    }

    async fn put_tie(&self, principal: &str, party: &str) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "INSERT INTO party_ties (principal, party) VALUES ($1, $2) \
             ON CONFLICT (principal) DO NOTHING",
            &[&principal, &party],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn get(&self, op_ref: InputKey) -> Result<Option<Row>, StoreError> {
        let c = self.client().await?;
        let get = c
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM received_log WHERE op_ref = $1"
            ))
            .await
            .map_err(err)?;
        c.query_opt(&get, &[&op_ref.0.as_slice()])
            .await
            .map_err(err)?
            .as_ref()
            .map(row_of)
            .transpose()
    }

    async fn pass_through_of(&self, op_refs: &[InputKey]) -> Result<Vec<Carried>, StoreError> {
        if op_refs.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.client().await?;
        let select = c
            .prepare_cached(
                "SELECT op_ref, principal, pass_through FROM received_log \
                 WHERE op_ref = ANY($1) AND input_kind = 'command' AND pass_through IS NOT NULL",
            )
            .await
            .map_err(err)?;
        let keys: Vec<&[u8]> = op_refs.iter().map(|k| k.0.as_slice()).collect();
        c.query(&select, &[&keys])
            .await
            .map_err(err)?
            .iter()
            .map(|r| {
                let op_ref: Vec<u8> = r.try_get("op_ref").map_err(err)?;
                Ok(Carried {
                    op_ref: InputKey(
                        op_ref
                            .try_into()
                            .map_err(|_| StoreError("op_ref is not 16 bytes".into()))?,
                    ),
                    principal: r.try_get("principal").map_err(err)?,
                    pass_through: pass_through_of(r)?
                        .ok_or_else(|| StoreError("pass_through vanished".into()))?,
                })
            })
            .collect()
    }

    async fn next_undecided(&self) -> Result<Option<Row>, StoreError> {
        Ok(self.next_undecided_batch(1).await?.into_iter().next())
    }

    async fn next_undecided_batch(&self, n: usize) -> Result<Vec<Row>, StoreError> {
        let c = self.client().await?;
        let limit = i64::try_from(n).unwrap_or(i64::MAX);
        // F-038: rows in flight first, by their feed sequence; both reads use the undecided index.
        let mut rows = c
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM received_log WHERE status <> 'Decided' \
                     AND feed_seq IS NOT NULL ORDER BY feed_seq LIMIT $1"
                ),
                &[&limit],
            )
            .await
            .map_err(err)?
            .iter()
            .map(row_of)
            .collect::<Result<Vec<_>, _>>()?;
        let left = limit - i64::try_from(rows.len()).unwrap_or(limit);
        if left > 0 {
            let fresh = c
                .query(
                    &format!(
                        "SELECT {COLUMNS} FROM received_log WHERE status <> 'Decided' \
                         AND feed_seq IS NULL ORDER BY overtakes DESC, reserves DESC, seq LIMIT $1"
                    ),
                    &[&left],
                )
                .await
                .map_err(err)?;
            for r in &fresh {
                rows.push(row_of(r)?);
            }
        }
        Ok(rows)
    }

    async fn mark_forwarded(&self, op_ref: InputKey, at: Time) -> Result<Row, StoreError> {
        let c = self.client().await?;
        c.execute(
            "UPDATE received_log SET status = 'Forwarded', forwarded_at = $2 \
             WHERE op_ref = $1 AND status = 'Received'",
            &[&op_ref.0.as_slice(), &i64_of(at)?],
        )
        .await
        .map_err(err)?;
        let r = c
            .query_one(
                &format!("SELECT {COLUMNS} FROM received_log WHERE op_ref = $1"),
                &[&op_ref.0.as_slice()],
            )
            .await
            .map_err(err)?;
        row_of(&r)
    }

    async fn mark_decided(
        &self,
        op_ref: InputKey,
        core_input_seq: u64,
        reply: Vec<u8>,
        at: Time,
    ) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "UPDATE received_log SET status = 'Decided', core_input_seq = $2, core_reply = $3, \
             decided_at = $4 WHERE op_ref = $1 AND status <> 'Decided'",
            &[
                &op_ref.0.as_slice(),
                &i64_of(core_input_seq)?,
                &reply,
                &i64_of(at)?,
            ],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn mark_forwarded_many(
        &self,
        op_refs: &[InputKey],
        at: Time,
    ) -> Result<Vec<Row>, StoreError> {
        if op_refs.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.client().await?;
        let keys: Vec<&[u8]> = op_refs.iter().map(|r| r.0.as_slice()).collect();
        c.execute(
            "UPDATE received_log SET status = 'Forwarded', forwarded_at = $2 \
             WHERE op_ref = ANY($1) AND status = 'Received'",
            &[&keys, &i64_of(at)?],
        )
        .await
        .map_err(err)?;
        let rows = c
            .query(
                &format!("SELECT {COLUMNS} FROM received_log WHERE op_ref = ANY($1)"),
                &[&keys],
            )
            .await
            .map_err(err)?;
        let mut by_key = std::collections::HashMap::with_capacity(rows.len());
        for r in &rows {
            let row = row_of(r)?;
            by_key.insert(row.new.op_ref, row);
        }
        op_refs
            .iter()
            .map(|k| {
                by_key
                    .remove(k)
                    .ok_or_else(|| StoreError("a forwarded row vanished".into()))
            })
            .collect()
    }

    async fn mark_decided_many(&self, items: &[DecidedRow], at: Time) -> Result<(), StoreError> {
        if items.is_empty() {
            return Ok(());
        }
        let keys: Vec<&[u8]> = items.iter().map(|d| d.op_ref.0.as_slice()).collect();
        let seqs: Vec<i64> = items
            .iter()
            .map(|d| i64_of(d.input_seq))
            .collect::<Result<_, _>>()?;
        let replies: Vec<&[u8]> = items.iter().map(|d| d.reply.as_slice()).collect();
        let completes: Vec<bool> = items.iter().map(|d| d.completes).collect();
        let c = self.client().await?;
        // `completed_at` rides in the same statement (`T-009-25`): no write of its own. The
        // reply stamper never waits on a lock (`mark_replied_many`), so this statement waits at
        // most for the stamper's own short commit, and the two never deadlock.
        c.execute(
            "UPDATE received_log AS r SET status = 'Decided', core_input_seq = v.seq, \
             core_reply = v.reply, decided_at = $4, \
             completed_at = CASE WHEN v.completes THEN $4 ELSE r.completed_at END \
             FROM unnest($1::bytea[], $2::bigint[], $3::bytea[], $5::bool[]) \
             AS v(op_ref, seq, reply, completes) \
             WHERE r.op_ref = v.op_ref AND r.status <> 'Decided'",
            &[&keys, &seqs, &replies, &i64_of(at)?, &completes],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn mark_replied_many(
        &self,
        stamps: &[(InputKey, Time)],
    ) -> Result<Vec<(InputKey, Time)>, StoreError> {
        if stamps.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&[u8]> = stamps.iter().map(|(r, _)| r.0.as_slice()).collect();
        let ats: Vec<i64> = stamps
            .iter()
            .map(|(_, t)| i64_of(*t))
            .collect::<Result<_, _>>()?;
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        // A stamp is best-effort (`T-009-25`): its commit does not wait for the synchronous
        // standby, which every reply's commit does. It never waits on a row lock either: a row
        // the forwarder holds is skipped, so the forwarder never queues behind a stamp beyond this
        // short commit (stress run on PR #235).
        tx.batch_execute("SET LOCAL synchronous_commit = off")
            .await
            .map_err(err)?;
        let update = tx
            .prepare_cached(
                "WITH v AS (SELECT * FROM unnest($1::bytea[], $2::bigint[]) AS v(op_ref, at)), \
                 l AS (SELECT r.op_ref FROM received_log r JOIN v ON r.op_ref = v.op_ref \
                 WHERE r.replied_at IS NULL FOR UPDATE OF r SKIP LOCKED) \
                 UPDATE received_log AS r SET replied_at = v.at \
                 FROM l JOIN v ON v.op_ref = l.op_ref \
                 WHERE r.op_ref = l.op_ref RETURNING r.op_ref",
            )
            .await
            .map_err(err)?;
        let written: std::collections::HashSet<Vec<u8>> = tx
            .query(&update, &[&keys, &ats])
            .await
            .map_err(err)?
            .iter()
            .map(|r| r.get::<_, Vec<u8>>(0))
            .collect();
        let rest: Vec<&[u8]> = keys
            .iter()
            .copied()
            .filter(|k| !written.contains(*k))
            .collect();
        // Of the rows not written, the ones still unstamped were held by another writer. A plain
        // read takes no lock and waits on none.
        let held: std::collections::HashSet<Vec<u8>> = if rest.is_empty() {
            std::collections::HashSet::new()
        } else {
            tx.query(
                "SELECT op_ref FROM received_log WHERE op_ref = ANY($1) AND replied_at IS NULL",
                &[&rest],
            )
            .await
            .map_err(err)?
            .iter()
            .map(|r| r.get::<_, Vec<u8>>(0))
            .collect()
        };
        tx.commit().await.map_err(err)?;
        Ok(stamps
            .iter()
            .filter(|(k, _)| held.contains(k.0.as_slice()))
            .copied()
            .collect())
    }

    async fn mark_completed(
        &self,
        op_ref: InputKey,
        at: Time,
        principal: Option<&str>,
    ) -> Result<Option<Time>, StoreError> {
        let c = self.client().await?;
        let r = c
            .query_opt(
                "UPDATE received_log SET completed_at = $2 \
                 WHERE op_ref = $1 AND input_kind = 'command' AND completed_at IS NULL \
                 AND ($3::text IS NULL OR principal = $3) \
                 RETURNING COALESCE(submitted_at, received_at)",
                &[&op_ref.0.as_slice(), &i64_of(at)?, &principal],
            )
            .await
            .map_err(err)?;
        r.map(|r| u64_of(r.get(0))).transpose()
    }

    async fn mark_submitted(&self, op_ref: InputKey, at: Time) -> Result<bool, StoreError> {
        let c = self.client().await?;
        let n = c
            .execute(
                "UPDATE received_log SET submitted_at = $2 \
                 WHERE op_ref = $1 AND input_kind = 'command' AND submitted_at IS NULL \
                 AND convert_from(body, 'UTF8')::jsonb ->> 'command' = 'withdraw'",
                &[&op_ref.0.as_slice(), &i64_of(at)?],
            )
            .await
            .map_err(err)?;
        Ok(n == 1)
    }

    async fn oldest_undecided(&self) -> Result<Option<Time>, StoreError> {
        let c = self.client().await?;
        let v: Option<i64> = c
            .query_one(
                "SELECT min(received_at) FROM received_log WHERE status <> 'Decided'",
                &[],
            )
            .await
            .map_err(err)?
            .get(0);
        v.map(u64_of).transpose()
    }

    async fn log_head(&self) -> Result<u64, StoreError> {
        let c = self.client().await?;
        let v: Option<i64> = c
            .query_one("SELECT max(seq) FROM received_log", &[])
            .await
            .map_err(err)?
            .get(0);
        v.map_or(Ok(0), u64_of)
    }

    async fn operator_rows(&self, after: u64, to: u64) -> Result<Vec<OperatorRow>, StoreError> {
        let c = self.client().await?;
        // The range is on the row number's own index; no index is on the surface.
        c.query(
            "SELECT seq, body, core_reply, decided_at FROM received_log \
             WHERE seq > $1 AND seq <= $2 AND input_kind = 'command' AND surface = $3 ORDER BY seq",
            &[
                &i64_of(after)?,
                &i64_of(to)?,
                &i16::from(Surface::Operator.code()),
            ],
        )
        .await
        .map_err(err)?
        .iter()
        .map(|r| {
            let reply: Option<Vec<u8>> = r.try_get("core_reply").map_err(err)?;
            let at: Option<i64> = r.try_get("decided_at").map_err(err)?;
            Ok(OperatorRow {
                seq: u64_of(r.try_get("seq").map_err(err)?)?,
                body: r.try_get("body").map_err(err)?,
                decided: reply.zip(at.map(u64_of).transpose()?),
            })
        })
        .collect()
    }

    async fn issuance_grant_rows(
        &self,
        after: u64,
        to: u64,
    ) -> Result<Vec<OperatorRow>, StoreError> {
        let c = self.client().await?;
        // As `operator_rows`, on the row number's own index; the bodies are filtered here
        // (`is_issuance_grant_row`, whose words these are).
        c.query(
            "SELECT seq, body, core_reply, decided_at FROM received_log \
             WHERE seq > $1 AND seq <= $2 AND input_kind = 'command' AND (\
               (surface = $3 AND (position($5::bytea IN body) > 0 \
                                  OR position($6::bytea IN body) > 0)) \
               OR (surface = $4 AND (position($7::bytea IN body) > 0 \
                                     OR (position($8::bytea IN body) > 0 \
                                         AND position($9::bytea IN body) > 0)))) \
             ORDER BY seq",
            &[
                &i64_of(after)?,
                &i64_of(to)?,
                &i16::from(Surface::Operator.code()),
                &i16::from(Surface::Command.code()),
                &OPERATOR_GRANT,
                &OPERATOR_REVOKE,
                &COMMAND_REVOKE,
                &COMMAND_GRANT,
                &ISSUANCE_KIND,
            ],
        )
        .await
        .map_err(err)?
        .iter()
        .map(|r| {
            let reply: Option<Vec<u8>> = r.try_get("core_reply").map_err(err)?;
            let at: Option<i64> = r.try_get("decided_at").map_err(err)?;
            Ok(OperatorRow {
                seq: u64_of(r.try_get("seq").map_err(err)?)?,
                body: r.try_get("body").map_err(err)?,
                decided: reply.zip(at.map(u64_of).transpose()?),
            })
        })
        .collect()
    }

    async fn command_rows(&self, after: u64, to: u64) -> Result<Vec<CommandRow>, StoreError> {
        let c = self.client().await?;
        // As `operator_rows`: the range is on the row number's own index.
        c.query(
            "SELECT seq, op_ref, principal, body, received_at, forwarded_at, core_reply, \
             decided_at FROM received_log \
             WHERE seq > $1 AND seq <= $2 AND input_kind = 'command' AND surface = $3 ORDER BY seq",
            &[
                &i64_of(after)?,
                &i64_of(to)?,
                &i16::from(Surface::Command.code()),
            ],
        )
        .await
        .map_err(err)?
        .iter()
        .map(|r| {
            let reply: Option<Vec<u8>> = r.try_get("core_reply").map_err(err)?;
            let at: Option<i64> = r.try_get("decided_at").map_err(err)?;
            let forwarded: Option<i64> = r.try_get("forwarded_at").map_err(err)?;
            let op_ref: Vec<u8> = r.try_get("op_ref").map_err(err)?;
            Ok(CommandRow {
                seq: u64_of(r.try_get("seq").map_err(err)?)?,
                op_ref: InputKey(
                    op_ref
                        .try_into()
                        .map_err(|_| StoreError("a reference is not 16 bytes".into()))?,
                ),
                principal: r.try_get("principal").map_err(err)?,
                body: r.try_get("body").map_err(err)?,
                received_at: u64_of(r.try_get("received_at").map_err(err)?)?,
                forwarded_at: forwarded.map(u64_of).transpose()?,
                decided: reply.zip(at.map(u64_of).transpose()?),
            })
        })
        .collect()
    }

    async fn add_refusal(&self, refusal: &NewRefusal) -> Result<(), StoreError> {
        let c = self.client().await?;
        let op_ref = refusal.op_ref.map(|k| k.0.to_vec());
        let door_key = refusal.door_key.map(|k| k.to_vec());
        // The check keeps a repeat from using up a number; the unique indexes decide a race.
        c.execute(
            "INSERT INTO issuance_refusal \
             (op_ref, door_key, operation, asset, amount, code, refused_at) \
             SELECT $1::bytea, $2::bytea, $3::text, $4::text, $5::text, $6::text, $7::bigint \
             WHERE NOT EXISTS (SELECT 1 FROM issuance_refusal \
               WHERE op_ref = $1::bytea OR (door_key = $2::bytea AND confirmed_at IS NULL)) \
             ON CONFLICT DO NOTHING",
            &[
                &op_ref,
                &door_key,
                &refusal.operation,
                &refusal.asset,
                &refusal.amount,
                &refusal.code,
                &i64_of(refusal.refused_at)?,
            ],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn open_refusals(&self, limit: u64) -> Result<OpenRefusals, StoreError> {
        let c = self.client().await?;
        let total: i64 = c
            .query_one(
                "SELECT count(*) FROM issuance_refusal WHERE confirmed_at IS NULL",
                &[],
            )
            .await
            .map_err(err)?
            .try_get(0)
            .map_err(err)?;
        let oldest = c
            .query(
                "SELECT id, operation, asset, amount, code, refused_at FROM issuance_refusal \
                 WHERE confirmed_at IS NULL ORDER BY id LIMIT $1",
                &[&i64::try_from(limit).unwrap_or(i64::MAX)],
            )
            .await
            .map_err(err)?
            .iter()
            .map(|r| {
                Ok(OpenRefusal {
                    refusal: u64_of(r.try_get("id").map_err(err)?)?,
                    operation: r.try_get("operation").map_err(err)?,
                    asset: r.try_get("asset").map_err(err)?,
                    amount: r.try_get("amount").map_err(err)?,
                    code: r.try_get("code").map_err(err)?,
                    refused_at: u64_of(r.try_get("refused_at").map_err(err)?)?,
                })
            })
            .collect::<Result<_, StoreError>>()?;
        Ok(OpenRefusals {
            total: u64_of(total)?,
            oldest,
        })
    }

    async fn confirm_refusal(&self, id: u64, by: &str, at: Time) -> Result<bool, StoreError> {
        let Ok(id) = i64::try_from(id) else {
            return Ok(false);
        };
        let c = self.client().await?;
        let n = c
            .execute(
                "UPDATE issuance_refusal SET confirmed_by = $2, confirmed_at = $3 \
                 WHERE id = $1 AND confirmed_at IS NULL",
                &[&id, &by, &i64_of(at)?],
            )
            .await
            .map_err(err)?;
        Ok(n == 1)
    }

    async fn refusal_scan(&self) -> Result<u64, StoreError> {
        let c = self.client().await?;
        let row = c
            .query_one("SELECT position FROM issuance_refusal_scan", &[])
            .await
            .map_err(err)?;
        u64_of(row.try_get(0).map_err(err)?)
    }

    async fn set_refusal_scan(&self, position: u64, head: u64) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "UPDATE issuance_refusal_scan SET position = GREATEST(LEAST(position, $2), $1)",
            &[&i64_of(position)?, &i64_of(head)?],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn rows(&self) -> Result<Vec<Row>, StoreError> {
        let c = self.client().await?;
        c.query(
            &format!("SELECT {COLUMNS} FROM received_log ORDER BY seq"),
            &[],
        )
        .await
        .map_err(err)?
        .iter()
        .map(row_of)
        .collect()
    }

    async fn delivery_pending(&self, notification: &str) -> Result<bool, StoreError> {
        self.exists(
            "SELECT EXISTS (SELECT 1 FROM received_log WHERE input_kind = 'delivery' \
             AND status <> 'Decided' AND client_key = $1)",
            Some(notification),
        )
        .await
    }

    async fn tick_pending(&self) -> Result<bool, StoreError> {
        self.exists(
            "SELECT EXISTS (SELECT 1 FROM received_log WHERE input_kind = 'tick' \
             AND status <> 'Decided')",
            None,
        )
        .await
    }

    async fn record_attempt(&self, a: Attempt) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "INSERT INTO delivery_attempt (notification, at, outcome, next_at) \
             VALUES ($1, $2, $3, $4)",
            &[
                &a.notification,
                &i64_of(a.at)?,
                &a.outcome,
                &i64_of(a.next_at)?,
            ],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn last_attempt(&self, notification: &str) -> Result<Option<Attempt>, StoreError> {
        let c = self.client().await?;
        let r = c
            .query_opt(
                "SELECT at, outcome, next_at FROM delivery_attempt WHERE notification = $1 \
                 ORDER BY id DESC LIMIT 1",
                &[&notification],
            )
            .await
            .map_err(err)?;
        r.map(|r| {
            Ok(Attempt {
                notification: notification.to_owned(),
                at: u64_of(r.get(0))?,
                outcome: r.get(1),
                next_at: u64_of(r.get(2))?,
            })
        })
        .transpose()
    }

    async fn attempts(&self, notification: &str) -> Result<u64, StoreError> {
        let c = self.client().await?;
        let n: i64 = c
            .query_one(
                "SELECT count(*) FROM delivery_attempt WHERE notification = $1",
                &[&notification],
            )
            .await
            .map_err(err)?
            .get(0);
        u64_of(n)
    }

    async fn recipient(&self, principal: &str) -> Result<Option<Recipient>, StoreError> {
        let c = self.client().await?;
        let r = c
            .query_opt(
                "SELECT endpoint, secret_nonce, secret_sealed FROM recipient WHERE principal = $1",
                &[&principal],
            )
            .await
            .map_err(err)?;
        let Some(r) = r else { return Ok(None) };
        let nonce: Option<Vec<u8>> = r.get(1);
        let sealed: Option<Vec<u8>> = r.get(2);
        let secret = match (nonce, sealed) {
            (Some(n), Some(s)) => Some(self.open(principal, &n, &s)?),
            _ => None,
        };
        Ok(Some(Recipient {
            principal: principal.to_owned(),
            endpoint: r.get(0),
            secret,
        }))
    }

    async fn put_recipient(&self, r: Recipient) -> Result<(), StoreError> {
        let (nonce, sealed) = match &r.secret {
            Some(s) => {
                let (n, s) = self.seal(&r.principal, s)?;
                (Some(n), Some(s))
            }
            None => (None, None),
        };
        let c = self.client().await?;
        c.execute(
            "INSERT INTO recipient (principal, endpoint, secret_nonce, secret_sealed) \
             VALUES ($1, $2, $3, $4) ON CONFLICT (principal) DO UPDATE SET \
             endpoint = EXCLUDED.endpoint, secret_nonce = EXCLUDED.secret_nonce, \
             secret_sealed = EXCLUDED.secret_sealed",
            &[&r.principal, &r.endpoint, &nonce, &sealed],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn answering(&self, principal: &str) -> Result<Option<Answering>, StoreError> {
        let c = self.client().await?;
        let answering = c
            .prepare_cached(
                "SELECT decided, wait_ms, set_by, set_at FROM principal_answering \
                 WHERE principal = $1",
            )
            .await
            .map_err(err)?;
        let r = c.query_opt(&answering, &[&principal]).await.map_err(err)?;
        let Some(r) = r else { return Ok(None) };
        let wait_ms: i64 = r.get(1);
        let set_at: i64 = r.get(3);
        Ok(Some(Answering {
            principal: principal.to_owned(),
            decided: r.get(0),
            wait_ms: u64_of(wait_ms)?,
            set_by: r.get(2),
            set_at: u64_of(set_at)?,
        }))
    }

    async fn put_answering(&self, a: Answering) -> Result<(), StoreError> {
        let wait_ms = i64::try_from(a.wait_ms).map_err(|e| StoreError(e.to_string()))?;
        let set_at = i64::try_from(a.set_at).map_err(|e| StoreError(e.to_string()))?;
        let c = self.client().await?;
        c.execute(
            "INSERT INTO principal_answering (principal, decided, wait_ms, set_by, set_at) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (principal) DO UPDATE SET \
             decided = EXCLUDED.decided, wait_ms = EXCLUDED.wait_ms, \
             set_by = EXCLUDED.set_by, set_at = EXCLUDED.set_at",
            &[&a.principal, &a.decided, &wait_ms, &a.set_by, &set_at],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn try_lead(&self, _replica: &str) -> Result<bool, StoreError> {
        let mut leader = self.leader.lock().await;
        if let Some(l) = leader.as_ref() {
            let alive = l.client.simple_query("SELECT 1").await.is_ok();
            if !alive {
                *leader = None;
            } else if l.held {
                return Ok(true);
            }
        }
        if leader.is_none() {
            let (client, connection) = self.config.connect(self.tls.clone()).await.map_err(err)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            *leader = Some(Leader {
                client,
                held: false,
            });
        }
        let Some(l) = leader.as_mut() else {
            return Ok(false);
        };
        let got: bool = l
            .client
            .query_one("SELECT pg_try_advisory_lock($1)", &[&LEADER_LOCK])
            .await
            .map_err(err)?
            .get(0);
        l.held = got;
        Ok(got)
    }

    async fn resign(&self, _replica: &str) -> Result<(), StoreError> {
        let mut leader = self.leader.lock().await;
        if let Some(l) = leader.take()
            && l.held
        {
            let _ = l
                .client
                .execute("SELECT pg_advisory_unlock($1)", &[&LEADER_LOCK])
                .await;
        }
        Ok(())
    }

    async fn try_feed(
        &self,
        partition: &str,
        holder: &str,
        lease: std::time::Duration,
    ) -> Result<Option<u64>, StoreError> {
        let c = self.client().await?;
        let ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
        // The database's clock, so the instances' clocks never decide who holds it. A renewal by
        // the live holder keeps the epoch; a change of holder, or a lapse, raises it.
        let row = c
            .query_opt(
                "INSERT INTO feed_lease AS l (partition, holder, epoch, expires_at, next_seq) \
                 VALUES ($1, $2, 1, clock_timestamp() + $3::bigint * interval '1 millisecond', 1) \
                 ON CONFLICT (partition) DO UPDATE SET \
                   epoch = CASE WHEN l.holder = EXCLUDED.holder \
                                 AND l.expires_at > clock_timestamp() \
                            THEN l.epoch ELSE l.epoch + 1 END, \
                   holder = EXCLUDED.holder, \
                   expires_at = EXCLUDED.expires_at \
                 WHERE l.holder = EXCLUDED.holder OR l.expires_at <= clock_timestamp() \
                 RETURNING epoch",
                &[&partition, &holder, &ms],
            )
            .await
            .map_err(err)?;
        row.map(|r| u64_of(r.get(0))).transpose()
    }

    async fn release_feed(&self, partition: &str, holder: &str) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "UPDATE feed_lease SET expires_at = clock_timestamp() - interval '1 millisecond' \
             WHERE partition = $1 AND holder = $2",
            &[&partition, &holder],
        )
        .await
        .map_err(err)?;
        Ok(())
    }

    async fn feed_live(&self, partition: &str) -> Result<bool, StoreError> {
        let c = self.client().await?;
        Ok(c.query_one(
            "SELECT EXISTS (SELECT 1 FROM feed_lease WHERE partition = $1 \
             AND expires_at > clock_timestamp())",
            &[&partition],
        )
        .await
        .map_err(err)?
        .get(0))
    }

    async fn mark_fed(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        op_refs: &[InputKey],
        at: Time,
    ) -> Result<Vec<Row>, StoreError> {
        if op_refs.is_empty() {
            return Ok(Vec::new());
        }
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        // The lease row, locked: every assignment of the partition's sequences queues here, so
        // they are gapless and unique without an index on the log.
        let lease = tx
            .query_opt(
                "SELECT next_seq FROM feed_lease WHERE partition = $1 AND holder = $2 \
                 AND epoch = $3 AND expires_at > clock_timestamp() FOR UPDATE",
                &[&partition, &holder, &i64_of(epoch)?],
            )
            .await
            .map_err(err)?;
        let Some(lease) = lease else {
            return Err(StoreError::fenced());
        };
        let mut next: i64 = lease.get(0);
        let keys: Vec<&[u8]> = op_refs.iter().map(|r| r.0.as_slice()).collect();
        let current = tx
            .query(
                "SELECT op_ref, feed_seq, status FROM received_log WHERE op_ref = ANY($1) \
                 FOR UPDATE",
                &[&keys],
            )
            .await
            .map_err(err)?;
        let mut state = std::collections::HashMap::with_capacity(current.len());
        for r in &current {
            let op: Vec<u8> = r.get(0);
            let seq: Option<i64> = r.get(1);
            let status: String = r.get(2);
            state.insert(op, (seq, status));
        }
        let mut assign: Vec<&[u8]> = Vec::new();
        let mut seqs: Vec<i64> = Vec::new();
        for k in &keys {
            if let Some((None, status)) = state.get(*k)
                && status != "Decided"
            {
                assign.push(k);
                seqs.push(next);
                next += 1;
            }
        }
        if !assign.is_empty() {
            tx.execute(
                "UPDATE received_log r SET feed_seq = v.s, feed_epoch = $3 \
                 FROM unnest($1::bytea[], $2::bigint[]) AS v(op, s) WHERE r.op_ref = v.op",
                &[&assign, &seqs, &i64_of(epoch)?],
            )
            .await
            .map_err(err)?;
            tx.execute(
                "UPDATE feed_lease SET next_seq = $2 WHERE partition = $1",
                &[&partition, &next],
            )
            .await
            .map_err(err)?;
        }
        tx.execute(
            "UPDATE received_log SET status = 'Forwarded', forwarded_at = $2 \
             WHERE op_ref = ANY($1) AND status = 'Received'",
            &[&keys, &i64_of(at)?],
        )
        .await
        .map_err(err)?;
        let rows = tx
            .query(
                &format!("SELECT {COLUMNS} FROM received_log WHERE op_ref = ANY($1)"),
                &[&keys],
            )
            .await
            .map_err(err)?;
        tx.commit().await.map_err(err)?;
        let mut by_key = std::collections::HashMap::with_capacity(rows.len());
        for r in &rows {
            let row = row_of(r)?;
            by_key.insert(row.new.op_ref, row);
        }
        op_refs
            .iter()
            .map(|k| {
                by_key
                    .remove(k)
                    .ok_or_else(|| StoreError("a forwarded row vanished".into()))
            })
            .collect()
    }

    async fn unfeed(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        from: u64,
    ) -> Result<(), StoreError> {
        self.give_back(partition, holder, epoch, from, false)
            .await
            .map(|_| ())
    }

    async fn unfeed_in_flight(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        from: u64,
    ) -> Result<u64, StoreError> {
        self.give_back(partition, holder, epoch, from, true).await
    }

    async fn copy_verifier(
        &self,
        credential: &str,
        found: Option<&crate::boundary::CredentialBody>,
        at: Time,
    ) -> Result<(), StoreError> {
        let c = self.client().await?;
        match found {
            Some(f) => c
                .execute(
                    "INSERT INTO verifier_copy (credential, identity, kind, scheme, verifier, \
                     read_at) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (credential) DO UPDATE \
                     SET identity = EXCLUDED.identity, kind = EXCLUDED.kind, \
                     scheme = EXCLUDED.scheme, verifier = EXCLUDED.verifier, \
                     read_at = EXCLUDED.read_at",
                    &[
                        &credential,
                        &f.identity,
                        &f.kind,
                        &f.scheme,
                        &f.verifier,
                        &i64_of(at)?,
                    ],
                )
                .await
                .map_err(err)?,
            None => c
                .execute(
                    "DELETE FROM verifier_copy WHERE credential = $1",
                    &[&credential],
                )
                .await
                .map_err(err)?,
        };
        Ok(())
    }

    async fn copied_verifier(
        &self,
        credential: &str,
    ) -> Result<Option<crate::boundary::CredentialBody>, StoreError> {
        let c = self.client().await?;
        Ok(c.query_opt(
            "SELECT identity, kind, scheme, verifier FROM verifier_copy WHERE credential = $1",
            &[&credential],
        )
        .await
        .map_err(err)?
        .map(|r| crate::boundary::CredentialBody {
            identity: r.get(0),
            kind: r.get(1),
            scheme: r.get(2),
            verifier: r.get(3),
        }))
    }

    async fn advertise(
        &self,
        instance: &str,
        address: &str,
        ttl: std::time::Duration,
    ) -> Result<Vec<crate::stream::RosterEntry>, StoreError> {
        let c = self.client().await?;
        let ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        // The database's clock, as the feed lease's: the instances' clocks never decide who is
        // live.
        c.execute(
            "INSERT INTO ingress_roster (instance, address, expires_at) \
             VALUES ($1, $2, clock_timestamp() + $3::bigint * interval '1 millisecond') \
             ON CONFLICT (instance) DO UPDATE SET \
               address = EXCLUDED.address, expires_at = EXCLUDED.expires_at",
            &[&instance, &address, &ms],
        )
        .await
        .map_err(err)?;
        Ok(c.query(
            "SELECT instance, address FROM ingress_roster \
             WHERE expires_at > clock_timestamp() ORDER BY instance",
            &[],
        )
        .await
        .map_err(err)?
        .into_iter()
        .map(|r| crate::stream::RosterEntry {
            instance: r.get(0),
            address: r.get(1),
        })
        .collect())
    }

    async fn withdraw(&self, instance: &str) -> Result<(), StoreError> {
        let c = self.client().await?;
        c.execute(
            "DELETE FROM ingress_roster WHERE instance = $1",
            &[&instance],
        )
        .await
        .map_err(err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every certificate of the embedded RDS bundle is read and trusted beside the Mozilla roots:
    /// A server that forces TLS (`rds.force_ssl`) presents a certificate that chains to one of
    /// them.
    #[test]
    fn the_tls_connector_trusts_the_rds_bundle() {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject as _;
        let certs = CertificateDer::pem_slice_iter(RDS_CA_BUNDLE.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(certs.len(), 111);
        assert!(tls().is_ok());
    }

    /// `T-009-14`: in production, a connection string that does not require TLS is refused
    /// before any connection is made, and the refusal never carries the string; in development,
    /// every mode is taken as written.
    #[test]
    fn t_009_14_production_refuses_a_database_connection_without_tls() {
        let parse = |s: &str| s.parse::<tokio_postgres::Config>().unwrap();
        for refused in [
            "postgres://u:hunter2@db.example:5432/ingress",
            "postgres://u:hunter2@db.example:5432/ingress?sslmode=prefer",
            "postgres://u:hunter2@db.example:5432/ingress?sslmode=disable",
            "host=db.example user=u password=hunter2 dbname=ingress",
        ] {
            let e = check_tls(&parse(refused), Profile::Production).unwrap_err();
            assert!(e.contains("sslmode=require"), "{e}");
            assert!(!e.contains("hunter2") && !e.contains("db.example"), "{e}");
            assert!(check_tls(&parse(refused), Profile::Development).is_ok());
        }
        for taken in [
            "postgres://u:p@db.example:5432/ingress?sslmode=require",
            "host=db.example user=u sslmode=require",
        ] {
            assert!(check_tls(&parse(taken), Profile::Production).is_ok());
        }
    }

    /// `T-009-14`: the store applies the check before it opens a connection, so a production
    /// replica with a plain-text string never reaches the server.
    #[tokio::test]
    async fn t_009_14_a_production_store_without_tls_refuses_to_start() {
        let refused = PgStore::connect(PgOptions {
            // Nothing listens on port 1: reaching it would be a different error.
            url: "postgres://u:hunter2@127.0.0.1:1/ingress".into(),
            sealing_key: [7; 32],
            require_sync_standby: SyncStandby::Required,
            profile: Profile::Production,
            pool_size: 1,
        })
        .await;
        let Err(e) = refused else {
            panic!("a production store without TLS started")
        };
        assert!(e.0.contains("sslmode=require"), "{}", e.0);
    }
}
