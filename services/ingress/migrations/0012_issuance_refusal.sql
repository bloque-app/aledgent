-- F-018 (T-018-16): the issues and redemptions that were refused, kept until a person confirms
-- each, and how far the received-log was scanned for them.
--
-- A refusal the core gave is found by its row (op_ref), one entry for good. One that left no row
-- (refused before the log, or never answered) is kept under a digest of what it was (door_key),
-- one open entry at a time. An entry names no account, principal or client key.
--
-- The scan starts where the log ends now, or before its oldest undecided row, so that refusals
-- given before this migration do not sound. received_log is only read: no change to it, and no
-- lock that holds up an append.
--
-- Version 12. A role limited to rows needs SELECT, INSERT and UPDATE on both tables, and USAGE on
-- the sequence.

CREATE TABLE issuance_refusal (
    id           BIGSERIAL PRIMARY KEY,
    op_ref       BYTEA     UNIQUE CHECK (octet_length(op_ref) = 16),
    door_key     BYTEA     CHECK (octet_length(door_key) = 32),
    operation    TEXT      NOT NULL CHECK (operation IN ('issue', 'redeem')),
    asset        TEXT      NOT NULL,
    amount       TEXT      NOT NULL,
    code         TEXT      NOT NULL,
    refused_at   BIGINT    NOT NULL,
    confirmed_by TEXT,
    confirmed_at BIGINT,
    CHECK ((op_ref IS NULL) <> (door_key IS NULL)),
    CHECK ((confirmed_by IS NULL) = (confirmed_at IS NULL))
);

CREATE UNIQUE INDEX issuance_refusal_open_door
    ON issuance_refusal (door_key) WHERE confirmed_at IS NULL;

CREATE INDEX issuance_refusal_open ON issuance_refusal (id) WHERE confirmed_at IS NULL;

CREATE TABLE issuance_refusal_scan (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    position  BIGINT  NOT NULL
);

INSERT INTO issuance_refusal_scan (position)
SELECT COALESCE(
    (SELECT min(seq) - 1 FROM received_log WHERE status <> 'Decided'),
    (SELECT max(seq) FROM received_log),
    0
);
