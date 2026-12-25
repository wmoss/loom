-- Code review v2: conversational review envelopes with immutable rounds,
-- unified threads (comments, document comments, and delivered overall notes),
-- and threaded replies. The legacy single-shot review tables from migration 16
-- are renamed to unused `*_legacy_v1` backup tables rather than dropped so
-- existing data stays recoverable. The artifact id sequence survives, because
-- artifact ids remain immutable review subject identities.

DROP INDEX IF EXISTS idx_reviews_one_draft;
DROP INDEX IF EXISTS idx_reviews_subject;
DROP INDEX IF EXISTS idx_review_comments_review;

ALTER TABLE review_delivery_outbox RENAME TO review_delivery_outbox_legacy_v1;
ALTER TABLE review_comments RENAME TO review_comments_legacy_v1;
ALTER TABLE reviews RENAME TO reviews_legacy_v1;

CREATE TABLE reviews (
    id            INTEGER PRIMARY KEY,
    repo_root     TEXT NOT NULL,
    branch_id     TEXT NOT NULL,
    session_id    TEXT NOT NULL,
    subject_kind  TEXT NOT NULL CHECK (subject_kind IN ('changes', 'artifact')),
    subject_id    TEXT NOT NULL,
    subject_key   TEXT NOT NULL,
    subject_label TEXT NOT NULL,
    created_by    TEXT NOT NULL,
    revision      INTEGER NOT NULL DEFAULT 1,
    pending_note  TEXT NOT NULL DEFAULT '',
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    UNIQUE (created_by, session_id, subject_kind, subject_id)
);

CREATE INDEX idx_reviews_subject
    ON reviews(branch_id, session_id, subject_kind, subject_id, id);

CREATE TABLE review_rounds (
    id              INTEGER PRIMARY KEY,
    review_id       INTEGER NOT NULL REFERENCES reviews(id) ON DELETE CASCADE,
    round_number    INTEGER NOT NULL,
    delivery_key    TEXT NOT NULL UNIQUE,
    subject_version TEXT NOT NULL,
    message         TEXT NOT NULL,
    delivery_state  TEXT NOT NULL DEFAULT 'queued'
                    CHECK (delivery_state IN ('queued', 'delivering', 'retrying', 'delivered', 'failed')),
    delivery_error  TEXT,
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    lease_token     TEXT,
    lease_expires_at TEXT,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    delivered_at    TEXT,
    UNIQUE (review_id, round_number)
);

CREATE INDEX idx_review_rounds_outbox
    ON review_rounds(delivery_state, next_attempt_at, review_id, round_number);

CREATE TABLE review_threads (
    id                         INTEGER PRIMARY KEY,
    review_id                  INTEGER NOT NULL REFERENCES reviews(id) ON DELETE CASCADE,
    round_id                   INTEGER REFERENCES review_rounds(id) ON DELETE RESTRICT,
    kind                       TEXT NOT NULL CHECK (kind IN ('change', 'document', 'overall')),
    scope                      TEXT NOT NULL,
    snapshot_label             TEXT NOT NULL,
    subject_version            TEXT NOT NULL,
    anchor_json                TEXT NOT NULL,
    body                       TEXT NOT NULL,
    resolved                   INTEGER NOT NULL DEFAULT 0,
    resolved_by                TEXT,
    resolved_at                TEXT,
    resolved_notified_round_id INTEGER REFERENCES review_rounds(id) ON DELETE SET NULL,
    created_at                 TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at                 TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE INDEX idx_review_threads_review ON review_threads(review_id, id);

CREATE TABLE review_replies (
    id          INTEGER PRIMARY KEY,
    thread_id   INTEGER NOT NULL REFERENCES review_threads(id) ON DELETE CASCADE,
    review_id   INTEGER NOT NULL REFERENCES reviews(id) ON DELETE CASCADE,
    round_id    INTEGER REFERENCES review_rounds(id) ON DELETE RESTRICT,
    author_role TEXT NOT NULL CHECK (author_role IN ('reviewer', 'session')),
    author      TEXT NOT NULL,
    body        TEXT NOT NULL,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE INDEX idx_review_replies_thread ON review_replies(thread_id, id);
CREATE INDEX idx_review_replies_review ON review_replies(review_id, id);
