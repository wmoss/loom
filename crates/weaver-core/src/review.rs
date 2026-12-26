//! Conversational code review: envelopes, rounds, threads, replies, and the
//! per-round delivery outbox.
//!
//! One open envelope per reviewer and subject carries every word of a review.
//! Comments live as unified threads (`change`, `document`, or `overall`);
//! `round_id IS NULL` means pending — editable, discardable words visible only
//! to their author — while `Some(round)` marks immutable delivered history.
//! Submitting freezes one batch of pending words (comments, the pending note
//! converted into an `overall` thread, and pending reviewer replies) into a
//! new round with the exact rendered message, then queues that round for FIFO
//! delivery to the reviewed session. Resolution is instantaneous for any human
//! and never touches the reviewer's draft revision; any reply on a resolved
//! thread reopens it.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{FromRow, Row, Sqlite};
use std::collections::HashMap;
use std::fmt;

use crate::db::{iso_in_seconds, now_iso, Db};
use crate::events::Event;

/// Ceiling on threads (comments plus delivered overall notes) per review.
pub const MAX_COMMENTS_PER_REVIEW: i64 = 200;
pub const MAX_BODY_BYTES: usize = 8 * 1024;
pub const MAX_NOTE_BYTES: usize = 8 * 1024;
pub const MAX_ANCHOR_BYTES: usize = 8 * 1024;
pub const MAX_REPLY_BYTES: usize = 8 * 1024;
pub const MAX_QUOTE_BYTES: usize = 4 * 1024;
pub const MAX_CONTEXT_BYTES: usize = 1024;
pub const MAX_LABEL_BYTES: usize = 256;
/// Delivery attempts before a round is parked as `failed` for manual retry.
pub const MAX_DELIVERY_ATTEMPTS: i64 = 5;
/// How long a delivery lease is honored before it can be stolen back.
pub const ROUND_LEASE_SECS: i64 = 60;

pub const KIND_CHANGE: &str = "change";
pub const KIND_DOCUMENT: &str = "document";
pub const KIND_OVERALL: &str = "overall";

pub const ROLE_REVIEWER: &str = "reviewer";
pub const ROLE_SESSION: &str = "session";

// ---------------------------------------------------------------------------
// Anchors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactTextAnchor {
    pub quote: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    #[serde(default)]
    pub block_index: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeLineAnchor {
    pub path_bytes: String,
    pub path_display: String,
    pub side: String,
    pub start_line: u32,
    pub end_line: u32,
    pub hunk_header: String,
    #[serde(default)]
    pub context_before: Vec<String>,
    pub selected: Vec<String>,
    #[serde(default)]
    pub context_after: Vec<String>,
}

/// A comment's server-derived anchor: quoted text for document comments, a
/// line range for change comments. Overall notes carry no anchor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReviewAnchor {
    Text(ArtifactTextAnchor),
    Change(ChangeLineAnchor),
}

impl From<ArtifactTextAnchor> for ReviewAnchor {
    fn from(value: ArtifactTextAnchor) -> Self {
        Self::Text(value)
    }
}

impl From<ChangeLineAnchor> for ReviewAnchor {
    fn from(value: ChangeLineAnchor) -> Self {
        Self::Change(value)
    }
}

impl ReviewAnchor {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "document",
            Self::Change(_) => "change",
        }
    }

    fn json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }
}

fn validate_anchor(anchor: &ReviewAnchor) -> Result<()> {
    match anchor {
        ReviewAnchor::Text(anchor) => {
            if anchor.quote.trim().is_empty() {
                bail!("a non-empty text quote is required");
            }
            if anchor.quote.len() > MAX_QUOTE_BYTES {
                bail!("anchor quote exceeds the 4 KiB limit");
            }
            if anchor.prefix.len() > MAX_CONTEXT_BYTES || anchor.suffix.len() > MAX_CONTEXT_BYTES {
                bail!("anchor prefix and suffix are limited to 1 KiB each");
            }
            if anchor.block_index.is_some_and(|index| index < 0) {
                bail!("anchor block_index must be non-negative");
            }
        }
        ReviewAnchor::Change(anchor) => {
            if anchor.path_bytes.is_empty() {
                bail!("a change path identity is required");
            }
            if !matches!(anchor.side.as_str(), "old" | "new") {
                bail!("change anchor side must be old or new");
            }
            if anchor.start_line == 0 || anchor.end_line < anchor.start_line {
                bail!("change anchor range is invalid");
            }
            if anchor.selected.is_empty() {
                bail!("change anchor selected context is required");
            }
            for line in anchor
                .context_before
                .iter()
                .chain(&anchor.selected)
                .chain(&anchor.context_after)
            {
                if line.len() > MAX_CONTEXT_BYTES {
                    bail!("change anchor context lines are limited to 1 KiB");
                }
            }
        }
    }
    if anchor.json()?.len() > MAX_ANCHOR_BYTES {
        bail!("comment anchor exceeds the 8 KiB limit");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// An optimistic-concurrency refusal: another writer got there first, and the
/// caller must re-read the fresh state before retrying.
#[derive(Debug)]
pub struct DraftRevisionConflict {
    pub expected: i64,
    pub actual: i64,
}

impl fmt::Display for DraftRevisionConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "review changed (expected revision {}, current revision {})",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for DraftRevisionConflict {}

/// A comment cannot go to the agent on its own while its creator has a review
/// of the subject in progress: new words join that review's pending draft.
#[derive(Debug)]
pub struct ReviewInProgress;

impl fmt::Display for ReviewInProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a review is in progress; add the comment to it")
    }
}

impl std::error::Error for ReviewInProgress {}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, FromRow)]
pub struct Review {
    pub id: i64,
    pub repo_root: String,
    pub branch_id: String,
    pub session_id: String,
    pub subject_kind: String,
    pub subject_id: String,
    pub subject_key: String,
    pub subject_label: String,
    pub created_by: String,
    pub revision: i64,
    pub pending_note: String,
    pub created_at: String,
    pub updated_at: String,
    /// Submitted rounds, oldest first. Attached by [`get_detail`] and
    /// friends; empty on rows straight off the envelope table.
    #[sqlx(skip)]
    pub rounds: Vec<ReviewRound>,
    /// Threads (comments and delivered overall notes), oldest first.
    #[sqlx(skip)]
    pub threads: Vec<ReviewThread>,
    /// Every reply, oldest first.
    #[sqlx(skip)]
    pub replies: Vec<ReviewReply>,
}

impl Review {
    /// The review exactly as `viewer` may see it.
    ///
    /// The creator (`Some(created_by)`) sees everything: the pending note,
    /// pending threads, and pending reviewer replies. Anyone else — a peer
    /// operator, or the reviewed session (`None`) — sees only submitted
    /// history: a never-submitted draft is invisible outright, and on an open
    /// review the pending words are stripped while delivered threads, session
    /// replies, and delivered reviewer replies stay.
    pub fn for_viewer(&self, viewer: Option<&str>) -> Option<Review> {
        if viewer == Some(self.created_by.as_str()) {
            return Some(self.clone());
        }
        if self.rounds.is_empty() {
            // A private unsubmitted draft is no one else's business.
            return None;
        }
        let mut visible = self.clone();
        visible.pending_note = String::new();
        visible.threads.retain(|thread| thread.round_id.is_some());
        visible
            .replies
            .retain(|reply| reply.round_id.is_some() || reply.author_role == ROLE_SESSION);
        Some(visible)
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct ReviewRound {
    pub id: i64,
    pub review_id: i64,
    pub round_number: i64,
    pub delivery_key: String,
    pub subject_version: String,
    pub message: String,
    pub delivery_state: String,
    pub delivery_error: Option<String>,
    pub attempts: i64,
    pub next_attempt_at: String,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<String>,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct ReviewThread {
    pub id: i64,
    pub review_id: i64,
    /// `None` while the comment is pending; `Some(round)` once frozen.
    pub round_id: Option<i64>,
    pub kind: String,
    pub scope: String,
    pub snapshot_label: String,
    pub subject_version: String,
    pub anchor_json: String,
    pub body: String,
    pub resolved: bool,
    pub resolved_by: Option<String>,
    pub resolved_at: Option<String>,
    pub resolved_notified_round_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

impl ReviewThread {
    /// The thread's anchor, or `None` for overall notes and undecodable rows.
    pub fn anchor(&self) -> Option<ReviewAnchor> {
        match self.kind.as_str() {
            KIND_CHANGE => serde_json::from_str(&self.anchor_json)
                .map(ReviewAnchor::Change)
                .ok(),
            KIND_DOCUMENT => serde_json::from_str(&self.anchor_json)
                .map(ReviewAnchor::Text)
                .ok(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct ReviewReply {
    pub id: i64,
    pub thread_id: i64,
    pub review_id: i64,
    /// Pending reviewer replies are `None`; frozen ones carry their round.
    /// Session replies are always `None` — they are visible from creation.
    pub round_id: Option<i64>,
    pub author_role: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A claimed round delivery: the lease token fences every other worker.
#[derive(Debug, Clone)]
pub struct RoundDeliveryLease {
    pub token: String,
}

/// A new review envelope's subject identity.
///
/// One envelope per `(created_by, session_id, subject_kind, subject_id)` is
/// the whole invariant: scopes are lenses over a subject, never separate
/// conversations. For `changes` reviews the subject identity is the branch —
/// pass `branch_id` as `subject_id` — so words drafted under the `all`,
/// `commit:<sha>`, and `unstaged` scopes all compose onto that single
/// envelope; each thread records the scope it was written in. For `artifact`
/// reviews the identity is the artifact id.
#[derive(Debug, Clone)]
pub struct NewReview<'a> {
    pub repo_root: &'a str,
    pub branch_id: &'a str,
    pub session_id: &'a str,
    pub subject_kind: &'a str,
    pub subject_id: &'a str,
    pub subject_key: &'a str,
    pub subject_label: &'a str,
    pub created_by: &'a str,
}

#[derive(Debug, Clone)]
pub struct NewThread<'a> {
    /// `change` or `document`; `overall` notes are created by submit.
    pub kind: &'a str,
    pub scope: &'a str,
    pub snapshot_label: &'a str,
    pub subject_version: &'a str,
    pub anchor: Option<&'a ReviewAnchor>,
    pub body: &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadPatch<'a> {
    pub body: Option<&'a str>,
    pub anchor: Option<&'a ReviewAnchor>,
    pub subject_version: Option<&'a str>,
    pub snapshot_label: Option<&'a str>,
    pub scope: Option<&'a str>,
}

/// The result of a submission: the envelope, the frozen round (absent when
/// nothing was pending and the submit was a read), and the `review_submitted`
/// event under the same rule.
#[derive(Debug, Clone)]
pub struct Submission {
    pub review: Review,
    pub round: Option<ReviewRound>,
    pub event: Option<Event>,
}

const SELECT_REVIEW: &str = "SELECT id, repo_root, branch_id, session_id, subject_kind, \
    subject_id, subject_key, subject_label, created_by, revision, pending_note, created_at, \
    updated_at FROM reviews";

const ROUND_COLUMNS: &str = "id, review_id, round_number, delivery_key, subject_version, \
    message, delivery_state, delivery_error, attempts, next_attempt_at, lease_token, \
    lease_expires_at, created_at, delivered_at";
const SELECT_ROUND: &str = "SELECT id, review_id, round_number, delivery_key, subject_version, \
    message, delivery_state, delivery_error, attempts, next_attempt_at, lease_token, \
    lease_expires_at, created_at, delivered_at FROM review_rounds";

const THREAD_COLUMNS: &str = "id, review_id, round_id, kind, scope, snapshot_label, \
    subject_version, anchor_json, body, resolved, resolved_by, resolved_at, \
    resolved_notified_round_id, created_at, updated_at";
const SELECT_THREAD: &str = "SELECT id, review_id, round_id, kind, scope, snapshot_label, \
    subject_version, anchor_json, body, resolved, resolved_by, resolved_at, \
    resolved_notified_round_id, created_at, updated_at FROM review_threads";

const REPLY_COLUMNS: &str = "id, thread_id, review_id, round_id, author_role, author, body, \
    created_at, updated_at";
const SELECT_REPLY: &str = "SELECT id, thread_id, review_id, round_id, author_role, author, body, \
    created_at, updated_at FROM review_replies";

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

fn validate_bounded(value: &str, label: &str, bound: usize) -> Result<()> {
    if value.len() > bound {
        bail!("{label} exceeds the {} byte limit", bound);
    }
    Ok(())
}

/// Validate a comment thread's inputs and return the normalized
/// `(kind, trimmed body, anchor json)` to store.
fn validate_comment(new: &NewThread<'_>) -> Result<(&'static str, String, String)> {
    let body = new.body.trim();
    if body.is_empty() {
        bail!("comment body is required");
    }
    validate_bounded(body, "comment body", MAX_BODY_BYTES)?;
    let kind = match new.kind {
        KIND_CHANGE => KIND_CHANGE,
        KIND_DOCUMENT => KIND_DOCUMENT,
        other => bail!("unknown comment kind {other:?}"),
    };
    let Some(anchor) = new.anchor else {
        bail!("a {kind} comment requires an anchor");
    };
    if anchor.kind() != kind {
        bail!("anchor kind does not match comment kind");
    }
    validate_anchor(anchor)?;
    if new.subject_version.trim().is_empty() {
        bail!("a non-empty subject version is required");
    }
    validate_bounded(
        new.subject_version,
        "comment subject version",
        MAX_LABEL_BYTES,
    )?;
    validate_bounded(new.scope, "comment scope", MAX_LABEL_BYTES)?;
    validate_bounded(
        new.snapshot_label,
        "comment snapshot label",
        MAX_LABEL_BYTES,
    )?;
    Ok((kind, body.to_string(), anchor.json()?))
}

fn validate_note(note: &str) -> Result<String> {
    let note = note.trim();
    validate_bounded(note, "overall note", MAX_NOTE_BYTES)?;
    Ok(note.to_string())
}

fn validate_reply_body(body: &str) -> Result<String> {
    let body = body.trim();
    if body.is_empty() {
        bail!("reply body is required");
    }
    validate_bounded(body, "reply body", MAX_REPLY_BYTES)?;
    Ok(body.to_string())
}

// ---------------------------------------------------------------------------
// Shared transaction helpers
// ---------------------------------------------------------------------------

async fn review_in<'e, E>(executor: E, id: i64) -> Result<Option<Review>>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    Ok(
        sqlx::query_as::<_, Review>(&format!("{SELECT_REVIEW} WHERE id = ?"))
            .bind(id)
            .fetch_optional(executor)
            .await?,
    )
}

async fn threads_in<'e, E>(executor: E, review_id: i64) -> Result<Vec<ReviewThread>>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    Ok(sqlx::query_as::<_, ReviewThread>(&format!(
        "{SELECT_THREAD} WHERE review_id = ? ORDER BY id"
    ))
    .bind(review_id)
    .fetch_all(executor)
    .await?)
}

async fn replies_in<'e, E>(executor: E, review_id: i64) -> Result<Vec<ReviewReply>>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    Ok(
        sqlx::query_as::<_, ReviewReply>(&format!(
            "{SELECT_REPLY} WHERE review_id = ? ORDER BY id"
        ))
        .bind(review_id)
        .fetch_all(executor)
        .await?,
    )
}

async fn rounds_in<'e, E>(executor: E, review_id: i64) -> Result<Vec<ReviewRound>>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    Ok(sqlx::query_as::<_, ReviewRound>(&format!(
        "{SELECT_ROUND} WHERE review_id = ? ORDER BY round_number"
    ))
    .bind(review_id)
    .fetch_all(executor)
    .await?)
}

async fn thread_in<'e, E>(executor: E, thread_id: i64, review_id: i64) -> Result<ReviewThread>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query_as::<_, ReviewThread>(&format!("{SELECT_THREAD} WHERE id = ? AND review_id = ?"))
        .bind(thread_id)
        .bind(review_id)
        .fetch_optional(executor)
        .await?
        .ok_or_else(|| anyhow!("review thread not found"))
}

/// The column values for one new thread row.
struct ThreadRow<'a> {
    kind: &'a str,
    scope: &'a str,
    snapshot_label: &'a str,
    subject_version: &'a str,
    anchor_json: &'a str,
    body: &'a str,
    round_id: Option<i64>,
}

async fn insert_thread<'e, E>(
    executor: E,
    review_id: i64,
    row: ThreadRow<'_>,
    now: &str,
) -> Result<ReviewThread>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    Ok(sqlx::query_as::<_, ReviewThread>(&format!(
        "INSERT INTO review_threads
            (review_id, round_id, kind, scope, snapshot_label, subject_version,
             anchor_json, body, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING {THREAD_COLUMNS}"
    ))
    .bind(review_id)
    .bind(row.round_id)
    .bind(row.kind)
    .bind(row.scope)
    .bind(row.snapshot_label)
    .bind(row.subject_version)
    .bind(row.anchor_json)
    .bind(row.body)
    .bind(now)
    .bind(now)
    .fetch_one(executor)
    .await?)
}

/// Load the creator's envelope and enforce the optimistic revision guard.
async fn require_creator_review(
    tx: &mut crate::db::DbTransaction<'_>,
    review_id: i64,
    creator: &str,
    expected_revision: i64,
) -> Result<Review> {
    let review = review_in(&mut **tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review not found"))?;
    if review.created_by != creator {
        bail!("only the review's creator may change its pending words");
    }
    if review.revision != expected_revision {
        return Err(anyhow!(DraftRevisionConflict {
            expected: expected_revision,
            actual: review.revision,
        }));
    }
    Ok(review)
}

/// Bump the envelope revision inside the caller's immediate transaction. The
/// prior guard makes the stale-revision arm unreachable in-process; it stays
/// a hard error rather than a silent second writer.
async fn bump_revision(
    tx: &mut crate::db::DbTransaction<'_>,
    review_id: i64,
    expected_revision: i64,
    now: &str,
) -> Result<()> {
    let updated = sqlx::query(
        "UPDATE reviews SET revision = revision + 1, updated_at = ?
         WHERE id = ? AND revision = ?",
    )
    .bind(now)
    .bind(review_id)
    .bind(expected_revision)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() != 1 {
        bail!("review changed while applying the mutation");
    }
    Ok(())
}

/// Whether the envelope carries any pending words: a non-empty pending note,
/// a pending comment, or a pending reviewer reply.
async fn has_pending_words<'e, E>(executor: E, review: &Review) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    if !review.pending_note.trim().is_empty() {
        return Ok(true);
    }
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM review_threads
          WHERE review_id = ? AND round_id IS NULL)
        OR EXISTS(SELECT 1 FROM review_replies
          WHERE review_id = ? AND author_role = 'reviewer' AND round_id IS NULL)",
    )
    .bind(review.id)
    .bind(review.id)
    .fetch_one(executor)
    .await?;
    Ok(pending)
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

pub async fn get(db: &Db, id: i64) -> Result<Option<Review>> {
    review_in(db, id).await
}

pub async fn get_round(db: &Db, id: i64) -> Result<Option<ReviewRound>> {
    Ok(
        sqlx::query_as::<_, ReviewRound>(&format!("{SELECT_ROUND} WHERE id = ?"))
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

/// Every envelope on one subject, oldest first. Visibility filtering (pending
/// words are their author's alone) is the caller's DTO concern.
pub async fn list_for_subject(
    db: &Db,
    session_id: &str,
    subject_kind: &str,
    subject_id: &str,
) -> Result<Vec<Review>> {
    Ok(sqlx::query_as::<_, Review>(&format!(
        "{SELECT_REVIEW}
         WHERE session_id = ? AND subject_kind = ? AND subject_id = ?
         ORDER BY id"
    ))
    .bind(session_id)
    .bind(subject_kind)
    .bind(subject_id)
    .fetch_all(db)
    .await?)
}

pub async fn rounds(db: &Db, review_id: i64) -> Result<Vec<ReviewRound>> {
    rounds_in(db, review_id).await
}

/// One review with its rounds, threads, and replies attached — the full
/// material a viewer projection ([`Review::for_viewer`]) or a DTO is built
/// from.
pub async fn get_detail(db: &Db, id: i64) -> Result<Option<Review>> {
    let Some(review) = review_in(db, id).await? else {
        return Ok(None);
    };
    Ok(Some(attach_detail(db, review).await?))
}

async fn attach_detail(db: &Db, mut review: Review) -> Result<Review> {
    review.rounds = rounds_in(db, review.id).await?;
    review.threads = threads_in(db, review.id).await?;
    review.replies = replies_in(db, review.id).await?;
    Ok(review)
}

/// One review as `viewer` may see it: the full detail for the creator, only
/// submitted history for anyone else, and nothing for a peer or the session
/// while the review is still a private draft. Pass `None` for the reviewed
/// session itself.
pub async fn get_visible(db: &Db, id: i64, viewer: Option<&str>) -> Result<Option<Review>> {
    let Some(review) = get_detail(db, id).await? else {
        return Ok(None);
    };
    Ok(review.for_viewer(viewer))
}

/// Every review on one subject as `viewer` may see it, oldest first. Draft
/// envelopes invisible to the viewer are omitted entirely.
pub async fn list_visible(
    db: &Db,
    session_id: &str,
    subject_kind: &str,
    subject_id: &str,
    viewer: Option<&str>,
) -> Result<Vec<Review>> {
    let mut visible = Vec::new();
    for review in list_for_subject(db, session_id, subject_kind, subject_id).await? {
        if let Some(review) = attach_detail(db, review).await?.for_viewer(viewer) {
            visible.push(review);
        }
    }
    Ok(visible)
}

pub async fn threads(db: &Db, review_id: i64) -> Result<Vec<ReviewThread>> {
    threads_in(db, review_id).await
}

pub async fn replies(db: &Db, review_id: i64) -> Result<Vec<ReviewReply>> {
    replies_in(db, review_id).await
}

/// Return the creator's existing envelope for this exact session/subject, or
/// create it. The `UNIQUE (created_by, session_id, subject_kind, subject_id)`
/// constraint is the concurrency guard.
pub async fn get_or_create(db: &Db, new: &NewReview<'_>) -> Result<Review> {
    let mut tx = crate::db::begin_immediate(db).await?;
    let review = get_or_create_in(&mut tx, new).await?;
    tx.commit().await?;
    Ok(review)
}

async fn get_or_create_in(
    tx: &mut crate::db::DbTransaction<'_>,
    new: &NewReview<'_>,
) -> Result<Review> {
    sqlx::query(
        "INSERT INTO reviews
            (repo_root, branch_id, session_id, subject_kind, subject_id, subject_key,
             subject_label, created_by)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(created_by, session_id, subject_kind, subject_id) DO NOTHING",
    )
    .bind(new.repo_root)
    .bind(new.branch_id)
    .bind(new.session_id)
    .bind(new.subject_kind)
    .bind(new.subject_id)
    .bind(new.subject_key)
    .bind(new.subject_label)
    .bind(new.created_by)
    .execute(&mut **tx)
    .await?;
    sqlx::query_as::<_, Review>(&format!(
        "{SELECT_REVIEW}
         WHERE created_by = ? AND session_id = ? AND subject_kind = ? AND subject_id = ?"
    ))
    .bind(new.created_by)
    .bind(new.session_id)
    .bind(new.subject_kind)
    .bind(new.subject_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(Into::into)
}

// ---------------------------------------------------------------------------
// Pending-word mutations (creator only, revision-guarded)
// ---------------------------------------------------------------------------

/// Set (or clear) the pending overall note.
pub async fn update_note(
    db: &Db,
    review_id: i64,
    creator: &str,
    expected_revision: i64,
    note: &str,
) -> Result<Review> {
    let note = validate_note(note)?;
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    let now = now_iso();
    sqlx::query("UPDATE reviews SET pending_note = ? WHERE id = ?")
        .bind(&note)
        .bind(review_id)
        .execute(&mut *tx)
        .await?;
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review vanished inside its own transaction"))?;
    tx.commit().await?;
    Ok(review)
}

/// Add a pending anchored comment.
pub async fn add_comment(
    db: &Db,
    review_id: i64,
    creator: &str,
    expected_revision: i64,
    new: &NewThread<'_>,
) -> Result<Review> {
    let (kind, body, anchor_json) = validate_comment(new)?;
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_threads WHERE review_id = ?")
        .bind(review_id)
        .fetch_one(&mut *tx)
        .await?;
    if count >= MAX_COMMENTS_PER_REVIEW {
        bail!("a review may contain at most {MAX_COMMENTS_PER_REVIEW} threads");
    }
    let now = now_iso();
    insert_thread(
        &mut *tx,
        review_id,
        ThreadRow {
            kind,
            scope: new.scope,
            snapshot_label: new.snapshot_label,
            subject_version: new.subject_version,
            anchor_json: &anchor_json,
            body: &body,
            round_id: None,
        },
        &now,
    )
    .await?;
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review vanished inside its own transaction"))?;
    tx.commit().await?;
    Ok(review)
}

/// Edit and/or re-anchor a pending comment. Delivered comments are history.
pub async fn update_comment(
    db: &Db,
    review_id: i64,
    thread_id: i64,
    creator: &str,
    expected_revision: i64,
    patch: &ThreadPatch<'_>,
) -> Result<Review> {
    if patch.body.is_none()
        && patch.anchor.is_none()
        && patch.subject_version.is_none()
        && patch.snapshot_label.is_none()
        && patch.scope.is_none()
    {
        bail!("comment update is empty");
    }
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    let current = thread_in(&mut *tx, thread_id, review_id).await?;
    if current.round_id.is_some() {
        bail!("a delivered comment is immutable history");
    }
    if let Some(anchor) = patch.anchor {
        validate_anchor(anchor)?;
        if anchor.kind() != current.kind {
            bail!(
                "an anchor of kind {} cannot replace a {} comment",
                anchor.kind(),
                current.kind
            );
        }
    }
    if let Some(body) = patch.body {
        let body = body.trim();
        if body.is_empty() {
            bail!("comment body is required");
        }
        validate_bounded(body, "comment body", MAX_BODY_BYTES)?;
    }
    if let Some(subject_version) = patch.subject_version {
        if subject_version.trim().is_empty() {
            bail!("a non-empty subject version is required");
        }
        validate_bounded(subject_version, "comment subject version", MAX_LABEL_BYTES)?;
    }
    if let Some(snapshot_label) = patch.snapshot_label {
        validate_bounded(snapshot_label, "comment snapshot label", MAX_LABEL_BYTES)?;
    }
    if let Some(scope) = patch.scope {
        validate_bounded(scope, "comment scope", MAX_LABEL_BYTES)?;
    }
    let anchor_json = match patch.anchor {
        Some(anchor) => anchor.json()?,
        None => current.anchor_json.clone(),
    };
    let body = patch.body.map(str::trim).unwrap_or(&current.body);
    let now = now_iso();
    let updated = sqlx::query(
        "UPDATE review_threads
         SET subject_version = ?, snapshot_label = ?, scope = ?, anchor_json = ?, body = ?,
             updated_at = ?
         WHERE id = ? AND review_id = ? AND round_id IS NULL",
    )
    .bind(patch.subject_version.unwrap_or(&current.subject_version))
    .bind(patch.snapshot_label.unwrap_or(&current.snapshot_label))
    .bind(patch.scope.unwrap_or(&current.scope))
    .bind(&anchor_json)
    .bind(body)
    .bind(&now)
    .bind(thread_id)
    .bind(review_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        bail!("a delivered comment is immutable history");
    }
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review vanished inside its own transaction"))?;
    tx.commit().await?;
    Ok(review)
}

/// Delete a pending comment. Delivered comments are history.
pub async fn delete_comment(
    db: &Db,
    review_id: i64,
    thread_id: i64,
    creator: &str,
    expected_revision: i64,
) -> Result<Review> {
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    let removed = sqlx::query(
        "DELETE FROM review_threads WHERE id = ? AND review_id = ? AND round_id IS NULL",
    )
    .bind(thread_id)
    .bind(review_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !removed {
        bail!("pending review comment not found");
    }
    let now = now_iso();
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review vanished inside its own transaction"))?;
    tx.commit().await?;
    Ok(review)
}

/// Add the reviewer's reply to a delivered thread. Queued as a pending word
/// until submit; reopens the thread if it was resolved.
pub async fn add_reviewer_reply(
    db: &Db,
    review_id: i64,
    thread_id: i64,
    reviewer: &str,
    expected_revision: i64,
    body: &str,
) -> Result<(ReviewThread, ReviewReply)> {
    let body = validate_reply_body(body)?;
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, reviewer, expected_revision).await?;
    let thread = delivered_thread(&mut tx, thread_id, review_id).await?;
    let now = now_iso();
    let reply = insert_reply(
        &mut tx,
        thread_id,
        review_id,
        ROLE_REVIEWER,
        reviewer,
        &body,
        &now,
    )
    .await?;
    reopen_if_resolved(&mut tx, &thread, &now).await?;
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let thread = thread_in(&mut *tx, thread_id, review_id).await?;
    tx.commit().await?;
    Ok((thread, reply))
}

/// Add the reviewed session's reply. Immediately visible and immutable; never
/// touches the reviewer's draft revision.
pub async fn add_session_reply(
    db: &Db,
    review_id: i64,
    thread_id: i64,
    session_id: &str,
    body: &str,
) -> Result<(ReviewThread, ReviewReply)> {
    let body = validate_reply_body(body)?;
    let mut tx = crate::db::begin_immediate(db).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review not found"))?;
    if review.session_id != session_id {
        bail!("only the reviewed session may reply as the session");
    }
    let thread = delivered_thread(&mut tx, thread_id, review_id).await?;
    let now = now_iso();
    let reply = insert_reply(
        &mut tx,
        thread_id,
        review_id,
        ROLE_SESSION,
        session_id,
        &body,
        &now,
    )
    .await?;
    reopen_if_resolved(&mut tx, &thread, &now).await?;
    let thread = thread_in(&mut *tx, thread_id, review_id).await?;
    tx.commit().await?;
    Ok((thread, reply))
}

async fn delivered_thread(
    tx: &mut crate::db::DbTransaction<'_>,
    thread_id: i64,
    review_id: i64,
) -> Result<ReviewThread> {
    let thread = thread_in(&mut **tx, thread_id, review_id).await?;
    if thread.round_id.is_none() {
        bail!("threads can only be answered once delivered");
    }
    Ok(thread)
}

async fn insert_reply(
    tx: &mut crate::db::DbTransaction<'_>,
    thread_id: i64,
    review_id: i64,
    author_role: &str,
    author: &str,
    body: &str,
    now: &str,
) -> Result<ReviewReply> {
    Ok(sqlx::query_as::<_, ReviewReply>(&format!(
        "INSERT INTO review_replies
            (thread_id, review_id, round_id, author_role, author, body, created_at, updated_at)
         VALUES (?, ?, NULL, ?, ?, ?, ?, ?)
         RETURNING {REPLY_COLUMNS}"
    ))
    .bind(thread_id)
    .bind(review_id)
    .bind(author_role)
    .bind(author)
    .bind(body)
    .bind(now)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?)
}

/// Any reply on a resolved thread reopens it, so no answer hides inside a
/// collapsed resolved card. Reopening also clears the notified marker so a
/// later re-resolve is announced in a future round.
async fn reopen_if_resolved(
    tx: &mut crate::db::DbTransaction<'_>,
    thread: &ReviewThread,
    now: &str,
) -> Result<()> {
    if !thread.resolved {
        return Ok(());
    }
    sqlx::query(
        "UPDATE review_threads
         SET resolved = 0, resolved_by = NULL, resolved_at = NULL,
             resolved_notified_round_id = NULL, updated_at = ?
         WHERE id = ?",
    )
    .bind(now)
    .bind(thread.id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Edit a pending reviewer reply. Once submitted it is history.
pub async fn update_reply(
    db: &Db,
    review_id: i64,
    reply_id: i64,
    creator: &str,
    expected_revision: i64,
    body: &str,
) -> Result<Review> {
    let body = validate_reply_body(body)?;
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    let now = now_iso();
    let updated = sqlx::query(
        "UPDATE review_replies SET body = ?, updated_at = ?
         WHERE id = ? AND review_id = ? AND author = ?
           AND author_role = 'reviewer' AND round_id IS NULL",
    )
    .bind(&body)
    .bind(&now)
    .bind(reply_id)
    .bind(review_id)
    .bind(creator)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        bail!("pending reviewer reply not found");
    }
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review vanished inside its own transaction"))?;
    tx.commit().await?;
    Ok(review)
}

/// Delete a pending reviewer reply. Once submitted it is history.
pub async fn delete_reply(
    db: &Db,
    review_id: i64,
    reply_id: i64,
    creator: &str,
    expected_revision: i64,
) -> Result<Review> {
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    let removed = sqlx::query(
        "DELETE FROM review_replies
         WHERE id = ? AND review_id = ? AND author = ?
           AND author_role = 'reviewer' AND round_id IS NULL",
    )
    .bind(reply_id)
    .bind(review_id)
    .bind(creator)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !removed {
        bail!("pending reviewer reply not found");
    }
    let now = now_iso();
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review vanished inside its own transaction"))?;
    tx.commit().await?;
    Ok(review)
}

// ---------------------------------------------------------------------------
// Resolution (any human, instantaneous, never bumps the draft revision)
// ---------------------------------------------------------------------------

/// Resolve or reopen a delivered thread. Any human operator may call this;
/// callers keep agents out. The reviewer's pending draft is untouched: the
/// envelope revision does not move.
pub async fn set_resolved(
    db: &Db,
    review_id: i64,
    thread_id: i64,
    resolved: bool,
    by: &str,
) -> Result<ReviewThread> {
    let now = now_iso();
    let mut tx = crate::db::begin_immediate(db).await?;
    let row = sqlx::query_as::<_, ReviewThread>(&format!(
        "UPDATE review_threads
         SET resolved = ?, resolved_by = ?, resolved_at = ?,
             resolved_notified_round_id =
                 CASE WHEN ? = 0 THEN NULL ELSE resolved_notified_round_id END,
             updated_at = ?
         WHERE id = ? AND review_id = ? AND round_id IS NOT NULL
         RETURNING {THREAD_COLUMNS}"
    ))
    .bind(resolved)
    .bind(if resolved { Some(by) } else { None })
    .bind(if resolved { Some(&now) } else { None })
    .bind(resolved)
    .bind(&now)
    .bind(thread_id)
    .bind(review_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow!("delivered review thread not found"))?;
    tx.commit().await?;
    Ok(row)
}

// ---------------------------------------------------------------------------
// Submission
// ---------------------------------------------------------------------------

/// Freeze every pending word into a new round. Nothing pending makes the call
/// a harmless read: no round, no event, no revision change.
pub async fn submit(
    db: &Db,
    review_id: i64,
    creator: &str,
    expected_revision: i64,
    subject_version: &str,
) -> Result<Submission> {
    let subject_version = subject_version.trim();
    if subject_version.is_empty() {
        bail!("the reviewed subject version is required");
    }
    let mut tx = crate::db::begin_immediate(db).await?;
    let submitted = submit_in(
        &mut tx,
        review_id,
        creator,
        expected_revision,
        subject_version,
    )
    .await?;
    tx.commit().await?;
    let review = get(db, review_id)
        .await?
        .ok_or_else(|| anyhow!("submitted review vanished"))?;
    Ok(Submission {
        review,
        round: submitted.as_ref().map(|(round, _)| round.clone()),
        event: submitted.map(|(_, event)| event),
    })
}

/// The exact message the next submit would freeze, for the submission tray's
/// live preview. Mirrors [`submit_in`] word for word; the one detail a
/// preview cannot know is the pending note's thread id, which submit mints,
/// so the preview names the id the next `review_threads` insert will take.
/// Empty when nothing is pending.
pub async fn preview_pending_message(
    db: &Db,
    review_id: i64,
    subject_version: &str,
) -> Result<String> {
    let subject_version = subject_version.trim();
    if subject_version.is_empty() {
        bail!("the reviewed subject version is required");
    }
    let mut tx = crate::db::begin_immediate(db).await?;
    let review = review_in(&mut *tx, review_id)
        .await?
        .ok_or_else(|| anyhow!("review not found"))?;
    let Some(words) = pending_round_words(&mut tx, &review).await? else {
        return Ok(String::new());
    };
    let note_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM review_threads")
        .fetch_one(&mut *tx)
        .await?;
    let message = render_round_message(&RoundMessageInput {
        round_number: words.round_number,
        subject_kind: &review.subject_kind,
        subject_label: &review.subject_label,
        subject_version,
        note: (!words.pending_note.is_empty()).then(|| NoteMessage {
            id: note_id,
            body: &words.pending_note,
        }),
        comments: words.pending_threads,
        reply_groups: words.reply_groups,
        newly_resolved: words.newly_resolved,
    });
    Ok(message)
}

/// The pending words of one submission, gathered under the caller's
/// transaction: everything [`render_round_message`] needs plus the counts the
/// freeze step checks. `None` when nothing is pending — the submit is a read.
struct PendingRoundWords {
    round_number: i64,
    pending_note: String,
    pending_threads: Vec<ReviewThread>,
    reply_groups: Vec<ReplyMessageGroup>,
    newly_resolved: Vec<i64>,
    thread_count: usize,
}

async fn pending_round_words(
    tx: &mut crate::db::DbTransaction<'_>,
    review: &Review,
) -> Result<Option<PendingRoundWords>> {
    let pending_note = review.pending_note.trim().to_string();
    let all_threads = threads_in(&mut **tx, review.id).await?;
    let pending_threads: Vec<ReviewThread> = all_threads
        .iter()
        .filter(|thread| thread.round_id.is_none())
        .cloned()
        .collect();
    let pending_replies: Vec<ReviewReply> = replies_in(&mut **tx, review.id)
        .await?
        .into_iter()
        .filter(|reply| reply.author_role == ROLE_REVIEWER && reply.round_id.is_none())
        .collect();
    if pending_note.is_empty() && pending_threads.is_empty() && pending_replies.is_empty() {
        return Ok(None);
    }

    let round_number: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(round_number), 0) + 1 FROM review_rounds WHERE review_id = ?",
    )
    .bind(review.id)
    .fetch_one(&mut **tx)
    .await?;

    // Group the frozen reviewer replies under the delivered threads they answer.
    let by_id: HashMap<i64, ReviewThread> = all_threads
        .into_iter()
        .map(|thread| (thread.id, thread))
        .collect();
    let mut grouped: HashMap<i64, Vec<ReviewReply>> = HashMap::new();
    for reply in &pending_replies {
        grouped
            .entry(reply.thread_id)
            .or_default()
            .push(reply.clone());
    }
    let mut reply_groups = Vec::new();
    for (thread_id, replies) in grouped {
        let Some(thread) = by_id.get(&thread_id) else {
            bail!("reply targets a thread outside its own review");
        };
        reply_groups.push(ReplyMessageGroup {
            thread: thread.clone(),
            replies,
        });
    }
    reply_groups.sort_by_key(|group| group.thread.id);
    for group in &mut reply_groups {
        group.replies.sort_by_key(|reply| reply.id);
    }

    let newly_resolved: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM review_threads
         WHERE review_id = ? AND resolved = 1 AND resolved_notified_round_id IS NULL
           AND round_id IS NOT NULL
         ORDER BY id",
    )
    .bind(review.id)
    .fetch_all(&mut **tx)
    .await?;

    Ok(Some(PendingRoundWords {
        round_number,
        pending_note,
        pending_threads,
        reply_groups,
        newly_resolved,
        thread_count: by_id.len(),
    }))
}

/// Submit inside the caller's transaction. Returns the frozen round plus the
/// `review_submitted` event, or `None` when there was nothing pending.
async fn submit_in(
    tx: &mut crate::db::DbTransaction<'_>,
    review_id: i64,
    creator: &str,
    expected_revision: i64,
    subject_version: &str,
) -> Result<Option<(ReviewRound, Event)>> {
    let review = require_creator_review(tx, review_id, creator, expected_revision).await?;
    let Some(words) = pending_round_words(tx, &review).await? else {
        // A resubmit with nothing pending is a read, not an error or a
        // duplicate delivery.
        return Ok(None);
    };

    let now = now_iso();

    // The note becomes its own `overall` thread now, so it inherits replies,
    // resolution, and reply-by-id exactly like any other thread — and counts
    // against the same per-review thread ceiling.
    let note = if words.pending_note.is_empty() {
        None
    } else {
        if words.thread_count >= MAX_COMMENTS_PER_REVIEW as usize {
            bail!("a review may contain at most {MAX_COMMENTS_PER_REVIEW} threads");
        }
        let inserted = insert_thread(
            &mut **tx,
            review_id,
            ThreadRow {
                kind: KIND_OVERALL,
                scope: "",
                snapshot_label: "",
                subject_version,
                anchor_json: "{}",
                body: &words.pending_note,
                round_id: None,
            },
            &now,
        )
        .await?;
        Some(inserted)
    };

    let message = render_round_message(&RoundMessageInput {
        round_number: words.round_number,
        subject_kind: &review.subject_kind,
        subject_label: &review.subject_label,
        subject_version,
        note: note.as_ref().map(|thread| NoteMessage {
            id: thread.id,
            body: &thread.body,
        }),
        comments: words.pending_threads,
        reply_groups: words.reply_groups,
        newly_resolved: words.newly_resolved,
    });

    // Freeze the batch: fresh identity, exact message, queued for delivery.
    let round = sqlx::query_as::<_, ReviewRound>(&format!(
        "INSERT INTO review_rounds
            (review_id, round_number, delivery_key, subject_version, message,
             delivery_state, next_attempt_at, created_at)
         VALUES (?, ?, 'review-round:' || lower(hex(randomblob(16))), ?, ?, 'queued', ?, ?)
         RETURNING {ROUND_COLUMNS}"
    ))
    .bind(review_id)
    .bind(words.round_number)
    .bind(subject_version)
    .bind(&message)
    .bind(&now)
    .bind(&now)
    .fetch_one(&mut **tx)
    .await?;

    // The words in the batch are no longer rewritable from the reviewer side.
    sqlx::query(
        "UPDATE review_threads SET round_id = ?
         WHERE review_id = ? AND round_id IS NULL",
    )
    .bind(round.id)
    .bind(review_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE review_replies SET round_id = ?
         WHERE review_id = ? AND author_role = 'reviewer' AND round_id IS NULL",
    )
    .bind(round.id)
    .bind(review_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE review_threads SET resolved_notified_round_id = ?
         WHERE review_id = ? AND resolved = 1 AND resolved_notified_round_id IS NULL
           AND round_id IS NOT NULL",
    )
    .bind(round.id)
    .bind(review_id)
    .execute(&mut **tx)
    .await?;

    // The composer clears; the envelope stays open for follow-up words.
    let updated = sqlx::query(
        "UPDATE reviews SET pending_note = '', revision = revision + 1, updated_at = ?
         WHERE id = ? AND revision = ?",
    )
    .bind(&now)
    .bind(review_id)
    .bind(expected_revision)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() != 1 {
        bail!("review changed while submitting");
    }

    let event_data = json!({
        "review_id": review_id,
        "round_id": round.id,
        "round_number": round.round_number,
        "delivery_key": round.delivery_key,
        "created_by": creator,
        "session_id": review.session_id,
        "subject": {
            "kind": review.subject_kind,
            "id": review.subject_id,
            "key": review.subject_key,
            "label": review.subject_label,
            "version": subject_version,
        },
        "message": message,
    });
    let event_row = sqlx::query(
        "INSERT INTO events (branch_id, kind, data)
         VALUES (?, 'review_submitted', ?) RETURNING id, created_at",
    )
    .bind(&review.branch_id)
    .bind(event_data.to_string())
    .fetch_one(&mut **tx)
    .await?;
    let event = Event {
        id: event_row.get("id"),
        branch_id: review.branch_id.clone(),
        kind: "review_submitted".to_string(),
        data: event_data,
        created_at: event_row.get("created_at"),
    };
    Ok(Some((round, event)))
}

/// Create, fill, and submit a single-comment review in one transaction, for
/// a comment that goes to the agent at once. Refuses with [`ReviewInProgress`]
/// when the caller has any pending words on the subject's envelope.
pub async fn send_comment(
    db: &Db,
    new: &NewReview<'_>,
    comment: &NewThread<'_>,
) -> Result<Submission> {
    let (kind, body, anchor_json) = validate_comment(comment)?;
    let mut tx = crate::db::begin_immediate(db).await?;
    let review = get_or_create_in(&mut tx, new).await?;
    if has_pending_words(&mut *tx, &review).await? {
        return Err(anyhow!(ReviewInProgress));
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_threads WHERE review_id = ?")
        .bind(review.id)
        .fetch_one(&mut *tx)
        .await?;
    if count >= MAX_COMMENTS_PER_REVIEW {
        bail!("a review may contain at most {MAX_COMMENTS_PER_REVIEW} threads");
    }
    let now = now_iso();
    insert_thread(
        &mut *tx,
        review.id,
        ThreadRow {
            kind,
            scope: comment.scope,
            snapshot_label: comment.snapshot_label,
            subject_version: comment.subject_version,
            anchor_json: &anchor_json,
            body: &body,
            round_id: None,
        },
        &now,
    )
    .await?;
    let submitted = submit_in(
        &mut tx,
        review.id,
        new.created_by,
        review.revision,
        comment.subject_version.trim(),
    )
    .await?
    .ok_or_else(|| anyhow!("a quick-send must submit its comment"))?;
    tx.commit().await?;
    let review = get(db, review.id)
        .await?
        .ok_or_else(|| anyhow!("submitted review vanished"))?;
    Ok(Submission {
        review,
        round: Some(submitted.0),
        event: Some(submitted.1),
    })
}

/// Clear every pending word. The envelope row itself is deleted when (and only
/// when) it has never carried a submitted round. Returns whether the row was
/// deleted.
pub async fn discard(
    db: &Db,
    review_id: i64,
    creator: &str,
    expected_revision: i64,
) -> Result<bool> {
    let mut tx = crate::db::begin_immediate(db).await?;
    require_creator_review(&mut tx, review_id, creator, expected_revision).await?;
    sqlx::query("UPDATE reviews SET pending_note = '' WHERE id = ?")
        .bind(review_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM review_threads WHERE review_id = ? AND round_id IS NULL")
        .bind(review_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM review_replies
         WHERE review_id = ? AND author_role = 'reviewer' AND round_id IS NULL",
    )
    .bind(review_id)
    .execute(&mut *tx)
    .await?;
    let rounds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_rounds WHERE review_id = ?")
        .bind(review_id)
        .fetch_one(&mut *tx)
        .await?;
    if rounds == 0 {
        sqlx::query("DELETE FROM reviews WHERE id = ?")
            .bind(review_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(true);
    }
    let now = now_iso();
    bump_revision(&mut tx, review_id, expected_revision, &now).await?;
    tx.commit().await?;
    Ok(false)
}

// ---------------------------------------------------------------------------
// FIFO delivery outbox
// ---------------------------------------------------------------------------

/// Rounds due for delivery, strictly FIFO per review: a round is ready only
/// when no earlier round of the same review is still undelivered. A delivery
/// lease that expired without a verdict (its holder crashed mid-flight) puts
/// the round back on the ready list so a wedged `delivering` state can never
/// starve it — or every later round — forever.
pub async fn ready_rounds(db: &Db, limit: i64) -> Result<Vec<ReviewRound>> {
    let now = now_iso();
    Ok(sqlx::query_as::<_, ReviewRound>(
        "SELECT r.id, r.review_id, r.round_number, r.delivery_key, r.subject_version,
                r.message, r.delivery_state, r.delivery_error, r.attempts,
                r.next_attempt_at, r.lease_token, r.lease_expires_at, r.created_at, r.delivered_at
         FROM review_rounds r
         WHERE ((r.delivery_state IN ('queued', 'retrying') AND r.next_attempt_at <= ?)
                OR (r.delivery_state = 'delivering' AND r.lease_expires_at <= ?))
           AND NOT EXISTS (
               SELECT 1 FROM review_rounds prev
               WHERE prev.review_id = r.review_id
                 AND prev.round_number < r.round_number
                 AND prev.delivery_state != 'delivered'
           )
         ORDER BY r.created_at, r.id
         LIMIT ?",
    )
    .bind(&now)
    .bind(&now)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Claim one round for a short lease. The lease prevents two workers from
/// presenting the same round concurrently while allowing recovery when the
/// holder dies: an expired `delivering` lease can be stolen.
pub async fn claim_round_delivery(db: &Db, round_id: i64) -> Result<Option<RoundDeliveryLease>> {
    let now = now_iso();
    let lease_until = iso_in_seconds(ROUND_LEASE_SECS).unwrap_or_else(now_iso);
    let mut tx = crate::db::begin_immediate(db).await?;
    let token = sqlx::query_scalar::<_, String>(
        "UPDATE review_rounds
         SET delivery_state = 'delivering',
             lease_token = lower(hex(randomblob(16))),
             lease_expires_at = ?,
             next_attempt_at = ?
         WHERE id = ?
           AND (delivery_state IN ('queued', 'retrying')
                OR (delivery_state = 'delivering' AND lease_expires_at <= ?))
         RETURNING lease_token",
    )
    .bind(&lease_until)
    .bind(&lease_until)
    .bind(round_id)
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(token.map(|token| RoundDeliveryLease { token }))
}

/// Mark a claimed round delivered. Returns false when the lease is stale — a
/// newer owner already decided the round's fate.
pub async fn mark_round_delivered(db: &Db, round_id: i64, lease_token: &str) -> Result<bool> {
    let mut tx = crate::db::begin_immediate(db).await?;
    let delivered = mark_round_delivered_in(&mut tx, round_id, lease_token).await?;
    tx.commit().await?;
    Ok(delivered)
}

/// The same completion as [`mark_round_delivered`], inside the caller's
/// transaction — the ACP path enqueues into the conversation inbox and
/// completes the round atomically.
pub async fn mark_round_delivered_in(
    tx: &mut crate::db::DbTransaction<'_>,
    round_id: i64,
    lease_token: &str,
) -> Result<bool> {
    let updated = sqlx::query(
        "UPDATE review_rounds
         SET delivery_state = 'delivered', delivered_at = ?, attempts = attempts + 1,
             delivery_error = NULL, lease_token = NULL, lease_expires_at = NULL
         WHERE id = ? AND delivery_state = 'delivering' AND lease_token = ?",
    )
    .bind(now_iso())
    .bind(round_id)
    .bind(lease_token)
    .execute(&mut **tx)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Record a failed attempt: exponential backoff while attempts remain, then
/// `failed` with the surfaced error. Returns the new state, or `None` when
/// the lease is stale and a newer owner already decided.
pub async fn mark_round_retry(
    db: &Db,
    round_id: i64,
    lease_token: &str,
    error: &str,
) -> Result<Option<String>> {
    let mut tx = crate::db::begin_immediate(db).await?;
    let attempts = sqlx::query_scalar::<_, i64>(
        "SELECT attempts FROM review_rounds
         WHERE id = ? AND delivery_state = 'delivering' AND lease_token = ?",
    )
    .bind(round_id)
    .bind(lease_token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(attempts) = attempts.map(|attempts| attempts + 1) else {
        tx.commit().await?;
        return Ok(None);
    };
    let state = if attempts >= MAX_DELIVERY_ATTEMPTS {
        "failed"
    } else {
        "retrying"
    };
    let next = (state == "retrying")
        .then(|| iso_in_seconds(backoff_secs(attempts)))
        .flatten();
    sqlx::query(
        "UPDATE review_rounds
         SET delivery_state = ?, attempts = ?,
             next_attempt_at = COALESCE(?, next_attempt_at),
             delivery_error = ?, lease_token = NULL, lease_expires_at = NULL
         WHERE id = ? AND delivery_state = 'delivering' AND lease_token = ?",
    )
    .bind(state)
    .bind(attempts)
    .bind(next)
    .bind(error)
    .bind(round_id)
    .bind(lease_token)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(state.to_string()))
}

fn backoff_secs(attempts: i64) -> i64 {
    let shift = (attempts - 1).clamp(0, 8) as u32;
    (15i64).saturating_mul(1i64 << shift).min(3600)
}

/// Reset a `failed` round to `queued` for an immediate retry. The attempt
/// budget starts fresh: the failures that parked the round were already
/// surfaced, and the retry deserves the full backoff runway again.
pub async fn retry_round_delivery(db: &Db, round_id: i64) -> Result<()> {
    let mut tx = crate::db::begin_immediate(db).await?;
    let failed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM review_rounds
          WHERE id = ? AND delivery_state = 'failed')",
    )
    .bind(round_id)
    .fetch_one(&mut *tx)
    .await?;
    if !failed {
        bail!("failed review round delivery not found");
    }
    sqlx::query(
        "UPDATE review_rounds
         SET delivery_state = 'queued', attempts = 0, next_attempt_at = ?,
             delivery_error = NULL, lease_token = NULL, lease_expires_at = NULL
         WHERE id = ?",
    )
    .bind(now_iso())
    .bind(round_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Return an expired lease to the honest `queued` state without counting an
/// attempt: an offline branch waits, it does not burn its retry budget.
pub async fn release_expired_round_delivery(db: &Db, round_id: i64) -> Result<bool> {
    let now = now_iso();
    let mut tx = crate::db::begin_immediate(db).await?;
    let released = sqlx::query(
        "UPDATE review_rounds
         SET delivery_state = 'queued', next_attempt_at = ?,
             lease_token = NULL, lease_expires_at = NULL
         WHERE id = ? AND delivery_state = 'delivering' AND lease_expires_at <= ?",
    )
    .bind(&now)
    .bind(round_id)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(released.rows_affected() == 1)
}

// ---------------------------------------------------------------------------
// Round message rendering
// ---------------------------------------------------------------------------

/// This round's overall note as rendered in the round message.
pub struct NoteMessage<'a> {
    /// The note's frozen thread id — the agent replies to it by id.
    pub id: i64,
    pub body: &'a str,
}

/// The reviewer replies frozen in one round, grouped under the delivered
/// thread they answer.
pub struct ReplyMessageGroup {
    pub thread: ReviewThread,
    pub replies: Vec<ReviewReply>,
}

/// Everything [`render_round_message`] needs. The submit path builds it from
/// frozen rows; the submission tray builds the same shape from pending words
/// to preview the exact message a submit would deliver.
pub struct RoundMessageInput<'a> {
    pub round_number: i64,
    pub subject_kind: &'a str,
    pub subject_label: &'a str,
    pub subject_version: &'a str,
    pub note: Option<NoteMessage<'a>>,
    /// This round's new comments, in creation order.
    pub comments: Vec<ReviewThread>,
    pub reply_groups: Vec<ReplyMessageGroup>,
    /// Delivered threads resolved since the previous round.
    pub newly_resolved: Vec<i64>,
}

/// Render the one compact conversation message a round delivers: what was
/// reviewed, the note, numbered comments with one-line locations and ids,
/// follow-up replies grouped by thread, the newly-resolved summary, and the
/// standing instructions. Anchor context is deliberately not pasted — the
/// session reads it on demand.
pub fn render_round_message(input: &RoundMessageInput<'_>) -> String {
    let subject = if input.subject_kind == "changes" {
        format!("changes (branch head {})", input.subject_version)
    } else {
        format!(
            "document {} (rev {})",
            input.subject_label, input.subject_version
        )
    };
    let mut message = format!("Code review round {} on {subject}:", input.round_number);

    if let Some(note) = &input.note {
        message.push_str(&format!(
            "\n\nOverall note [id #{}]:\n{}",
            note.id, note.body
        ));
    }

    if !input.comments.is_empty() {
        message.push_str("\n\nComments:");
        for (index, thread) in input.comments.iter().enumerate() {
            message.push_str(&format!(
                "\n{}. {}",
                index + 1,
                comment_entry(thread, input.subject_version)
            ));
        }
    }

    if !input.reply_groups.is_empty() {
        message.push_str("\n\nFollow-up replies:");
        for group in &input.reply_groups {
            let resolved = if group.thread.resolved {
                " [resolved]"
            } else {
                ""
            };
            message.push_str(&format!(
                "\n- Thread #{} ({}{}):",
                group.thread.id,
                thread_location(&group.thread),
                resolved
            ));
            for reply in &group.replies {
                message.push_str(&format!("\n  {}", reply.body));
            }
        }
    }

    if !input.newly_resolved.is_empty() {
        let ids = input
            .newly_resolved
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        message.push_str(&format!(
            "\n\nResolved since last round (settled — do not respond): {ids}"
        ));
    }

    message.push_str("\n\nInstructions:\n");
    message.push_str("- Take action on any comment or reply that calls for a change.\n");
    message.push_str(
        "- Respond to every unresolved comment/note via `review_comment_reply` with its comment \
         id and what was done (or why it was left unchanged).\n",
    );
    message.push_str("- A thread marked resolved is settled — do not respond to it.\n");
    message
        .push_str("- Full anchor lines and surrounding context are available via `review_list`.\n");
    message.push_str("- Resolving threads is the reviewer's action, not yours.");
    message
}

/// One comment's header line: location, snapshot marker, id, revision, and —
/// where it can occur — the resolved mark.
fn comment_entry(thread: &ReviewThread, round_subject_version: &str) -> String {
    let mut entry = format!(
        "{}{} [id #{}, rev {}]",
        thread_location(thread),
        snapshot_marker(thread, round_subject_version),
        thread.id,
        thread.subject_version
    );
    if thread.resolved {
        entry.push_str(" [resolved]");
    }
    entry.push('\n');
    entry.push_str(&thread.body);
    entry
}

/// The `[commit 9f8e7d6]` marker, present only when the comment was anchored
/// against a snapshot narrower than the round's subject version.
fn snapshot_marker(thread: &ReviewThread, round_subject_version: &str) -> String {
    if !thread.snapshot_label.is_empty() && thread.subject_version != round_subject_version {
        format!(" [{}]", thread.snapshot_label)
    } else {
        String::new()
    }
}

/// A one-line location: just enough for the session to find the spot in its
/// own checkout. Never the pasted anchor context.
fn thread_location(thread: &ReviewThread) -> String {
    match thread.anchor() {
        Some(ReviewAnchor::Change(anchor)) => {
            let range = if anchor.start_line == anchor.end_line {
                anchor.start_line.to_string()
            } else {
                format!("{}-{}", anchor.start_line, anchor.end_line)
            };
            format!("{}:{} ({})", anchor.path_display, range, anchor.side)
        }
        Some(ReviewAnchor::Text(anchor)) => {
            format!(
                "\"{}\" (rev {})",
                compact_quote(&anchor.quote),
                thread.subject_version
            )
        }
        None => "overall note".to_string(),
    }
}

/// Collapse a quoted span into a short single-line excerpt.
fn compact_quote(quote: &str) -> String {
    let flattened = quote.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.chars().count() > 40 {
        let mut short: String = flattened.chars().take(37).collect();
        short.push_str("...");
        short
    } else {
        flattened
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    async fn db() -> Db {
        crate::db::connect_in_memory().await.unwrap()
    }

    /// A change-set review's subject identity is the branch itself — scopes
    /// are lenses, never separate conversations.
    fn new_review<'a>(branch_id: &'a str, created_by: &'a str) -> NewReview<'a> {
        NewReview {
            repo_root: "/repo",
            branch_id,
            session_id: "session-1",
            subject_kind: "changes",
            subject_id: branch_id,
            subject_key: "changes",
            subject_label: "All changes",
            created_by,
        }
    }

    fn document_review<'a>(branch_id: &'a str, created_by: &'a str) -> NewReview<'a> {
        NewReview {
            repo_root: "/repo",
            branch_id,
            session_id: "session-1",
            subject_kind: "artifact",
            subject_id: "7",
            subject_key: "design",
            subject_label: "Design",
            created_by,
        }
    }

    fn change_anchor(path: &str, start: u32, end: u32) -> ReviewAnchor {
        ChangeLineAnchor {
            path_bytes: path.to_string(),
            path_display: path.to_string(),
            side: "new".to_string(),
            start_line: start,
            end_line: end,
            hunk_header: "@@ -1,3 +1,3 @@".to_string(),
            context_before: vec!["before".to_string()],
            selected: (start..=end).map(|line| format!("line {line}")).collect(),
            context_after: vec!["after".to_string()],
        }
        .into()
    }

    fn text_anchor(quote: &str) -> ReviewAnchor {
        ArtifactTextAnchor {
            quote: quote.to_string(),
            prefix: "before".to_string(),
            suffix: "after".to_string(),
            block_index: Some(0),
        }
        .into()
    }

    fn change_thread<'a>(body: &'a str, anchor: &'a ReviewAnchor) -> NewThread<'a> {
        NewThread {
            kind: KIND_CHANGE,
            scope: "all",
            snapshot_label: "branch head abc1234",
            subject_version: "abc1234",
            anchor: Some(anchor),
            body,
        }
    }

    fn document_thread<'a>(body: &'a str, anchor: &'a ReviewAnchor) -> NewThread<'a> {
        NewThread {
            kind: KIND_DOCUMENT,
            scope: "doc",
            snapshot_label: "",
            subject_version: "3",
            anchor: Some(anchor),
            body,
        }
    }

    async fn envelope(db: &Db, branch_id: &str, created_by: &str) -> Review {
        get_or_create(db, &new_review(branch_id, created_by))
            .await
            .unwrap()
    }

    async fn add_change(db: &Db, review: &Review, body: &str) -> Review {
        let anchor = change_anchor("src/main.rs", 10, 12);
        add_comment(
            db,
            review.id,
            &review.created_by,
            review.revision,
            &change_thread(body, &anchor),
        )
        .await
        .unwrap()
    }

    async fn submit_round(db: &Db, review: &Review, subject_version: &str) -> Submission {
        submit(
            db,
            review.id,
            &review.created_by,
            review.revision,
            subject_version,
        )
        .await
        .unwrap()
    }

    fn thread_of<'a>(review: &'a ReviewThread, threads: &'a [ReviewThread]) -> &'a ReviewThread {
        threads.iter().find(|t| t.id == review.id).unwrap()
    }

    #[tokio::test]
    async fn one_envelope_per_creator_and_subject() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/reviews", "main")
            .await
            .unwrap();
        let first = envelope(&db, &branch.id, "alice").await;
        let again = envelope(&db, &branch.id, "alice").await;
        assert_eq!(first.id, again.id);
        assert_eq!(again.revision, 1);

        let peer = envelope(&db, &branch.id, "bob").await;
        assert_ne!(peer.id, first.id, "a peer gets their own envelope");

        // Words drafted under every scope — all changes, one commit, unstaged —
        // compose onto the branch's single envelope; the scope is recorded on
        // each thread, never on the subject identity.
        let mut review = first.clone();
        for scope in ["all", "commit:9f8e7d6", "unstaged"] {
            let anchor = change_anchor("src/main.rs", 1, 2);
            review = add_comment(
                &db,
                review.id,
                "alice",
                review.revision,
                &NewThread {
                    scope,
                    ..change_thread("scoped word", &anchor)
                },
            )
            .await
            .unwrap();
        }
        let scoped = threads(&db, first.id).await.unwrap();
        assert_eq!(scoped.len(), 3);
        assert_eq!(
            scoped.iter().map(|t| t.scope.as_str()).collect::<Vec<_>>(),
            ["all", "commit:9f8e7d6", "unstaged"]
        );
        assert_eq!(
            envelope(&db, &branch.id, "alice").await.id,
            first.id,
            "scopes never multiply envelopes"
        );

        // A genuinely different subject — another branch — is a new envelope.
        let other_branch = branch::upsert(&db, "/repo", "weaver/other", "main")
            .await
            .unwrap();
        let other = get_or_create(&db, &new_review(&other_branch.id, "alice"))
            .await
            .unwrap();
        assert_ne!(other.id, first.id);
        assert_eq!(other.subject_id, other_branch.id);

        let listed = list_for_subject(&db, "session-1", "changes", &branch.id)
            .await
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|review| !review.created_by.is_empty()));

        // Session-1's subject stays scoped: another session is a different subject.
        let other_session = get_or_create(
            &db,
            &NewReview {
                session_id: "session-2",
                ..new_review(&branch.id, "alice")
            },
        )
        .await
        .unwrap();
        assert_ne!(other_session.id, first.id);
    }

    #[tokio::test]
    async fn pending_note_is_editable_until_submitted_and_conflicts_are_guarded() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/notes", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;

        let updated = update_note(&db, review.id, "alice", review.revision, "  Please fix  ")
            .await
            .unwrap();
        assert_eq!(updated.pending_note, "Please fix");
        assert_eq!(updated.revision, review.revision + 1);

        // A stale revision is refused.
        let conflict = update_note(&db, review.id, "alice", review.revision, "again")
            .await
            .unwrap_err();
        assert!(conflict.downcast_ref::<DraftRevisionConflict>().is_some());
        // Another operator cannot touch the draft.
        let refused = update_note(&db, review.id, "bob", updated.revision, "nope")
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("creator"));

        // Oversized notes refuse; empty clears.
        let oversized = update_note(
            &db,
            review.id,
            "alice",
            updated.revision,
            &"x".repeat(MAX_NOTE_BYTES + 1),
        )
        .await
        .unwrap_err();
        assert!(oversized.to_string().contains("overall note exceeds"));
        let cleared = update_note(&db, review.id, "alice", updated.revision, "   ")
            .await
            .unwrap();
        assert_eq!(cleared.pending_note, "");
    }

    #[tokio::test]
    async fn submit_freezes_pending_words_into_round_one() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/submit", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        let review = add_change(&db, &review, "and this").await;
        let review = update_note(
            &db,
            review.id,
            "alice",
            review.revision,
            "Overall note here",
        )
        .await
        .unwrap();

        let revision_before = review.revision;
        let submission = submit_round(&db, &review, "abc1234").await;
        assert!(submission.event.is_some());
        let round = submission.round.clone().unwrap();
        assert_eq!(round.round_number, 1);
        assert_eq!(round.delivery_state, "queued");
        assert!(round.delivery_key.starts_with("review-round:"));
        assert_eq!(round.subject_version, "abc1234");
        assert_eq!(submission.review.revision, revision_before + 1);
        assert_eq!(submission.review.pending_note, "");

        let threads = threads(&db, review.id).await.unwrap();
        assert_eq!(threads.len(), 3);
        assert!(threads
            .iter()
            .all(|thread| thread.round_id == Some(round.id)));
        let note = threads
            .iter()
            .find(|thread| thread.kind == KIND_OVERALL)
            .unwrap();
        assert_eq!(note.body, "Overall note here");
        assert!(note.resolved_notified_round_id.is_none());

        let message = round.message;
        assert!(message.starts_with("Code review round 1 on changes (branch head abc1234):\n"));
        assert!(message.contains("Overall note [id #"));
        assert!(message.contains("1. src/main.rs:10-12 (new) [id #"));
        assert!(message.contains("2. src/main.rs:10-12 (new) [id #"));
        assert!(message.contains("\nchange this"));
        assert!(message.contains("\nand this"));
        assert!(
            !message.contains("line 10"),
            "anchor context must not be pasted"
        );
        assert!(message.contains("Instructions:"));

        // Submitting again with nothing pending is a harmless read.
        let fresh = get(&db, review.id).await.unwrap().unwrap();
        let resubmitted = submit_round(&db, &fresh, "abc1234").await;
        assert!(resubmitted.event.is_none());
        assert!(resubmitted.round.is_none());
        assert_eq!(resubmitted.review.revision, fresh.revision);
        assert_eq!(rounds(&db, review.id).await.unwrap().len(), 1);
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE branch_id = ? AND kind = 'review_submitted'",
        )
        .bind(&branch.id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(events, 1);
    }

    #[tokio::test]
    async fn note_only_review_submits_a_round() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/note-only", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = update_note(&db, review.id, "alice", review.revision, "Note only")
            .await
            .unwrap();
        let submission = submit_round(&db, &review, "abc1234").await;
        let round = submission.round.unwrap();
        assert_eq!(threads(&db, review.id).await.unwrap().len(), 1);
        assert!(round.message.contains("Note only"));
        assert!(!round.message.contains("Comments:"));
    }

    #[tokio::test]
    async fn follow_up_round_groups_replies_and_keeps_note_history_in_order() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/follow-up", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        let review = update_note(
            &db,
            review.id,
            "alice",
            review.revision,
            "First overall note",
        )
        .await
        .unwrap();
        let first = submit_round(&db, &review, "abc1234").await;
        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.kind == KIND_CHANGE)
            .unwrap();

        // The session answers: immediately visible, never frozen.
        let (thread, session_reply) =
            add_session_reply(&db, review.id, comment.id, "session-1", "Done, fixed.")
                .await
                .unwrap();
        assert!(!thread.resolved);
        assert_eq!(session_reply.round_id, None);
        assert_eq!(session_reply.author_role, ROLE_SESSION);

        // The reviewer follows up and writes a new note.
        let current = get(&db, review.id).await.unwrap().unwrap();
        let (_, reviewer_reply) = add_reviewer_reply(
            &db,
            review.id,
            comment.id,
            "alice",
            current.revision,
            "Good catch, let's also add a regression test for FIFO ordering.",
        )
        .await
        .unwrap();
        assert_eq!(reviewer_reply.round_id, None);
        let current = get(&db, review.id).await.unwrap().unwrap();
        let current = update_note(
            &db,
            current.id,
            "alice",
            current.revision,
            "Much cleaner now.",
        )
        .await
        .unwrap();
        let current = add_change(&db, &current, "one more thing").await;

        let second = submit_round(&db, &current, "def5678").await;
        let round2 = second.round.unwrap();
        assert_eq!(round2.round_number, 2);
        assert_ne!(
            round2.delivery_key,
            first.round.as_ref().unwrap().delivery_key
        );
        assert!(round2
            .message
            .starts_with("Code review round 2 on changes (branch head def5678):"));
        assert!(round2.message.contains("Follow-up replies:"));
        assert!(round2.message.contains(&format!(
            "- Thread #{} (src/main.rs:10-12 (new)):",
            comment.id
        )));
        assert!(round2
            .message
            .contains("  Good catch, let's also add a regression test for FIFO ordering."));
        assert!(round2.message.contains("Much cleaner now."));
        assert!(round2
            .message
            .contains("1. src/main.rs:10-12 (new) [branch head abc1234] [id #"));
        // The session's reply is not re-delivered to the session.
        assert!(!round2.message.contains("Done, fixed."));

        // Note history: two overall threads, one per round, in round order.
        let threads = threads(&db, review.id).await.unwrap();
        let notes: Vec<&ReviewThread> = threads
            .iter()
            .filter(|thread| thread.kind == KIND_OVERALL)
            .collect();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].round_id, first.round.as_ref().map(|r| r.id));
        assert_eq!(notes[1].round_id, Some(round2.id));

        // The reviewer's reply froze into round 2; the session's did not.
        let replies = replies(&db, review.id).await.unwrap();
        let frozen = replies
            .iter()
            .find(|reply| reply.author_role == ROLE_REVIEWER)
            .unwrap();
        assert_eq!(frozen.round_id, Some(round2.id));
        let session_reply = replies
            .iter()
            .find(|reply| reply.author_role == ROLE_SESSION)
            .unwrap();
        assert_eq!(session_reply.round_id, None);
    }

    #[tokio::test]
    async fn resolution_is_instantaneous_for_any_human_and_never_bumps_the_revision() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/resolve", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        let submitted = submit_round(&db, &review, "abc1234").await;
        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.kind == KIND_CHANGE)
            .unwrap();
        let revision_before = submitted.review.revision;

        // Any human — not just the creator — resolves, and the draft does not move.
        let resolved = set_resolved(&db, review.id, comment.id, true, "bob")
            .await
            .unwrap();
        assert!(resolved.resolved);
        assert_eq!(resolved.resolved_by.as_deref(), Some("bob"));
        let after = get(&db, review.id).await.unwrap().unwrap();
        assert_eq!(
            after.revision, revision_before,
            "resolution must not conflict with the reviewer's draft"
        );

        // Pending threads cannot be resolved.
        let review = add_change(&db, &after, "a pending word").await;
        let pending = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.round_id.is_none())
            .unwrap();
        let refused = set_resolved(&db, review.id, pending.id, true, "bob")
            .await
            .unwrap_err();
        assert!(refused
            .to_string()
            .contains("delivered review thread not found"));

        // The next round announces it once, then never again.
        let submission = submit_round(&db, &review, "abc1234").await;
        let round2 = submission.round.unwrap();
        assert!(round2.message.contains(&format!(
            "Resolved since last round (settled — do not respond): #{}",
            comment.id
        )));
        let all_threads = threads(&db, review.id).await.unwrap();
        let notified = thread_of(&comment, &all_threads);
        assert_eq!(notified.resolved_notified_round_id, Some(round2.id));

        let current = get(&db, review.id).await.unwrap().unwrap();
        let review = add_change(&db, &current, "another word").await;
        let round3 = submit_round(&db, &review, "abc1234").await.round.unwrap();
        assert!(!round3.message.contains("Resolved since last round"));

        // Reopening clears the announcement marker so a re-resolve re-announces.
        let reopened = set_resolved(&db, review.id, comment.id, false, "alice")
            .await
            .unwrap();
        assert!(!reopened.resolved);
        assert!(reopened.resolved_by.is_none());
        assert!(reopened.resolved_notified_round_id.is_none());
    }

    #[tokio::test]
    async fn any_reply_reopens_a_resolved_thread() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/reopen", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        submit_round(&db, &review, "abc1234").await;
        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.kind == KIND_CHANGE)
            .unwrap();
        set_resolved(&db, review.id, comment.id, true, "alice")
            .await
            .unwrap();

        // A session reply reopens.
        let (thread, _) = add_session_reply(&db, review.id, comment.id, "session-1", "why?")
            .await
            .unwrap();
        assert!(!thread.resolved, "a session reply reopens the thread");

        set_resolved(&db, review.id, comment.id, true, "alice")
            .await
            .unwrap();
        // A reviewer reply reopens too.
        let current = get(&db, review.id).await.unwrap().unwrap();
        let (thread, _) = add_reviewer_reply(
            &db,
            review.id,
            comment.id,
            "alice",
            current.revision,
            "actually, keep it",
        )
        .await
        .unwrap();
        assert!(!thread.resolved, "a reviewer reply reopens the thread");
    }

    #[tokio::test]
    async fn reviewer_replies_are_editable_while_pending_and_immutable_once_delivered() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/replies", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        submit_round(&db, &review, "abc1234").await;
        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.kind == KIND_CHANGE)
            .unwrap();

        let current = get(&db, review.id).await.unwrap().unwrap();
        let (_, reply) = add_reviewer_reply(
            &db,
            review.id,
            comment.id,
            "alice",
            current.revision,
            "first draft",
        )
        .await
        .unwrap();
        let current = get(&db, review.id).await.unwrap().unwrap();
        let edited = update_reply(
            &db,
            current.id,
            reply.id,
            "alice",
            current.revision,
            "edited",
        )
        .await
        .unwrap();
        delete_reply(&db, edited.id, reply.id, "alice", edited.revision)
            .await
            .unwrap();

        // A fresh reply rides the next submit and freezes.
        let current = get(&db, review.id).await.unwrap().unwrap();
        let (_, reply) = add_reviewer_reply(
            &db,
            review.id,
            comment.id,
            "alice",
            current.revision,
            "final words",
        )
        .await
        .unwrap();
        let current = get(&db, review.id).await.unwrap().unwrap();
        let submitted = submit_round(&db, &current, "abc1234").await;
        let round = submitted.round.unwrap();
        let frozen = replies(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == reply.id)
            .unwrap();
        assert_eq!(frozen.round_id, Some(round.id));
        let refused = update_reply(
            &db,
            review.id,
            reply.id,
            "alice",
            submitted.review.revision,
            "too late",
        )
        .await
        .unwrap_err();
        assert!(refused
            .to_string()
            .contains("pending reviewer reply not found"));
        let refused = delete_reply(&db, review.id, reply.id, "alice", submitted.review.revision)
            .await
            .unwrap_err();
        assert!(refused
            .to_string()
            .contains("pending reviewer reply not found"));
    }

    #[tokio::test]
    async fn session_replies_are_immediately_visible_immutable_and_unfenced() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/session-reply", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        let submitted = submit_round(&db, &review, "abc1234").await;
        let revision_before = submitted.review.revision;
        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.kind == KIND_CHANGE)
            .unwrap();

        // Only the reviewed session may answer as the session.
        let refused = add_session_reply(&db, review.id, comment.id, "session-2", "hi")
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("only the reviewed session"));

        let (_, reply) = add_session_reply(&db, review.id, comment.id, "session-1", "done")
            .await
            .unwrap();
        assert_eq!(reply.round_id, None);
        assert_eq!(reply.author_role, ROLE_SESSION);
        let after = get(&db, review.id).await.unwrap().unwrap();
        assert_eq!(
            after.revision, revision_before,
            "a session reply must not conflict with the reviewer's draft"
        );

        // The session cannot edit or delete its own words, and the reviewer
        // cannot touch them either.
        assert!(
            update_reply(&db, review.id, reply.id, "alice", after.revision, "edit")
                .await
                .is_err()
        );
        assert!(
            delete_reply(&db, review.id, reply.id, "alice", after.revision)
                .await
                .is_err()
        );
        assert!(update_reply(
            &db,
            review.id,
            reply.id,
            "session-1",
            after.revision,
            "edit"
        )
        .await
        .is_err());

        // A session cannot answer a pending thread.
        let review = add_change(&db, &after, "pending word").await;
        let pending = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.round_id.is_none())
            .unwrap();
        let refused = add_session_reply(&db, review.id, pending.id, "session-1", "hi")
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("once delivered"));
    }

    #[tokio::test]
    async fn pending_comments_can_be_edited_and_deleted_until_frozen() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/pending", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        let thread = threads(&db, review.id).await.unwrap()[0].clone();

        let reanchored = change_anchor("src/other.rs", 40, 41);
        let updated = update_comment(
            &db,
            review.id,
            thread.id,
            "alice",
            review.revision,
            &ThreadPatch {
                body: Some("edited body"),
                anchor: Some(&reanchored),
                subject_version: Some("def5678"),
                snapshot_label: None,
                scope: None,
            },
        )
        .await
        .unwrap();
        let edited = threads(&db, review.id).await.unwrap()[0].clone();
        assert_eq!(edited.body, "edited body");
        assert!(edited.anchor_json.contains("src/other.rs"));
        assert_eq!(edited.subject_version, "def5678");

        let deleted = delete_comment(&db, updated.id, thread.id, "alice", updated.revision)
            .await
            .unwrap();
        assert!(threads(&db, review.id).await.unwrap().is_empty());

        // Delivered comments are immutable.
        let review = add_change(&db, &deleted, "final").await;
        let submitted = submit_round(&db, &review, "abc1234").await;
        let frozen = threads(&db, review.id).await.unwrap()[0].clone();
        let refused = update_comment(
            &db,
            review.id,
            frozen.id,
            "alice",
            submitted.review.revision,
            &ThreadPatch {
                body: Some("nope"),
                anchor: None,
                subject_version: None,
                snapshot_label: None,
                scope: None,
            },
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("immutable history"));
        let refused = delete_comment(
            &db,
            review.id,
            frozen.id,
            "alice",
            submitted.review.revision,
        )
        .await
        .unwrap_err();
        assert!(refused
            .to_string()
            .contains("pending review comment not found"));
    }

    #[tokio::test]
    async fn draft_privacy_is_enforced_at_the_domain_layer() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/privacy", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "pending one").await;
        let review = update_note(&db, review.id, "alice", review.revision, "secret note")
            .await
            .unwrap();

        // Pre-round-1: the draft is the creator's alone. A peer human and
        // the reviewed session (viewer None) see nothing at all.
        let detail = get_detail(&db, review.id).await.unwrap().unwrap();
        assert_eq!(detail.threads.len(), 1);
        assert_eq!(detail.pending_note, "secret note");
        let creator_view = detail.for_viewer(Some("alice")).unwrap();
        assert_eq!(creator_view.pending_note, "secret note");
        assert_eq!(creator_view.threads.len(), 1);
        assert!(detail.for_viewer(Some("bob")).is_none());
        assert!(detail.for_viewer(None).is_none());
        assert!(get_visible(&db, review.id, Some("bob"))
            .await
            .unwrap()
            .is_none());
        assert!(get_visible(&db, review.id, None).await.unwrap().is_none());
        assert!(
            list_visible(&db, "session-1", "changes", &branch.id, Some("bob"))
                .await
                .unwrap()
                .is_empty()
        );

        // Round 1 lands, then a fresh pending draft: peers and the session
        // see the delivered history but none of the round-2 words.
        submit_round(&db, &review, "abc1234").await;
        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.kind == KIND_CHANGE)
            .unwrap();
        add_session_reply(&db, review.id, comment.id, "session-1", "done")
            .await
            .unwrap();
        let current = get(&db, review.id).await.unwrap().unwrap();
        add_reviewer_reply(
            &db,
            review.id,
            comment.id,
            "alice",
            current.revision,
            "hidden reply",
        )
        .await
        .unwrap();
        let current = get(&db, review.id).await.unwrap().unwrap();
        let current = add_change(&db, &current, "pending two").await;
        let current = update_note(&db, current.id, "alice", current.revision, "secret two")
            .await
            .unwrap();

        let peer = get_visible(&db, current.id, Some("bob"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(peer.pending_note, "");
        assert!(peer.threads.iter().all(|thread| thread.round_id.is_some()));
        // The round-1 comment and its overall note are history; the pending
        // round-2 comment is stripped.
        assert_eq!(peer.threads.len(), 2);
        assert_eq!(
            peer.replies.len(),
            1,
            "only the session's reply is visible to peers"
        );
        assert_eq!(peer.replies[0].author_role, ROLE_SESSION);
        assert_eq!(peer.rounds.len(), 1);

        let session = get_visible(&db, current.id, None).await.unwrap().unwrap();
        assert_eq!(session.pending_note, "");
        assert_eq!(session.replies.len(), 1);
        assert_eq!(session.threads.len(), 2);

        let creator = get_visible(&db, current.id, Some("alice"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(creator.pending_note, "secret two");
        assert_eq!(creator.threads.len(), 3);
        assert_eq!(creator.replies.len(), 2);

        let listed = list_visible(&db, "session-1", "changes", &branch.id, Some("bob"))
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, current.id);
        assert!(listed[0]
            .threads
            .iter()
            .all(|thread| thread.round_id.is_some()));
    }

    #[tokio::test]
    async fn update_comment_cannot_change_anchor_kind_or_blank_the_version() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/anchor-kind", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "change this").await;
        let thread = threads(&db, review.id).await.unwrap()[0].clone();

        // A text anchor cannot replace a change comment's anchor.
        let text = text_anchor("quoted text");
        let refused = update_comment(
            &db,
            review.id,
            thread.id,
            "alice",
            review.revision,
            &ThreadPatch {
                anchor: Some(&text),
                body: None,
                subject_version: None,
                snapshot_label: None,
                scope: None,
            },
        )
        .await
        .unwrap_err();
        assert!(refused
            .to_string()
            .contains("cannot replace a change comment"));

        // A blank subject version cannot be written.
        let refused = update_comment(
            &db,
            review.id,
            thread.id,
            "alice",
            review.revision,
            &ThreadPatch {
                body: Some("edited"),
                anchor: None,
                subject_version: Some("   "),
                snapshot_label: None,
                scope: None,
            },
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("non-empty subject version"));

        // A matching-kind re-anchor with a real version still works.
        let reanchored = change_anchor("src/other.rs", 40, 41);
        let updated = update_comment(
            &db,
            review.id,
            thread.id,
            "alice",
            review.revision,
            &ThreadPatch {
                body: Some("edited body"),
                anchor: Some(&reanchored),
                subject_version: Some("def5678"),
                snapshot_label: None,
                scope: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(updated.revision, review.revision + 1);
        let edited = threads(&db, review.id).await.unwrap()[0].clone();
        assert_eq!(edited.body, "edited body");
        assert_eq!(edited.subject_version, "def5678");
        assert!(edited.anchor_json.contains("src/other.rs"));
    }

    #[tokio::test]
    async fn the_thread_ceiling_applies_to_quick_sends_and_notes() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/ceiling", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        for index in 0..MAX_COMMENTS_PER_REVIEW {
            sqlx::query(
                "INSERT INTO review_threads
                    (review_id, kind, scope, snapshot_label, subject_version, anchor_json, body)
                 VALUES (?, 'change', 'all', 'branch head abc1234', 'abc1234', '{}', ?)",
            )
            .bind(review.id)
            .bind(format!("comment {index}"))
            .execute(&db)
            .await
            .unwrap();
        }

        // A full-but-legal batch still submits (no note to add as thread 201).
        let submitted = submit_round(&db, &review, "abc1234").await;
        assert_eq!(submitted.review.revision, review.revision + 1);
        assert_eq!(
            threads(&db, review.id).await.unwrap().len() as i64,
            MAX_COMMENTS_PER_REVIEW
        );

        // The quick-send path refuses at the ceiling.
        let anchor = change_anchor("src/main.rs", 1, 2);
        let refused = send_comment(
            &db,
            &new_review(&branch.id, "alice"),
            &change_thread("quick send", &anchor),
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("at most 200 threads"));

        // A note-carrying submit refuses too: the overall note would be
        // thread 201.
        let review = update_note(
            &db,
            submitted.review.id,
            "alice",
            submitted.review.revision,
            "note",
        )
        .await
        .unwrap();
        let refused = submit(&db, review.id, "alice", review.revision, "abc1234")
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("at most 200 threads"));
    }

    #[tokio::test]
    async fn oversized_words_are_refused() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/bounds", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;

        let oversized_body = "b".repeat(MAX_BODY_BYTES + 1);
        let anchor = change_anchor("src/main.rs", 1, 2);
        let error = add_comment(
            &db,
            review.id,
            "alice",
            review.revision,
            &change_thread(&oversized_body, &anchor),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("comment body exceeds"));

        let oversized_reply = "r".repeat(MAX_REPLY_BYTES + 1);
        let review = add_change(&db, &review, "fine").await;
        let submitted = submit_round(&db, &review, "abc1234").await;
        let comment = threads(&db, review.id).await.unwrap()[0].clone();
        let error = add_session_reply(&db, review.id, comment.id, "session-1", &oversized_reply)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("reply body exceeds"));

        let good_anchor = change_anchor("src/main.rs", 1, 2);
        let bad_side = ChangeLineAnchor {
            side: "middle".to_string(),
            ..match &good_anchor {
                ReviewAnchor::Change(anchor) => anchor.clone(),
                _ => unreachable!(),
            }
        };
        let error = add_comment(
            &db,
            submitted.review.id,
            "alice",
            submitted.review.revision,
            &NewThread {
                anchor: Some(&ReviewAnchor::Change(bad_side)),
                ..change_thread("body", &good_anchor)
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("side must be old or new"));
    }

    #[tokio::test]
    async fn comment_count_is_bounded() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/count", "main")
            .await
            .unwrap();
        let mut review = envelope(&db, &branch.id, "alice").await;
        for index in 0..MAX_COMMENTS_PER_REVIEW {
            let anchor = change_anchor("src/main.rs", 1, 2);
            review = add_comment(
                &db,
                review.id,
                "alice",
                review.revision,
                &change_thread(&format!("comment {index}"), &anchor),
            )
            .await
            .unwrap();
        }
        let anchor = change_anchor("src/main.rs", 1, 2);
        let refused = add_comment(
            &db,
            review.id,
            "alice",
            review.revision,
            &change_thread("one too many", &anchor),
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("at most 200 threads"));
    }

    #[tokio::test]
    async fn send_comment_submits_a_round_unless_words_are_pending() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/send", "main")
            .await
            .unwrap();
        let anchor = text_anchor("Anchor text");

        // Quick-send with no review in progress: one envelope, one frozen
        // comment, one submitted round, one event.
        let sent = send_comment(
            &db,
            &document_review(&branch.id, "alice"),
            &document_thread("Name it.", &anchor),
        )
        .await
        .unwrap();
        assert!(sent.event.is_some());
        let round = sent.round.clone().unwrap();
        assert_eq!(round.round_number, 1);
        assert!(round
            .message
            .contains("Code review round 1 on document Design (rev 3):"));
        assert!(round.message.contains("\"Anchor text\" (rev 3)"));
        assert!(round.message.contains("Name it."));
        let sent_threads = threads(&db, sent.review.id).await.unwrap();
        assert_eq!(sent_threads.len(), 1);
        assert_eq!(sent_threads[0].round_id, Some(round.id));

        // Pending words of every kind refuse the send-at-once path.
        let review = get(&db, sent.review.id).await.unwrap().unwrap();
        let review = update_note(&db, review.id, "alice", review.revision, "pending note")
            .await
            .unwrap();
        let refused = send_comment(
            &db,
            &document_review(&branch.id, "alice"),
            &document_thread("And this.", &anchor),
        )
        .await
        .unwrap_err();
        assert!(refused.downcast_ref::<ReviewInProgress>().is_some());
        let review = update_note(&db, review.id, "alice", review.revision, "")
            .await
            .unwrap();

        let review = add_change(&db, &review, "a pending comment").await;
        let refused = send_comment(
            &db,
            &document_review(&branch.id, "alice"),
            &document_thread("And this.", &anchor),
        )
        .await
        .unwrap_err();
        assert!(refused.downcast_ref::<ReviewInProgress>().is_some());

        let comment = threads(&db, review.id)
            .await
            .unwrap()
            .into_iter()
            .find(|thread| thread.round_id.is_some())
            .unwrap();
        let (_, pending_reply) = add_reviewer_reply(
            &db,
            review.id,
            comment.id,
            "alice",
            review.revision,
            "a pending reply",
        )
        .await
        .unwrap();
        assert_eq!(pending_reply.round_id, None);
        let refused = send_comment(
            &db,
            &document_review(&branch.id, "alice"),
            &document_thread("And this.", &anchor),
        )
        .await
        .unwrap_err();
        assert!(refused.downcast_ref::<ReviewInProgress>().is_some());

        // Clearing the pending words lets the quick-send join the envelope.
        let review = get(&db, review.id).await.unwrap().unwrap();
        let review = discard_pending(&db, &review).await;
        let sent = send_comment(
            &db,
            &document_review(&branch.id, "alice"),
            &document_thread("Joins the open review.", &anchor),
        )
        .await
        .unwrap();
        assert_eq!(sent.review.id, review.id);
        assert_eq!(sent.round.unwrap().round_number, 2);
    }

    async fn discard_pending(db: &Db, review: &Review) -> Review {
        let deleted = discard(db, review.id, &review.created_by, review.revision)
            .await
            .unwrap();
        assert!(!deleted, "an envelope with a submitted round survives");
        get(db, review.id).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn discard_clears_pending_words_and_deletes_roundless_envelopes() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/discard", "main")
            .await
            .unwrap();

        // A never-submitted envelope is removed outright.
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "pending word").await;
        let review = update_note(&db, review.id, "alice", review.revision, "note")
            .await
            .unwrap();
        let deleted = discard(&db, review.id, "alice", review.revision)
            .await
            .unwrap();
        assert!(deleted);
        assert!(get(&db, review.id).await.unwrap().is_none());
        assert!(threads(&db, review.id).await.unwrap().is_empty());

        // An envelope with history keeps its delivered record; only pending
        // words are cleared.
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "kept").await;
        let submitted = submit_round(&db, &review, "abc1234").await;
        let delivered = threads(&db, review.id).await.unwrap()[0].clone();
        let review = add_change(&db, &submitted.review, "pending word").await;
        let review = update_note(&db, review.id, "alice", review.revision, "note")
            .await
            .unwrap();
        let (_, _) = add_reviewer_reply(
            &db,
            review.id,
            delivered.id,
            "alice",
            review.revision,
            "pending reply",
        )
        .await
        .unwrap();
        let review = get(&db, review.id).await.unwrap().unwrap();
        let revision_before = review.revision;
        let kept = discard(&db, review.id, "alice", review.revision)
            .await
            .unwrap();
        assert!(!kept);
        let review = get(&db, review.id).await.unwrap().unwrap();
        assert_eq!(review.revision, revision_before + 1);
        assert_eq!(review.pending_note, "");
        let threads = threads(&db, review.id).await.unwrap();
        assert!(threads.iter().all(|thread| thread.round_id.is_some()));
        assert_eq!(threads.len(), 1, "the delivered comment is history");
        assert!(replies(&db, review.id).await.unwrap().is_empty());

        // A stale revision guard applies to discard too.
        let conflict = discard(&db, review.id, "alice", revision_before)
            .await
            .unwrap_err();
        assert!(conflict.downcast_ref::<DraftRevisionConflict>().is_some());
    }

    #[tokio::test]
    async fn round_outbox_is_strictly_fifo_per_review() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/fifo", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "round one").await;
        let first = submit_round(&db, &review, "abc1234").await;
        let review = add_change(&db, &first.review, "round two").await;
        let second = submit_round(&db, &review, "abc1234").await;
        let round1 = first.round.unwrap();
        let round2 = second.round.unwrap();

        let ready = ready_rounds(&db, 10).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, round1.id, "round 2 waits behind round 1");

        // Every non-delivered earlier state blocks round 2.
        for state in ["delivering", "retrying", "failed"] {
            sqlx::query("UPDATE review_rounds SET delivery_state = ? WHERE id = ?")
                .bind(state)
                .bind(round1.id)
                .execute(&db)
                .await
                .unwrap();
            let ready = ready_rounds(&db, 10).await.unwrap();
            assert!(
                ready.iter().all(|round| round.id != round2.id),
                "{state} round 1 must block round 2"
            );
        }

        sqlx::query(
            "UPDATE review_rounds SET delivery_state = 'queued', next_attempt_at = ? WHERE id = ?",
        )
        .bind("1970-01-01T00:00:00.000Z")
        .bind(round1.id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE review_rounds SET next_attempt_at = '1970-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(round2.id)
        .execute(&db)
        .await
        .unwrap();

        // Both rounds are due, but FIFO admits only round 1.
        let ready = ready_rounds(&db, 10).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, round1.id);

        let lease = claim_round_delivery(&db, round1.id).await.unwrap().unwrap();
        assert!(mark_round_delivered(&db, round1.id, &lease.token)
            .await
            .unwrap());
        let ready = ready_rounds(&db, 10).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, round2.id);

        // Other reviews' rounds are independent of this review's queue.
        let peer = envelope(&db, &branch.id, "bob").await;
        let peer = add_change(&db, &peer, "peer word").await;
        let peer_round = submit_round(&db, &peer, "abc1234").await.round.unwrap();
        let ready = ready_rounds(&db, 10).await.unwrap();
        assert_eq!(ready.len(), 2);
        assert!(ready.iter().any(|round| round.id == peer_round.id));
    }

    #[tokio::test]
    async fn an_expired_delivering_lease_returns_to_the_ready_queue() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/lease-expiry", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "round one").await;
        let first = submit_round(&db, &review, "abc1234").await;
        let review = add_change(&db, &first.review, "round two").await;
        let second = submit_round(&db, &review, "abc1234").await;
        let round1 = first.round.unwrap();
        let round2 = second.round.unwrap();

        // A live lease is not ready: only its holder may finish the round.
        claim_round_delivery(&db, round1.id).await.unwrap().unwrap();
        let ready = ready_rounds(&db, 10).await.unwrap();
        assert!(
            ready.is_empty(),
            "a live delivering lease blocks itself and every later round"
        );

        // The holder crashes: the expired lease puts round 1 back on the ready
        // list — never round 2 out of order — and a new worker steals it.
        sqlx::query(
            "UPDATE review_rounds SET lease_expires_at = '1970-01-01T00:00:00.000Z'
             WHERE id = ?",
        )
        .bind(round1.id)
        .execute(&db)
        .await
        .unwrap();
        let ready = ready_rounds(&db, 10).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, round1.id);
        let reclaimed = claim_round_delivery(&db, round1.id).await.unwrap().unwrap();
        assert!(mark_round_delivered(&db, round1.id, &reclaimed.token)
            .await
            .unwrap());
        let ready = ready_rounds(&db, 10).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, round2.id);
    }

    #[tokio::test]
    async fn round_delivery_lease_is_single_owner_and_recoverable() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/lease", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "deliver me").await;
        let round = submit_round(&db, &review, "abc1234").await.round.unwrap();

        let first = claim_round_delivery(&db, round.id).await.unwrap().unwrap();
        assert!(
            claim_round_delivery(&db, round.id).await.unwrap().is_none(),
            "a live lease cannot be stolen"
        );
        // A stale token cannot complete or retry the round.
        assert!(!mark_round_delivered(&db, round.id, "not-the-token")
            .await
            .unwrap());
        assert_eq!(
            mark_round_retry(&db, round.id, "not-the-token", "boom")
                .await
                .unwrap(),
            None
        );
        // The lease has not expired, so nothing is released and no attempt burns.
        assert!(!release_expired_round_delivery(&db, round.id).await.unwrap());
        let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM review_rounds WHERE id = ?")
            .bind(round.id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(attempts, 0);

        // After the lease expires it can be recovered.
        sqlx::query(
            "UPDATE review_rounds SET lease_expires_at = '1970-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(round.id)
        .execute(&db)
        .await
        .unwrap();
        let second = claim_round_delivery(&db, round.id).await.unwrap().unwrap();
        assert_ne!(second.token, first.token);
        // The stale owner is fenced from regressing the new owner's state.
        assert_eq!(
            mark_round_retry(&db, round.id, &first.token, "stale worker")
                .await
                .unwrap(),
            None
        );
        assert!(mark_round_delivered(&db, round.id, &second.token)
            .await
            .unwrap());
        assert!(!mark_round_delivered(&db, round.id, &first.token)
            .await
            .unwrap());
        let state = get_round(&db, round.id).await.unwrap().unwrap();
        assert_eq!(state.delivery_state, "delivered");
        assert_eq!(state.attempts, 1);
        assert!(state.delivered_at.is_some());

        // An expired ownerless lease returns to queued without an attempt.
        let current = get(&db, review.id).await.unwrap().unwrap();
        let review = add_change(&db, &current, "one more").await;
        let round = submit_round(&db, &review, "abc1234").await.round.unwrap();
        claim_round_delivery(&db, round.id).await.unwrap().unwrap();
        assert!(!release_expired_round_delivery(&db, round.id).await.unwrap());
        sqlx::query(
            "UPDATE review_rounds SET lease_expires_at = '1970-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(round.id)
        .execute(&db)
        .await
        .unwrap();
        assert!(release_expired_round_delivery(&db, round.id).await.unwrap());
        let (state, attempts, lease): (String, i64, Option<String>) = sqlx::query_as(
            "SELECT delivery_state, attempts, lease_token FROM review_rounds WHERE id = ?",
        )
        .bind(round.id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!((state.as_str(), attempts, lease), ("queued", 0, None));
    }

    #[tokio::test]
    async fn round_retry_backs_off_exponentially_then_fails_and_resets() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/retry", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "deliver me").await;
        let round = submit_round(&db, &review, "abc1234").await.round.unwrap();

        // Manual retry only applies to failed rounds.
        let refused = retry_round_delivery(&db, round.id).await.unwrap_err();
        assert!(refused.to_string().contains("failed review round delivery"));

        let mut previous: Option<String> = None;
        for attempt in 1..=MAX_DELIVERY_ATTEMPTS {
            let lease = claim_round_delivery(&db, round.id).await.unwrap().unwrap();
            let expected = if attempt >= MAX_DELIVERY_ATTEMPTS {
                "failed"
            } else {
                "retrying"
            };
            let state =
                mark_round_retry(&db, round.id, &lease.token, &format!("failure {attempt}"))
                    .await
                    .unwrap();
            assert_eq!(state.as_deref(), Some(expected));
            if let Some(previous) = &previous {
                assert!(mark_round_retry(&db, round.id, previous, "stale")
                    .await
                    .unwrap()
                    .is_none());
            }
            previous = Some(lease.token);
            if expected == "retrying" {
                let round = get_round(&db, round.id).await.unwrap().unwrap();
                assert_eq!(round.attempts, attempt);
                assert_eq!(
                    round.delivery_error.as_deref(),
                    Some(format!("failure {attempt}").as_str())
                );
                // The next attempt is backoff-dated, not immediate.
                assert!(round.next_attempt_at > now_iso());
                // Not ready until the backoff passes.
                assert!(ready_rounds(&db, 10).await.unwrap().is_empty());
            }
        }
        let failed = get_round(&db, round.id).await.unwrap().unwrap();
        assert_eq!(failed.delivery_state, "failed");
        assert_eq!(failed.attempts, MAX_DELIVERY_ATTEMPTS);
        assert!(ready_rounds(&db, 10).await.unwrap().is_empty());

        retry_round_delivery(&db, round.id).await.unwrap();
        let queued = get_round(&db, round.id).await.unwrap().unwrap();
        assert_eq!(queued.delivery_state, "queued");
        assert!(queued.delivery_error.is_none());
        assert_eq!(
            queued.attempts, 0,
            "a manual retry starts a fresh backoff budget"
        );
        assert!(ready_rounds(&db, 10).await.unwrap().len() == 1);
        let refused = retry_round_delivery(&db, round.id).await.unwrap_err();
        assert!(refused.to_string().contains("failed review round delivery"));
    }

    #[tokio::test]
    async fn submit_requires_a_subject_version_and_conflicts_on_stale_revisions() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/version", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "word").await;
        let refused = submit(&db, review.id, "alice", review.revision, "  ")
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("subject version is required"));
        let refused = submit(&db, review.id, "alice", review.revision - 1, "abc1234")
            .await
            .unwrap_err();
        assert!(refused.downcast_ref::<DraftRevisionConflict>().is_some());
        let refused = submit(&db, review.id, "bob", review.revision, "abc1234")
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("creator"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_submits_freeze_exactly_one_round() {
        let db = db().await;
        let branch = branch::upsert(&db, "/repo", "weaver/concurrent", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "submit once").await;
        let barrier = Arc::new(Barrier::new(3));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let task_db = db.clone();
            let task_barrier = barrier.clone();
            let review_id = review.id;
            let expected = review.revision;
            tasks.push(tokio::spawn(async move {
                task_barrier.wait().await;
                submit(&task_db, review_id, "alice", expected, "abc1234").await
            }));
        }
        barrier.wait().await;
        let outcomes = [
            tasks.remove(0).await.unwrap(),
            tasks.remove(0).await.unwrap(),
        ];
        let frozen = outcomes.iter().filter(|result| result.is_ok()).count();
        assert_eq!(
            frozen, 1,
            "exactly one concurrent submit may freeze a batch"
        );
        for result in &outcomes {
            match result {
                Ok(submission) => assert!(submission.event.is_some()),
                Err(error) => assert!(
                    error.downcast_ref::<DraftRevisionConflict>().is_some(),
                    "the loser must see a revision conflict, not {error}"
                ),
            }
        }
        let rounds = rounds(&db, review.id).await.unwrap();
        assert_eq!(rounds.len(), 1);
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE kind = 'review_submitted'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(events, 1);
    }

    #[test]
    fn render_round_message_matches_the_compact_format() {
        let change = ReviewThread {
            id: 15,
            review_id: 1,
            round_id: Some(9),
            kind: KIND_CHANGE.to_string(),
            scope: "commit:9f8e7d6".to_string(),
            snapshot_label: "commit 9f8e7d6".to_string(),
            subject_version: "9f8e7d6".to_string(),
            anchor_json: serde_json::to_string(&ChangeLineAnchor {
                path_bytes: "crates/loom-ctx/src/changes.rs".to_string(),
                path_display: "crates/loom-ctx/src/changes.rs".to_string(),
                side: "new".to_string(),
                start_line: 142,
                end_line: 148,
                hunk_header: String::new(),
                context_before: vec!["hidden".to_string()],
                selected: vec!["hidden".to_string()],
                context_after: vec!["hidden".to_string()],
            })
            .unwrap(),
            body: "Handle root commits without a parent cleanly here.".to_string(),
            resolved: false,
            resolved_by: None,
            resolved_at: None,
            resolved_notified_round_id: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let parent = ReviewThread {
            id: 11,
            review_id: 1,
            round_id: Some(8),
            kind: KIND_CHANGE.to_string(),
            scope: "all".to_string(),
            snapshot_label: "abc1234".to_string(),
            subject_version: "abc1234".to_string(),
            anchor_json: serde_json::to_string(&ChangeLineAnchor {
                path_bytes: "crates/weaver-core/src/review.rs".to_string(),
                path_display: "crates/weaver-core/src/review.rs".to_string(),
                side: "new".to_string(),
                start_line: 88,
                end_line: 88,
                hunk_header: String::new(),
                context_before: vec![],
                selected: vec![],
                context_after: vec![],
            })
            .unwrap(),
            body: "older".to_string(),
            resolved: false,
            resolved_by: None,
            resolved_at: None,
            resolved_notified_round_id: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let reply = ReviewReply {
            id: 3,
            thread_id: 11,
            review_id: 1,
            round_id: Some(9),
            author_role: ROLE_REVIEWER.to_string(),
            author: "alice".to_string(),
            body: "Good catch, let's also add a regression test for FIFO ordering.".to_string(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let input = RoundMessageInput {
            round_number: 2,
            subject_kind: "changes",
            subject_label: "All changes",
            subject_version: "abc1234",
            note: Some(NoteMessage {
                id: 14,
                body: "Looks much cleaner overall; two small follow-ups below.",
            }),
            comments: vec![change],
            reply_groups: vec![ReplyMessageGroup {
                thread: parent,
                replies: vec![reply],
            }],
            newly_resolved: vec![9, 10],
        };
        let message = render_round_message(&input);
        assert_eq!(
            message,
            "Code review round 2 on changes (branch head abc1234):\n\
             \n\
             Overall note [id #14]:\n\
             Looks much cleaner overall; two small follow-ups below.\n\
             \n\
             Comments:\n\
             1. crates/loom-ctx/src/changes.rs:142-148 (new) [commit 9f8e7d6] [id #15, rev 9f8e7d6]\n\
             Handle root commits without a parent cleanly here.\n\
             \n\
             Follow-up replies:\n\
             - Thread #11 (crates/weaver-core/src/review.rs:88 (new)):\n\
             \x20 Good catch, let's also add a regression test for FIFO ordering.\n\
             \n\
             Resolved since last round (settled — do not respond): #9, #10\n\
             \n\
             Instructions:\n\
             - Take action on any comment or reply that calls for a change.\n\
             - Respond to every unresolved comment/note via `review_comment_reply` with its comment id and what was done (or why it was left unchanged).\n\
             - A thread marked resolved is settled — do not respond to it.\n\
             - Full anchor lines and surrounding context are available via `review_list`.\n\
             - Resolving threads is the reviewer's action, not yours."
        );
    }

    #[test]
    fn compact_quote_flattens_and_truncates() {
        assert_eq!(compact_quote("Anchor text"), "Anchor text");
        assert_eq!(compact_quote("  multi\nline  quote  "), "multi line quote");
        let long = compact_quote(&"word ".repeat(30));
        assert_eq!(long.chars().count(), 40);
        assert!(long.ends_with("..."));
    }

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        assert_eq!(backoff_secs(1), 15);
        assert_eq!(backoff_secs(2), 30);
        assert_eq!(backoff_secs(3), 60);
        assert_eq!(backoff_secs(4), 120);
        assert_eq!(backoff_secs(500), 3600);
    }

    #[tokio::test]
    async fn a_sent_comment_round_keeps_working_after_the_migration_shape() {
        // End-to-end sanity over the new schema: envelope -> comment -> round
        // -> outbox -> delivered, with the legacy tables gone.
        let db = db().await;
        let legacy: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table'
             AND name IN ('review_comments', 'review_delivery_outbox')",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(legacy.is_empty());
        let branch = branch::upsert(&db, "/repo", "weaver/e2e", "main")
            .await
            .unwrap();
        let review = envelope(&db, &branch.id, "alice").await;
        let review = add_change(&db, &review, "word").await;
        let round = submit_round(&db, &review, "abc1234").await.round.unwrap();
        let lease = claim_round_delivery(&db, round.id).await.unwrap().unwrap();
        assert!(mark_round_delivered(&db, round.id, &lease.token)
            .await
            .unwrap());
        let round = get_round(&db, round.id).await.unwrap().unwrap();
        assert_eq!(round.delivery_state, "delivered");
        assert!(ready_rounds(&db, 10).await.unwrap().is_empty());
    }
}
