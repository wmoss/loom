//! `reviews.*` handlers: the review envelope's HTTP surface.
//!
//! Two invariants live here rather than in the core domain because they are
//! projection concerns:
//!
//! * **Draft privacy** — pending words are their author's alone. Every read
//!   passes through `weaver_core::review::get_visible`/`list_visible` with the
//!   caller as viewer: a human operator sees their own drafts, a peer or the
//!   reviewed session sees only submitted history, and a never-submitted draft
//!   is invisible outright.
//! * **Anchor trust** — positions, line numbers, and text from the client are
//!   never stored. Change anchors are re-derived by
//!   `loom_ctx::changes::validate_and_derive_anchor` against the exact
//!   snapshot the scope names; document anchors are verified against the
//!   exact `artifact_versions` row they name.
//!
//! The subject identity of a change-set review is the branch — scope-agnostic,
//! so words drafted under `all`, `commit:<sha>`, and `unstaged` all compose
//! onto one envelope per reviewer.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use weaver_api::operations::reviews;
use weaver_api::{
    ArtifactTextAnchorDto, ChangeAnchorDto, ChangeAnchorInputDto, ChangePathDto, ChangeSideDto,
    CommentAnchorInputDto, ReviewAnchorDto, ReviewAuthorRoleDto, ReviewDto, ReviewReplyDto,
    ReviewRoundDto, ReviewSubjectDto, ReviewSubjectKindDto, ReviewThreadDto, ReviewThreadKindDto,
};
use weaver_core::artifact::{self, Artifact};
use weaver_core::review::{self, ChangeLineAnchor, ReviewAnchor, ReviewThread};
use weaver_core::spawn_boxed;

use crate::auth::{Grant, Principal};
use crate::events;
use crate::session::Session;
use weaver_core::branch::Branch;

use super::operations::{register, Bound, OperationContext};
use super::{require_session, ApiResult, AppError, AppState};

// ---------------------------------------------------------------------------
// Viewer identity and subject resolution
// ---------------------------------------------------------------------------

/// Which reviews' pending words the caller may see: a human sees their own, a
/// session credential (the reviewed session) sees no one's. A session never
/// inherits its operator owner's draft merely because the username is the
/// same.
fn principal_viewer(principal: &Principal) -> Option<String> {
    if principal.is_human() {
        Some(principal.username.clone())
    } else {
        None
    }
}

/// The resolved identity of a review subject.
struct ResolvedSubject {
    kind: &'static str,
    id: String,
    key: String,
    label: String,
}

async fn resolve_subject(
    st: &AppState,
    _session: &Session,
    branch: &Branch,
    subject_kind: ReviewSubjectKindDto,
    subject_key: &str,
) -> ApiResult<ResolvedSubject> {
    match subject_kind {
        ReviewSubjectKindDto::Artifact => {
            let artifact = artifact::get(&st.db, &branch.repo_root, &branch.id, subject_key)
                .await?
                .ok_or_else(|| AppError::not_found("artifact"))?;
            Ok(ResolvedSubject {
                kind: "artifact",
                id: artifact.id.to_string(),
                key: artifact.name.clone(),
                label: artifact.name,
            })
        }
        ReviewSubjectKindDto::Changes => {
            if subject_key != "changes" {
                return Err(AppError::bad_request(
                    "changes review subject_key must be 'changes'",
                ));
            }
            // The subject identity is the branch — never a scope — so every
            // scope lens shares this one envelope per reviewer.
            Ok(ResolvedSubject {
                kind: "changes",
                id: branch.id.clone(),
                key: "changes".to_string(),
                label: "Changes".to_string(),
            })
        }
    }
}

/// Everything a DTO projection needs about the reviewed subject: its current
/// version, and — for change-set subjects — the worktree and base that change
/// anchors are judged against.
struct SubjectView {
    current_version: Option<String>,
    worktree: Option<(std::path::PathBuf, String)>,
}

/// Resolve a review subject for a read. The changes case is deliberately
/// cheap and durable rather than exhaustive:
///
/// * The subject version is the branch head — one `git rev-parse` — because
///   that is the only thing the projection does with a full All-changes
///   snapshot, and [`review_dto`] runs on every read of every review.
/// * A session row that no longer resolves, a session that moved off the
///   reviewed branch, or a worktree that has left the disk (an archived
///   session's checkout is removed) degrades to a history-only view instead
///   of erroring: the delivered rounds and threads stay readable, change
///   anchors read as stale (there is nothing left to judge them against),
///   and a submit is refused downstream on the missing version.
async fn subject_view(st: &AppState, item: &review::Review) -> ApiResult<SubjectView> {
    match item.subject_kind.as_str() {
        "changes" => {
            let (session, branch) = match require_session(&st.db, &item.session_id).await {
                Ok(pair) => pair,
                Err(error) if error.is_not_found() => {
                    return Ok(SubjectView {
                        current_version: None,
                        worktree: None,
                    });
                }
                Err(error) => return Err(error),
            };
            if branch.id != item.branch_id || item.subject_id != branch.id {
                tracing::debug!(review = item.id, "review session moved off its branch");
                return Ok(SubjectView {
                    current_version: None,
                    worktree: None,
                });
            }
            let work_dir = std::path::PathBuf::from(session.work_dir);
            if !tokio::fs::try_exists(&work_dir).await.unwrap_or(false) {
                tracing::debug!(review = item.id, work_dir = %work_dir.display(),
                    "session worktree is gone; the review reads as history");
                return Ok(SubjectView {
                    current_version: None,
                    worktree: None,
                });
            }
            let head = weaver_core::git::resolve_commit(&work_dir, "HEAD")
                .await
                .ok();
            Ok(SubjectView {
                current_version: head,
                worktree: Some((work_dir, branch.base_branch)),
            })
        }
        "artifact" => {
            let artifact = review_artifact(st, item).await?;
            Ok(SubjectView {
                current_version: Some(artifact.rev.to_string()),
                worktree: None,
            })
        }
        other => Err(AppError::bad_request(format!(
            "unsupported review subject kind {other:?}"
        ))),
    }
}

async fn review_artifact(st: &AppState, item: &review::Review) -> ApiResult<Artifact> {
    let artifact_id = item
        .subject_id
        .parse::<i64>()
        .map_err(|_| AppError::bad_request("invalid artifact review subject"))?;
    artifact::get_by_id(&st.db, artifact_id)
        .await?
        .filter(|artifact| artifact.repo_root == item.repo_root)
        .ok_or_else(|| AppError::not_found("artifact"))
}

async fn require_artifact_version(
    st: &AppState,
    artifact: &Artifact,
    version: &str,
    label: &str,
) -> ApiResult<String> {
    let rev = version
        .parse::<i64>()
        .map_err(|_| AppError::bad_request(format!("{label} version must be a revision number")))?;
    if artifact::version(&st.db, artifact.id, rev).await?.is_none() {
        return Err(AppError::not_found("artifact revision"));
    }
    Ok(rev.to_string())
}

// ---------------------------------------------------------------------------
// Anchor validation — server-side, never client text
// ---------------------------------------------------------------------------

fn side_str(side: ChangeSideDto) -> &'static str {
    match side {
        ChangeSideDto::Old => "old",
        ChangeSideDto::New => "new",
    }
}

fn scope_identity(scope: &weaver_api::ChangeScopeDto) -> (String, String) {
    match scope {
        weaver_api::ChangeScopeDto::All => ("all".to_string(), String::new()),
        weaver_api::ChangeScopeDto::Commit { sha } => {
            let short = sha.len().min(12);
            (format!("commit:{sha}"), format!("commit {}", &sha[..short]))
        }
        weaver_api::ChangeScopeDto::Unstaged => ("unstaged".to_string(), "unstaged".to_string()),
    }
}

/// The session worktree a change-set review's anchors are judged against.
async fn review_worktree(
    st: &AppState,
    item: &review::Review,
) -> ApiResult<(std::path::PathBuf, String)> {
    let (session, branch) = require_session(&st.db, &item.session_id).await?;
    if branch.id != item.branch_id {
        return Err(AppError::bad_request("review session moved off its branch"));
    }
    Ok((
        std::path::PathBuf::from(session.work_dir),
        branch.base_branch,
    ))
}

/// Validate and derive a change comment's anchor against the exact snapshot
/// its scope names, reading only the target file.
async fn derived_change_anchor(
    st: &AppState,
    item: &review::Review,
    input: &ChangeAnchorInputDto,
) -> ApiResult<(ReviewAnchor, String, String, String)> {
    let (work_dir, base_branch) = review_worktree(st, item).await?;
    let derived =
        crate::changes::validate_and_derive_anchor(Path::new(&work_dir), &base_branch, input)
            .await
            .map_err(|error| AppError::conflict(error.to_string()))?;
    let (scope, snapshot_label) = scope_identity(&input.scope);
    let anchor = ReviewAnchor::Change(ChangeLineAnchor {
        path_bytes: derived.path_bytes,
        path_display: derived.path_display,
        side: side_str(derived.side).to_string(),
        start_line: derived.start_line,
        end_line: derived.end_line,
        hunk_header: String::new(),
        context_before: derived.context_before,
        selected: derived.selected,
        context_after: derived.context_after,
    });
    Ok((anchor, derived.subject_version, scope, snapshot_label))
}

/// The all-scope anchor input naming exactly a refreshed anchor's selection:
/// run through [`derived_change_anchor`] it re-derives the snapshot identity
/// (`blob:` content digest) the refreshed anchor now reads against — the same
/// identity a fresh all-scope comment would carry.
fn all_scope_input(refreshed: &ChangeLineAnchor) -> ChangeAnchorInputDto {
    let mut hasher = Sha256::new();
    hasher.update(refreshed.selected.join("\n").as_bytes());
    ChangeAnchorInputDto {
        scope: weaver_api::ChangeScopeDto::All,
        path_bytes: refreshed.path_bytes.clone(),
        side: match refreshed.side.as_str() {
            "old" => ChangeSideDto::Old,
            _ => ChangeSideDto::New,
        },
        start_line: refreshed.start_line,
        end_line: refreshed.end_line,
        expected_text_hash: hex::encode(hasher.finalize()),
    }
}

/// Verify a document comment's quote against the exact artifact revision it
/// names. A quote that does not hold in its revision is rejected before
/// anything is stored.
async fn verified_document_anchor(
    st: &AppState,
    artifact: &Artifact,
    version: &str,
    anchor: &ArtifactTextAnchorDto,
) -> ApiResult<ReviewAnchor> {
    let rev = version
        .parse::<i64>()
        .map_err(|_| AppError::bad_request("comment version must be a revision number"))?;
    let row = artifact::version(&st.db, artifact.id, rev)
        .await?
        .ok_or_else(|| AppError::not_found("artifact revision"))?;
    let occurrence = format!("{}{}{}", anchor.prefix, anchor.quote, anchor.suffix);
    if anchor.quote.trim().is_empty() || !row.content.contains(&occurrence) {
        return Err(AppError::conflict(
            "anchored quote is not present in that revision; refresh to comment on the current text",
        ));
    }
    Ok(ReviewAnchor::Text(review::ArtifactTextAnchor {
        quote: anchor.quote.clone(),
        prefix: anchor.prefix.clone(),
        suffix: anchor.suffix.clone(),
        block_index: anchor.block_index,
    }))
}

// ---------------------------------------------------------------------------
// DTO projection
// ---------------------------------------------------------------------------

fn anchor_dto(thread: &ReviewThread) -> Option<ReviewAnchorDto> {
    thread.anchor().map(|anchor| match anchor {
        ReviewAnchor::Text(text) => ReviewAnchorDto::Text(ArtifactTextAnchorDto {
            quote: text.quote,
            prefix: text.prefix,
            suffix: text.suffix,
            block_index: text.block_index,
        }),
        ReviewAnchor::Change(change) => ReviewAnchorDto::Change(ChangeAnchorDto {
            path: ChangePathDto {
                bytes: change.path_bytes,
                display: change.path_display,
            },
            side: match change.side.as_str() {
                "old" => ChangeSideDto::Old,
                _ => ChangeSideDto::New,
            },
            start_line: change.start_line,
            end_line: change.end_line,
            hunk_header: change.hunk_header,
            context_before: change.context_before,
            selected: change.selected,
            context_after: change.context_after,
        }),
    })
}

fn kind_dto(kind: &str) -> ReviewThreadKindDto {
    match kind {
        review::KIND_CHANGE => ReviewThreadKindDto::Change,
        review::KIND_DOCUMENT => ReviewThreadKindDto::Document,
        _ => ReviewThreadKindDto::Overall,
    }
}

/// Authoritative content staleness for one thread. Change anchors are judged
/// against the current all-changes state; document anchors against the
/// document's latest revision; overall notes never go stale. A change subject
/// with no worktree (a missing or removed session checkout) has nothing to
/// judge against, so its anchors degrade to stale without touching git at all
/// — one absent worktree must not cost a boundary setup per thread.
async fn thread_is_stale(
    st: &AppState,
    item: &review::Review,
    thread: &ReviewThread,
    subject: &SubjectView,
) -> bool {
    let Some(anchor) = thread.anchor() else {
        return false;
    };
    match anchor {
        ReviewAnchor::Change(anchor) => {
            let Some((work_dir, base_branch)) = &subject.worktree else {
                return true;
            };
            match crate::changes::is_change_anchor_stale(Path::new(work_dir), base_branch, &anchor)
                .await
            {
                Ok(stale) => stale,
                Err(error) => {
                    tracing::warn!(review = item.id, thread = thread.id, %error,
                        "change anchor staleness check failed; reporting stale");
                    true
                }
            }
        }
        ReviewAnchor::Text(text) => {
            let Ok(artifact_id) = item.subject_id.parse::<i64>() else {
                return true;
            };
            match artifact::latest_version(&st.db, artifact_id).await {
                Ok(Some(latest)) => {
                    let occurrence = format!("{}{}{}", text.prefix, text.quote, text.suffix);
                    !text.quote.trim().is_empty() && !latest.content.contains(&occurrence)
                }
                _ => true,
            }
        }
    }
}

/// Project one review — already visibility-filtered for the caller — into its
/// DTO: authoritative staleness on every thread, the pending count, and, for
/// the creator with pending words, the exact message the next submit would
/// deliver.
async fn review_dto(
    st: &AppState,
    item: &review::Review,
    is_creator: bool,
) -> ApiResult<ReviewDto> {
    let subject = subject_view(st, item).await?;
    let round_numbers: HashMap<i64, i64> = item
        .rounds
        .iter()
        .map(|round| (round.id, round.round_number))
        .collect();

    let mut threads = Vec::with_capacity(item.threads.len());
    for thread in &item.threads {
        let is_stale = thread_is_stale(st, item, thread, &subject).await;
        let replies = item
            .replies
            .iter()
            .filter(|reply| reply.thread_id == thread.id)
            .map(|reply| ReviewReplyDto {
                id: reply.id,
                thread_id: reply.thread_id,
                round_id: reply.round_id,
                round_number: reply
                    .round_id
                    .and_then(|id| round_numbers.get(&id).copied()),
                author_role: if reply.author_role == review::ROLE_SESSION {
                    ReviewAuthorRoleDto::Session
                } else {
                    ReviewAuthorRoleDto::Reviewer
                },
                author: reply.author.clone(),
                body: reply.body.clone(),
                created_at: reply.created_at.clone(),
                updated_at: reply.updated_at.clone(),
            })
            .collect();
        threads.push(ReviewThreadDto {
            id: thread.id,
            round_id: thread.round_id,
            round_number: thread
                .round_id
                .and_then(|id| round_numbers.get(&id).copied()),
            kind: kind_dto(&thread.kind),
            scope: thread.scope.clone(),
            snapshot_label: thread.snapshot_label.clone(),
            subject_version: thread.subject_version.clone(),
            anchor: anchor_dto(thread),
            body: thread.body.clone(),
            is_stale,
            resolved: thread.resolved,
            resolved_by: thread.resolved_by.clone(),
            resolved_at: thread.resolved_at.clone(),
            replies,
            created_at: thread.created_at.clone(),
            updated_at: thread.updated_at.clone(),
        });
    }

    let pending_count = u32::try_from(
        usize::from(!item.pending_note.trim().is_empty())
            + item
                .threads
                .iter()
                .filter(|thread| thread.round_id.is_none())
                .count()
            + item
                .replies
                .iter()
                .filter(|reply| {
                    reply.author_role == review::ROLE_REVIEWER && reply.round_id.is_none()
                })
                .count(),
    )
    .unwrap_or(u32::MAX);

    let pending_message = if is_creator && pending_count > 0 {
        match subject.current_version.as_deref() {
            Some(version) => {
                match review::preview_pending_message(&st.db, item.id, version).await {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!(review = item.id, %error, "pending message preview failed");
                        String::new()
                    }
                }
            }
            None => String::new(),
        }
    } else {
        String::new()
    };

    Ok(ReviewDto {
        id: item.id,
        session_id: item.session_id.clone(),
        subject: ReviewSubjectDto {
            kind: if item.subject_kind == "changes" {
                ReviewSubjectKindDto::Changes
            } else {
                ReviewSubjectKindDto::Artifact
            },
            id: item.subject_id.clone(),
            key: item.subject_key.clone(),
            label: item.subject_label.clone(),
            current_version: subject.current_version.unwrap_or_default(),
        },
        created_by: item.created_by.clone(),
        revision: item.revision,
        pending_note: item.pending_note.clone(),
        pending_count,
        pending_message,
        rounds: item
            .rounds
            .iter()
            .map(|round| ReviewRoundDto {
                id: round.id,
                round_number: round.round_number,
                delivery_key: round.delivery_key.clone(),
                subject_version: round.subject_version.clone(),
                message: round.message.clone(),
                delivery_state: round.delivery_state.clone(),
                delivery_error: round.delivery_error.clone(),
                created_at: round.created_at.clone(),
                delivered_at: round.delivered_at.clone(),
            })
            .collect(),
        threads,
        created_at: item.created_at.clone(),
        updated_at: item.updated_at.clone(),
    })
}

// ---------------------------------------------------------------------------
// Access helpers
// ---------------------------------------------------------------------------

/// The review as this caller may see it, with whether they are its creator.
async fn visible_review(
    st: &AppState,
    principal: &Principal,
    id: i64,
) -> ApiResult<(review::Review, bool)> {
    let viewer = principal_viewer(principal);
    let item = review::get_visible(&st.db, id, viewer.as_deref())
        .await?
        .ok_or_else(|| AppError::not_found("review"))?;
    let is_creator = viewer.as_deref() == Some(item.created_by.as_str());
    Ok((item, is_creator))
}

/// The caller's own review: only its creator may touch pending words, and a
/// peer asking for someone else's draft gets the same answer as a stranger.
async fn creator_review(
    st: &AppState,
    principal: &Principal,
    id: i64,
) -> ApiResult<review::Review> {
    let (item, is_creator) = visible_review(st, principal, id).await?;
    if !is_creator {
        return Err(AppError::not_found("review"));
    }
    Ok(item)
}

/// Re-project the review as the caller sees it after a mutation.
async fn refreshed_dto(st: &AppState, principal: &Principal, id: i64) -> ApiResult<ReviewDto> {
    let (item, is_creator) = visible_review(st, principal, id).await?;
    review_dto(st, &item, is_creator).await
}

/// Map a core draft-mutation failure onto the wire: revision drift is a 409
/// carrying the fresh review under `details.review`, so the operator's typed
/// words are never silently discarded; an immutable delivered word is a 409
/// of a different kind.
async fn draft_mutation_error(
    st: &AppState,
    principal: &Principal,
    id: i64,
    error: anyhow::Error,
) -> AppError {
    let message = error.to_string();
    let drift = error
        .downcast_ref::<review::DraftRevisionConflict>()
        .is_some()
        || message.contains("review changed while applying the mutation");
    if drift {
        let fresh = match visible_review(st, principal, id).await {
            Ok((item, is_creator)) => match review_dto(st, &item, is_creator).await {
                Ok(dto) => serde_json::to_value(dto).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            Err(_) => Value::Null,
        };
        return AppError::conflict(message).with_details(json!({ "review": fresh }));
    }
    if message.contains("immutable history") {
        return AppError::conflict(message);
    }
    AppError::bad_request(message)
}

/// Queue immediate delivery of one round, off the request path.
fn spawn_delivery(st: &AppState, round_id: i64) {
    let st = st.clone();
    spawn_boxed(Box::pin(async move {
        if let Err(error) = crate::review_delivery::deliver_round(&st, round_id).await {
            tracing::warn!(round = round_id, %error, "review round delivery attempt failed");
        }
    }));
}

// ---------------------------------------------------------------------------
// Operation registry — `reviews.*`, bound onto `weaver_api::operations::reviews`.
// The ownership checks (`creator_review`, the session/creator split in the
// reply handler) are checks about which review this credential may act on, not
// about the credential's authority in general, so they are not something
// `register`'s central `authorize()` can express.
// ---------------------------------------------------------------------------

pub(super) fn bound_operations() -> Vec<Bound> {
    vec![
        register::<reviews::get::Op, _, _>(get_operation),
        register::<reviews::update_note::Op, _, _>(update_note_operation),
        register::<reviews::discard::Op, _, _>(discard_operation),
        register::<reviews::list::Op, _, _>(list_operation),
        register::<reviews::create::Op, _, _>(create_operation),
        register::<reviews::comments::create::Op, _, _>(comments_create_operation),
        register::<reviews::comments::update::Op, _, _>(comments_update_operation),
        register::<reviews::comments::delete::Op, _, _>(comments_delete_operation),
        register::<reviews::comments::resolve::Op, _, _>(comments_resolve_operation),
        register::<reviews::comments::reply::Op, _, _>(comments_reply_operation),
        register::<reviews::replies::update::Op, _, _>(replies_update_operation),
        register::<reviews::replies::delete::Op, _, _>(replies_delete_operation),
        register::<reviews::rounds::retry::Op, _, _>(rounds_retry_operation),
        register::<reviews::send::Op, _, _>(send_operation),
        register::<reviews::submit::Op, _, _>(submit_operation),
    ]
}

async fn get_operation(
    context: OperationContext,
    input: reviews::get::Input,
) -> ApiResult<ReviewDto> {
    let (item, is_creator) = visible_review(&context.state, &context.principal, input.id).await?;
    review_dto(&context.state, &item, is_creator).await
}

async fn update_note_operation(
    context: OperationContext,
    input: reviews::update_note::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    creator_review(st, principal, input.id).await?;
    // Draft mutations are REST-private: no branch-wide event.
    if let Err(error) = review::update_note(
        &st.db,
        input.id,
        &principal.username,
        input.expected_revision,
        &input.note,
    )
    .await
    {
        return Err(draft_mutation_error(st, principal, input.id, error).await);
    }
    refreshed_dto(st, principal, input.id).await
}

async fn discard_operation(
    context: OperationContext,
    input: reviews::discard::Input,
) -> ApiResult<reviews::discard::Output> {
    let st = &context.state;
    let principal = &context.principal;
    creator_review(st, principal, input.id).await?;
    let discarded = match review::discard(
        &st.db,
        input.id,
        &principal.username,
        input.expected_revision,
    )
    .await
    {
        Ok(discarded) => discarded,
        Err(error) => return Err(draft_mutation_error(st, principal, input.id, error).await),
    };
    Ok(reviews::discard::Output { discarded })
}

async fn list_operation(
    context: OperationContext,
    input: reviews::list::Input,
) -> ApiResult<Vec<ReviewDto>> {
    let st = &context.state;
    let principal = &context.principal;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    let subject = resolve_subject(
        st,
        &session,
        &branch,
        input.subject_kind,
        &input.subject_key,
    )
    .await?;
    let viewer = principal_viewer(principal);
    let reviews = review::list_visible(
        &st.db,
        &session.id,
        subject.kind,
        &subject.id,
        viewer.as_deref(),
    )
    .await?;
    let mut out = Vec::with_capacity(reviews.len());
    for item in reviews {
        let is_creator = viewer.as_deref() == Some(item.created_by.as_str());
        out.push(review_dto(st, &item, is_creator).await?);
    }
    Ok(out)
}

async fn create_operation(
    context: OperationContext,
    input: reviews::create::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    let subject = resolve_subject(
        st,
        &session,
        &branch,
        input.subject_kind,
        &input.subject_key,
    )
    .await?;
    review::get_or_create(
        &st.db,
        &review::NewReview {
            repo_root: &branch.repo_root,
            branch_id: &branch.id,
            session_id: &session.id,
            subject_kind: subject.kind,
            subject_id: &subject.id,
            subject_key: &subject.key,
            subject_label: &subject.label,
            created_by: &principal.username,
        },
    )
    .await?;
    // The envelope exists for this caller; project it with full detail.
    let viewer = principal_viewer(principal);
    let mine = review::list_visible(
        &st.db,
        &session.id,
        subject.kind,
        &subject.id,
        viewer.as_deref(),
    )
    .await?
    .into_iter()
    .find(|item| item.created_by == principal.username)
    .ok_or_else(|| AppError::bad_request("the review envelope could not be resolved"))?;
    review_dto(st, &mine, true).await
}

async fn comments_create_operation(
    context: OperationContext,
    input: reviews::comments::create::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    let item = creator_review(st, principal, input.id).await?;
    let (anchor, subject_version, scope, snapshot_label) = match &input.anchor {
        CommentAnchorInputDto::Change(change) => {
            if item.subject_kind != "changes" {
                return Err(AppError::bad_request(
                    "change anchors belong to change-set reviews",
                ));
            }
            derived_change_anchor(st, &item, change).await?
        }
        CommentAnchorInputDto::Document(text) => {
            if item.subject_kind != "artifact" {
                return Err(AppError::bad_request(
                    "document anchors belong to artifact reviews",
                ));
            }
            let version = input.subject_version.clone().ok_or_else(|| {
                AppError::bad_request("document comments require subject_version")
            })?;
            let artifact = review_artifact(st, &item).await?;
            let anchor = verified_document_anchor(st, &artifact, &version, text).await?;
            (
                anchor,
                require_artifact_version(st, &artifact, &version, "comment").await?,
                "document".to_string(),
                String::new(),
            )
        }
    };
    // Draft mutations are REST-private: no branch-wide event.
    if let Err(error) = review::add_comment(
        &st.db,
        input.id,
        &principal.username,
        input.expected_revision,
        &review::NewThread {
            kind: anchor.kind(),
            scope: &scope,
            snapshot_label: &snapshot_label,
            subject_version: &subject_version,
            anchor: Some(&anchor),
            body: &input.body,
        },
    )
    .await
    {
        return Err(draft_mutation_error(st, principal, input.id, error).await);
    }
    refreshed_dto(st, principal, input.id).await
}

async fn comments_update_operation(
    context: OperationContext,
    input: reviews::comments::update::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    let item = creator_review(st, principal, input.id).await?;
    let current = review::threads(&st.db, input.id)
        .await?
        .into_iter()
        .find(|thread| thread.id == input.comment_id)
        .ok_or_else(|| AppError::not_found("comment"))?;

    // Owned replacements, gathered first so the borrowed patch outlives the
    // match arms that derive them.
    let mut new_anchor: Option<ReviewAnchor> = None;
    let mut new_subject_version: Option<String> = None;
    let mut new_scope: Option<String> = None;
    let mut new_snapshot_label: Option<String> = None;

    match &input.anchor {
        // An explicit re-anchor replaces the stored anchor wholesale,
        // validated exactly like a new comment's.
        Some(CommentAnchorInputDto::Change(change)) => {
            if item.subject_kind != "changes" {
                return Err(AppError::bad_request(
                    "change anchors belong to change-set reviews",
                ));
            }
            let (anchor, subject_version, scope, snapshot_label) =
                derived_change_anchor(st, &item, change).await?;
            new_anchor = Some(anchor);
            new_subject_version = Some(subject_version);
            new_scope = Some(scope);
            new_snapshot_label = Some(snapshot_label);
        }
        Some(CommentAnchorInputDto::Document(text)) => {
            let version = input.subject_version.clone().ok_or_else(|| {
                AppError::bad_request("a document anchor requires subject_version")
            })?;
            let artifact = review_artifact(st, &item).await?;
            let anchor = verified_document_anchor(st, &artifact, &version, text).await?;
            let version = require_artifact_version(st, &artifact, &version, "comment").await?;
            new_anchor = Some(anchor);
            new_subject_version = Some(version);
        }
        // A body edit without a new anchor refreshes a change comment's
        // recorded text where its lines still render — the §4.2 edit remedy.
        // A document comment's staleness only clears by selecting new text.
        None => {
            if input.body.is_some() && current.kind == review::KIND_CHANGE {
                match &input.refresh_anchor_input {
                    Some(change) => {
                        let (anchor, subject_version, _, _) =
                            derived_change_anchor(st, &item, change).await?;
                        new_anchor = Some(anchor);
                        new_subject_version = Some(subject_version);
                    }
                    None => {
                        let (work_dir, base_branch) = review_worktree(st, &item).await?;
                        if let Some(ReviewAnchor::Change(existing)) = current.anchor() {
                            match crate::changes::refresh_change_anchor(
                                Path::new(&work_dir),
                                &base_branch,
                                &existing,
                            )
                            .await
                            {
                                Ok(Some(refreshed)) => {
                                    // The refreshed text was re-read from the
                                    // current all-changes state, so the
                                    // comment's snapshot identity must move
                                    // with it: a commit-scoped word edited
                                    // after drift must not deliver under its
                                    // old commit's identity. Re-derive the
                                    // identity through the exact validation a
                                    // fresh all-scope comment takes; if a
                                    // concurrent edit raced the re-read, the
                                    // refresh itself still stands and the
                                    // recorded identity stays.
                                    match derived_change_anchor(
                                        st,
                                        &item,
                                        &all_scope_input(&refreshed),
                                    )
                                    .await
                                    {
                                        Ok((anchor, subject_version, _, _)) => {
                                            new_anchor = Some(anchor);
                                            new_subject_version = Some(subject_version);
                                            new_scope = Some("all".to_string());
                                            // `scope_identity(All)` spells the
                                            // label as the empty string — a
                                            // refreshed all-scope comment must
                                            // carry exactly a fresh one would,
                                            // never a redundant marker.
                                            new_snapshot_label = Some(String::new());
                                        }
                                        Err(error) => {
                                            new_anchor = Some(ReviewAnchor::Change(refreshed));
                                            tracing::warn!(
                                                review = input.id,
                                                thread = current.id,
                                                message = error.message(),
                                                "refreshed anchor identity re-derivation \
                                                 failed; keeping the recorded snapshot identity"
                                            );
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => tracing::warn!(
                                    review = input.id,
                                    thread = current.id,
                                    %error,
                                    "anchor refresh failed; body edit keeps the old anchor"
                                ),
                            }
                        }
                    }
                }
            }
        }
    }

    let patch = review::ThreadPatch {
        body: input.body.as_deref(),
        anchor: new_anchor.as_ref(),
        subject_version: new_subject_version.as_deref(),
        snapshot_label: new_snapshot_label.as_deref(),
        scope: new_scope.as_deref(),
    };

    // Draft mutations are REST-private: no branch-wide event.
    if let Err(error) = review::update_comment(
        &st.db,
        input.id,
        input.comment_id,
        &principal.username,
        input.expected_revision,
        &patch,
    )
    .await
    {
        return Err(draft_mutation_error(st, principal, input.id, error).await);
    }
    refreshed_dto(st, principal, input.id).await
}

async fn comments_delete_operation(
    context: OperationContext,
    input: reviews::comments::delete::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    creator_review(st, principal, input.id).await?;
    // Draft mutations are REST-private: no branch-wide event.
    if let Err(error) = review::delete_comment(
        &st.db,
        input.id,
        input.comment_id,
        &principal.username,
        input.expected_revision,
    )
    .await
    {
        return Err(draft_mutation_error(st, principal, input.id, error).await);
    }
    refreshed_dto(st, principal, input.id).await
}

async fn comments_resolve_operation(
    context: OperationContext,
    input: reviews::comments::resolve::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    // Any human operator may resolve any delivered thread; instantaneous, and
    // it never bumps the reviewer's draft revision.
    let item = review::get(&st.db, input.id)
        .await?
        .ok_or_else(|| AppError::not_found("review"))?;
    review::set_resolved(
        &st.db,
        input.id,
        input.comment_id,
        input.resolved,
        &principal.username,
    )
    .await
    .map_err(|_| AppError::not_found("delivered review thread"))?;
    events::emit(
        &st.bus,
        &item.branch_id,
        "review_resolved",
        json!({
            "review_id": input.id,
            "thread_id": input.comment_id,
            "resolved": input.resolved,
            "by": principal.username,
            "session_id": item.session_id,
            "subject_kind": item.subject_kind,
            "subject_key": item.subject_key,
        }),
    );
    refreshed_dto(st, principal, input.id).await
}

async fn comments_reply_operation(
    context: OperationContext,
    input: reviews::comments::reply::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    match &principal.grant {
        // The reviewed session: immediately visible, immutable from creation,
        // and the one event a reply publishes branch-wide.
        Grant::Session { session_id, .. } => {
            let (thread, reply) = review::add_session_reply(
                &st.db,
                input.id,
                input.comment_id,
                session_id,
                &input.body,
            )
            .await
            .map_err(|error| {
                let message = error.to_string();
                if message.contains("review not found") {
                    AppError::not_found("review")
                } else if message.contains("only the reviewed session") {
                    AppError::new(axum::http::StatusCode::FORBIDDEN, message)
                } else if message.contains("reply body") {
                    // Body validation refuses the input, not the domain
                    // state — the same 400 the human path's draft mutation
                    // error mapping yields.
                    AppError::bad_request(message)
                } else {
                    AppError::conflict(message)
                }
            })?;
            let item = review::get(&st.db, input.id)
                .await?
                .ok_or_else(|| AppError::not_found("review"))?;
            events::emit(
                &st.bus,
                &item.branch_id,
                "review_reply",
                json!({
                    "review_id": input.id,
                    "thread_id": thread.id,
                    "reply_id": reply.id,
                    "session_id": item.session_id,
                    "subject_kind": item.subject_kind,
                    "subject_key": item.subject_key,
                }),
            );
        }
        // The human reviewer: their reply queues as pending words on their
        // own envelope — REST-private, no branch-wide event until submit.
        _ => {
            let expected = input.expected_revision.ok_or_else(|| {
                AppError::bad_request("expected_revision is required from the review's creator")
            })?;
            creator_review(st, principal, input.id).await?;
            if let Err(error) = review::add_reviewer_reply(
                &st.db,
                input.id,
                input.comment_id,
                &principal.username,
                expected,
                &input.body,
            )
            .await
            {
                return Err(draft_mutation_error(st, principal, input.id, error).await);
            }
        }
    }
    refreshed_dto(st, principal, input.id).await
}

async fn replies_update_operation(
    context: OperationContext,
    input: reviews::replies::update::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    creator_review(st, principal, input.id).await?;
    // Draft mutations are REST-private: no branch-wide event.
    if let Err(error) = review::update_reply(
        &st.db,
        input.id,
        input.reply_id,
        &principal.username,
        input.expected_revision,
        &input.body,
    )
    .await
    {
        return Err(draft_mutation_error(st, principal, input.id, error).await);
    }
    refreshed_dto(st, principal, input.id).await
}

async fn replies_delete_operation(
    context: OperationContext,
    input: reviews::replies::delete::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    creator_review(st, principal, input.id).await?;
    // Draft mutations are REST-private: no branch-wide event.
    if let Err(error) = review::delete_reply(
        &st.db,
        input.id,
        input.reply_id,
        &principal.username,
        input.expected_revision,
    )
    .await
    {
        return Err(draft_mutation_error(st, principal, input.id, error).await);
    }
    refreshed_dto(st, principal, input.id).await
}

async fn rounds_retry_operation(
    context: OperationContext,
    input: reviews::rounds::retry::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    // Any operator may retry any failed round; this never touches the
    // reviewer's pending words.
    let round = review::get_round(&st.db, input.round_id)
        .await?
        .filter(|round| round.review_id == input.id)
        .ok_or_else(|| AppError::not_found("review round"))?;
    review::retry_round_delivery(&st.db, input.round_id)
        .await
        .map_err(|error| AppError::conflict(error.to_string()))?;
    spawn_delivery(st, round.id);
    refreshed_dto(st, principal, input.id).await
}

async fn send_operation(
    context: OperationContext,
    input: reviews::send::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    let artifact = artifact::get(&st.db, &branch.repo_root, &branch.id, &input.subject_key)
        .await?
        .ok_or_else(|| AppError::not_found("artifact"))?;
    let subject_version =
        require_artifact_version(st, &artifact, &input.subject_version, "comment").await?;
    let anchor = verified_document_anchor(st, &artifact, &subject_version, &input.anchor).await?;
    let subject_id = artifact.id.to_string();
    let submission = review::send_comment(
        &st.db,
        &review::NewReview {
            repo_root: &branch.repo_root,
            branch_id: &branch.id,
            session_id: &session.id,
            subject_kind: "artifact",
            subject_id: &subject_id,
            subject_key: &artifact.name,
            subject_label: &artifact.name,
            created_by: &principal.username,
        },
        &review::NewThread {
            kind: review::KIND_DOCUMENT,
            scope: "document",
            snapshot_label: "",
            subject_version: &subject_version,
            anchor: Some(&anchor),
            body: &input.body,
        },
    )
    .await;
    let submission = match submission {
        Ok(submission) => submission,
        Err(error) => {
            if error.downcast_ref::<review::ReviewInProgress>().is_some() {
                // The caller already has pending words on this document: they
                // join the open review. Hand the fresh review back with the
                // refusal so nothing typed is lost.
                let viewer = principal_viewer(principal);
                let details = match review::list_visible(
                    &st.db,
                    &session.id,
                    "artifact",
                    &subject_id,
                    viewer.as_deref(),
                )
                .await
                {
                    Ok(reviews) => match reviews
                        .into_iter()
                        .find(|item| item.created_by == principal.username)
                    {
                        Some(item) => match review_dto(st, &item, true).await {
                            Ok(dto) => serde_json::to_value(dto).unwrap_or(Value::Null),
                            Err(_) => Value::Null,
                        },
                        None => Value::Null,
                    },
                    Err(_) => Value::Null,
                };
                return Err(AppError::conflict(error.to_string())
                    .with_details(json!({ "review": details })));
            }
            return Err(AppError::bad_request(error.to_string()));
        }
    };
    if let Some(event) = submission.event {
        st.bus.publish(event);
    }
    if let Some(round) = submission.round {
        spawn_delivery(st, round.id);
    }
    refreshed_dto(st, principal, submission.review.id).await
}

async fn submit_operation(
    context: OperationContext,
    input: reviews::submit::Input,
) -> ApiResult<ReviewDto> {
    let st = &context.state;
    let principal = &context.principal;
    let item = creator_review(st, principal, input.id).await?;
    let subject = subject_view(st, &item).await?;
    let version = subject.current_version.clone().ok_or_else(|| {
        AppError::conflict("the reviewed subject version is unavailable; refresh and retry")
    })?;
    let submission = match review::submit(
        &st.db,
        input.id,
        &principal.username,
        input.expected_revision,
        &version,
    )
    .await
    {
        Ok(submission) => submission,
        Err(error) => return Err(draft_mutation_error(st, principal, input.id, error).await),
    };
    if let Some(event) = submission.event {
        st.bus.publish(event);
    }
    if let Some(round) = submission.round {
        spawn_delivery(st, round.id);
    }
    refreshed_dto(st, principal, input.id).await
}
