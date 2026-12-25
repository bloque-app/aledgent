-- REQ-CS-11 (amendment 0049): whether the ledger takes new holds, and the record of who changed
-- it. A hold is what `reserve` and `withdraw` make.
--
-- One row says which new holds are refused: none, withdrawals only, or all. The append of a hold
-- reads it in the same statement and keeps a share lock on it until it commits; a change locks the
-- table first, so it waits for the appends in flight and none after it gets through. No copy of
-- ingress keeps a value of its own. Every change is also added to a second table, which is only
-- added to.
--
-- REQ-CS-12: the open holds, one row each, over every copy. The append of a hold counts the rows and adds
-- its own, under the door's lock. A row leaves only when the core says that its operation is terminal. since
-- is when the hold was taken in; answered_at is when the core last said how it stands. open_holds_read is how
-- far the log was last read, in the order the core decided it (core_input_seq); no row, never. A hold that a
-- copy from before this version logs is not in open_holds: the next read of the log adds it.
--
-- How many new holds were refused, over every copy: one counter for each hour, reason and whether a hold in
-- review was among the open ones. open_for_ms is the longest any had been open.
--
-- Five new tables: received_log is not touched.
--
-- Version 11. A role limited to rows needs SELECT and UPDATE on new_holds_door (the share lock and
-- the table lock ask for UPDATE), SELECT and INSERT on new_holds_door_change, and USAGE on its
-- sequence, SELECT, INSERT and UPDATE on new_holds_refused, and SELECT, INSERT, UPDATE and DELETE on
-- open_holds and open_holds_read.

CREATE TABLE new_holds_door (
    singleton  BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    closed     TEXT    NOT NULL CHECK (closed IN ('none', 'withdrawals', 'all')),
    changed_at BIGINT  NOT NULL,
    changed_by TEXT    NOT NULL,
    reason     TEXT    NOT NULL
);

CREATE TABLE new_holds_door_change (
    id         BIGSERIAL PRIMARY KEY,
    closed     TEXT    NOT NULL CHECK (closed IN ('none', 'withdrawals', 'all')),
    changed_at BIGINT  NOT NULL,
    changed_by TEXT    NOT NULL,
    reason     TEXT    NOT NULL
);

INSERT INTO new_holds_door (closed, changed_at, changed_by, reason)
VALUES ('none', 0, '', '');

CREATE TABLE open_holds (
    op_ref      BYTEA  PRIMARY KEY CHECK (octet_length(op_ref) = 16),
    since       BIGINT NOT NULL,
    answered_at BIGINT NOT NULL,
    unsubmitted BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE TABLE open_holds_read (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    through   BIGINT  NOT NULL
);

CREATE TABLE new_holds_refused (
    hour        BIGINT  NOT NULL,
    why         TEXT    NOT NULL CHECK (why IN ('closed', 'full', 'not_counted')),
    in_review   BOOLEAN NOT NULL,
    refused     BIGINT  NOT NULL,
    open_for_ms BIGINT,
    last_at     BIGINT  NOT NULL,
    PRIMARY KEY (hour, why, in_review)
);
