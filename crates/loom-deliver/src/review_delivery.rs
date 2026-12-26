//! Per-round FIFO delivery worker for submitted code review rounds.
//!
//! Submission freezes a batch of pending words into an immutable round; this
//! worker moves each round across the conversation boundary, strictly in
//! `round_number` order per review. ACP delivery appends the round's message
//! to the protected immutable inbox lane — stamped with its own delivery key
//! and round id — and completes the round in one transaction. Terminal
//! delivery pastes the message and is necessarily at-least-once at the
//! external PTY edge. Offline branches keep their rounds queued with zero
//! attempts burned; real failures back off and eventually park as `failed`
//! for an operator's manual retry.

use anyhow::{Context, Result};
use serde_json::json;
use std::time::Duration;

use crate::conversation_inbox::{
    claim_review, consume_conversation_inbox, release_conversation_inbox,
};
use crate::{backend, events, session, AppState};
use weaver_core::review;

const BATCH: i64 = 20;
const TRANSPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// Cross the core-ledger/Loom-runtime seam in one transaction: append the
/// round's message to Loom's durable ACP queue under the round's fresh
/// delivery key, and complete the round. The stable key makes a replayed
/// delivery a no-op, so a batch presented twice to the session is presented
/// once. Returns true only for the append owner.
async fn enqueue_round_once(
    state: &AppState,
    round: &review::ReviewRound,
    review: &review::Review,
    session_id: &str,
    lease_token: &str,
) -> Result<bool> {
    let mut tx = weaver_core::db::begin_immediate(&state.db).await?;
    let owns_lease: bool = sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1 FROM review_rounds
           WHERE id = ? AND delivery_state = 'delivering' AND lease_token = ?
         )",
    )
    .bind(round.id)
    .bind(lease_token)
    .fetch_one(&mut *tx)
    .await?;
    if !owns_lease {
        return Err(anyhow::anyhow!(
            "review round delivery lease is no longer current"
        ));
    }

    let inserted = sqlx::query(
        "INSERT INTO conversation_inbox
            (delivery_key, review_id, round_id, branch_id, preferred_session_id, payload)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(delivery_key) DO NOTHING",
    )
    .bind(&round.delivery_key)
    .bind(review.id)
    .bind(round.id)
    .bind(&review.branch_id)
    .bind(session_id)
    .bind(&round.message)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !review::mark_round_delivered_in(&mut tx, round.id, lease_token).await? {
        return Err(anyhow::anyhow!(
            "review round delivery lease is no longer current"
        ));
    }
    tx.commit().await?;
    Ok(inserted)
}

async fn usable_session(state: &AppState, target: &session::Session) -> bool {
    if target.status != "running" {
        return false;
    }
    if let Some(transition) = target.lifecycle_transition.as_deref() {
        // A row under a stop transition reads `running`, but its runtime is
        // being torn down: pasting a round into it would mark the delivery
        // done and lose it. The outbox retries once the transition settles
        // (the wake the delivery scheduled has run by then).
        if session::TURN_FENCE_STOP_TRANSITIONS.contains(&transition) {
            return false;
        }
    }
    if target.protocol == "acp" {
        state.acp.is_live(&target.id)
    } else {
        tokio::time::timeout(
            TRANSPORT_TIMEOUT,
            backend::has_session(&target.term_session),
        )
        .await
        .unwrap_or(false)
    }
}

/// A submitted round is a wake signal: the shared `wake_or_drivable` seam
/// resolves the target — waking a dormant row, waiting out a seconds-long
/// revival or swap transition, and refusing a stop transition — before the
/// delivery proceeds against the live runtime. On refusal the wake is
/// scheduled detached and this attempt fails into the outbox's retry, by
/// which time the session is back.
async fn wake_if_suspended(state: &AppState, target: &session::Session) -> session::Session {
    match crate::lifecycle::wake_or_drivable(state, target).await {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(
                review_session = %target.id,
                %error,
                "review delivery: preparing the session failed; scheduling the wake, outbox will retry"
            );
            let state_for_wake = state.clone();
            let target_id = target.id.clone();
            tokio::spawn(async move {
                crate::lifecycle::wake_dormant_session(
                    &state_for_wake,
                    &target_id,
                    "review delivery",
                    false,
                )
                .await;
            });
            // The fresh row, not the pre-wake snapshot: `usable_session`'s
            // stop-transition guard must see a suspend that started while
            // we were resolving, or the round is pasted into the dying
            // runtime and acked-and-lost. The stale clone is the
            // disappeared-row fallback only.
            match session::get(&state.db, &target.id).await {
                Ok(Some(fresh)) => fresh,
                _ => target.clone(),
            }
        }
    }
}

async fn delivery_session(
    state: &AppState,
    review: &review::Review,
) -> Result<Option<session::Session>> {
    if let Some(target) = session::get(&state.db, &review.session_id).await? {
        let target = wake_if_suspended(state, &target).await;
        if usable_session(state, &target).await {
            return Ok(Some(target));
        }
    }
    let fallback = session::active_for_branch(&state.db, &review.branch_id).await?;
    match fallback {
        Some(target) => {
            let target = wake_if_suspended(state, &target).await;
            if usable_session(state, &target).await {
                Ok(Some(target))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// Deliver one round. The caller passes a round id from [`review::ready_rounds`]
/// or an operator's retry; a round that is not deliverable (already delivered,
/// failed, owned by a live lease) is a no-op.
pub async fn deliver_round(state: &AppState, round_id: i64) -> Result<()> {
    let Some(round) = review::get_round(&state.db, round_id).await? else {
        return Ok(());
    };
    if !matches!(
        round.delivery_state.as_str(),
        "queued" | "retrying" | "delivering"
    ) {
        return Ok(());
    }
    let Some(review) = review::get(&state.db, round.review_id).await? else {
        return Ok(());
    };
    let Some(target) = delivery_session(state, &review).await? else {
        // Honest offline state: keep the round queued until this branch has a
        // conversation again, without burning an attempt. An expired prior
        // owner must not leave the public state stuck at `delivering`.
        review::release_expired_round_delivery(&state.db, round.id).await?;
        return Ok(());
    };
    let Some(lease) = review::claim_round_delivery(&state.db, round.id).await? else {
        // Another delivery path owns the live lease or already completed it.
        return Ok(());
    };
    let result: Result<()> = if target.protocol == "acp" {
        let appended = enqueue_round_once(state, &round, &review, &target.id, &lease.token).await?;
        if appended {
            if let Some(handle) = state.acp.get(&target.id) {
                // Best-effort wake. The durable queue survives task races;
                // the unacknowledged ACP process boundary may retry.
                match tokio::time::timeout(TRANSPORT_TIMEOUT, handle.notify_pending()).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(
                            session = %target.id,
                            round = round.id,
                            %error,
                            "review round queued; ACP task will pick it up at the next boundary"
                        );
                    }
                    Err(_) => {
                        tracing::debug!(
                            session = %target.id,
                            round = round.id,
                            "review round queued; ACP wake timed out and will be retried by the sweep"
                        );
                    }
                }
            }
        }
        Ok(())
    } else if !tokio::time::timeout(
        TRANSPORT_TIMEOUT,
        backend::has_session(&target.term_session),
    )
    .await
    .unwrap_or(false)
    {
        // It disappeared after the pre-claim liveness check. This is a real
        // attempted transport, so let the fenced retry path record it.
        Err(anyhow::anyhow!(
            "target terminal disappeared during delivery"
        ))
    } else {
        tokio::time::timeout(TRANSPORT_TIMEOUT, async {
            backend::paste(&target.term_session, &round.message)
                .await
                .context("pasting review feedback")?;
            backend::send_enter(&target.term_session)
                .await
                .context("submitting review feedback")
        })
        .await
        .map_err(|_| anyhow::anyhow!("review delivery transport timed out"))??;
        if !review::mark_round_delivered(&state.db, round.id, &lease.token).await? {
            return Err(anyhow::anyhow!(
                "review round delivery lease is no longer current"
            ));
        }
        Ok(())
    };

    match result {
        Ok(()) => {
            events::emit(
                &state.bus,
                &review.branch_id,
                "review_delivery",
                json!({
                    "review_id": review.id,
                    "round_id": round.id,
                    "round_number": round.round_number,
                    "delivery_state": "delivered",
                    "session_id": review.session_id,
                    "delivery_session_id": target.id,
                    "subject_key": review.subject_key,
                }),
            );
            Ok(())
        }
        Err(error) => {
            let Some(delivery_state) =
                review::mark_round_retry(&state.db, round.id, &lease.token, &error.to_string())
                    .await?
            else {
                // The lease expired and a newer owner already decided the
                // state. The stale worker is fenced from regressing it.
                return Ok(());
            };
            events::emit(
                &state.bus,
                &review.branch_id,
                "review_delivery",
                json!({
                    "review_id": review.id,
                    "round_id": round.id,
                    "round_number": round.round_number,
                    "delivery_state": delivery_state,
                    "session_id": review.session_id,
                    "delivery_session_id": target.id,
                    "subject_key": review.subject_key,
                    "error": error.to_string(),
                }),
            );
            Err(error)
        }
    }
}

pub async fn drain(state: &AppState) -> Result<()> {
    drain_with_timeout(state, TRANSPORT_TIMEOUT).await
}

async fn drain_with_timeout(state: &AppState, transport_timeout: Duration) -> Result<()> {
    // Ready rounds are already strictly FIFO per review: round N+1 never
    // appears while round N is undelivered.
    for round in review::ready_rounds(&state.db, BATCH).await? {
        if let Err(error) = deliver_round(state, round.id).await {
            tracing::warn!(
                round = round.id,
                round_number = round.round_number,
                attempts = round.attempts + 1,
                %error,
                "review round delivery attempt failed"
            );
        }
    }
    let branches: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT branch_id FROM conversation_inbox
         WHERE review_id IS NOT NULL AND state IN ('queued', 'delivering')
         ORDER BY branch_id",
    )
    .fetch_all(&state.db)
    .await?;
    for branch_id in branches {
        if let Some(target) = session::active_for_branch(&state.db, &branch_id).await? {
            if !usable_session(state, &target).await {
                continue;
            }
            if target.protocol == "acp" {
                if let Some(handle) = state.acp.get(&target.id) {
                    // A wedged ACP task must not pin the single delivery sweep
                    // and starve every later branch.
                    let _ = tokio::time::timeout(transport_timeout, handle.notify_pending()).await;
                }
                continue;
            }
            let Some(item) =
                claim_review(&state.db, &branch_id, &target.id, None, |session, owner| {
                    state.acp.is_claim_owner_live(session, owner)
                })
                .await?
            else {
                continue;
            };
            let sent = tokio::time::timeout(transport_timeout, async {
                backend::paste(&target.term_session, &item.payload)
                    .await
                    .context("pasting protected inbox feedback")?;
                backend::send_enter(&target.term_session)
                    .await
                    .context("submitting protected inbox feedback")
            })
            .await
            .map_err(|_| anyhow::anyhow!("protected inbox transport timed out"))
            .and_then(|result| result);
            match sent {
                Ok(()) => {
                    if !consume_conversation_inbox(
                        &state.db,
                        &item.delivery_key,
                        &item.claim_token,
                        &target.id,
                    )
                    .await?
                    {
                        tracing::warn!(
                            delivery_key = %item.delivery_key,
                            session = %target.id,
                            "protected inbox transport completed after its inbox claim was lost"
                        );
                    }
                }
                Err(error) => {
                    let _ = release_conversation_inbox(
                        &state.db,
                        &item.delivery_key,
                        &item.claim_token,
                    )
                    .await;
                    tracing::warn!(
                        delivery_key = %item.delivery_key,
                        session = %target.id,
                        %error,
                        "protected inbox terminal rehome failed"
                    );
                }
            }
        }
    }
    Ok(())
}

pub async fn run(state: AppState) {
    loop {
        if let Err(error) = drain(&state).await {
            tracing::warn!(%error, "review delivery sweep failed");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn test_state(db: crate::Db) -> AppState {
        let trigger = crate::github_trigger::GithubTrigger::production(db.clone());
        AppState {
            ctx: crate::Ctx {
                db,
                bus: crate::events::EventBus::new(),
                addr: "127.0.0.1:0".to_string(),
            },
            ide: Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
            trigger,
            acp: crate::acp::AcpRegistry::new(),
            launch_gate: crate::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        }
    }

    async fn acp_session(db: &crate::Db, branch_id: &str, session_id: &str, status: &str) {
        sqlx::query(
            "INSERT INTO sessions
                (id, branch_id, work_dir, term_session, status, protocol)
             VALUES (?, ?, '/repo', ?, ?, 'acp')",
        )
        .bind(session_id)
        .bind(branch_id)
        .bind(session_id)
        .bind(status)
        .execute(db)
        .await
        .unwrap();
    }

    async fn submit_two_rounds(
        db: &crate::Db,
        branch_id: &str,
    ) -> (review::Review, review::ReviewRound, review::ReviewRound) {
        let mut envelope = review::get_or_create(
            db,
            &review::NewReview {
                repo_root: "/repo",
                branch_id,
                session_id: "acp-fifo",
                subject_kind: "changes",
                subject_id: "all",
                subject_key: "changes",
                subject_label: "All changes",
                created_by: "alice",
            },
        )
        .await
        .unwrap();
        let anchor = review::ReviewAnchor::Change(review::ChangeLineAnchor {
            path_bytes: "src/main.rs".to_string(),
            path_display: "src/main.rs".to_string(),
            side: "new".to_string(),
            start_line: 1,
            end_line: 2,
            hunk_header: String::new(),
            context_before: vec![],
            selected: vec!["one".to_string(), "two".to_string()],
            context_after: vec![],
        });
        fn round_thread<'a>(
            anchor: &'a review::ReviewAnchor,
            body: &'a str,
        ) -> review::NewThread<'a> {
            review::NewThread {
                kind: "change",
                scope: "all",
                snapshot_label: "branch head abc1234",
                subject_version: "abc1234",
                anchor: Some(anchor),
                body,
            }
        }
        for (round, body) in [(1, "round one comment"), (2, "round two comment")] {
            envelope = review::add_comment(
                db,
                envelope.id,
                "alice",
                envelope.revision,
                &round_thread(&anchor, body),
            )
            .await
            .unwrap();
            let submission = review::submit(db, envelope.id, "alice", envelope.revision, "abc1234")
                .await
                .unwrap();
            let frozen = submission.round.unwrap();
            assert_eq!(frozen.round_number, round);
            envelope = submission.review;
            if round == 1 {
                assert!(frozen.message.contains("round one comment"));
            }
        }
        let rounds = review::rounds(db, envelope.id).await.unwrap();
        assert_eq!(rounds.len(), 2);
        (envelope, rounds[0].clone(), rounds[1].clone())
    }

    #[tokio::test]
    async fn rounds_deliver_strictly_in_fifo_order() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let branch = weaver_core::branch::upsert(&db, "/repo", "weaver/round-fifo", "main")
            .await
            .unwrap();
        acp_session(&db, &branch.id, "acp-fifo", "running").await;
        let (envelope, round1, round2) = submit_two_rounds(&db, &branch.id).await;

        let state = test_state(db.clone());
        let wakes = Arc::new(AtomicUsize::new(0));
        state
            .acp
            .register_review_wake_probe("acp-fifo", true, Arc::clone(&wakes));

        drain_with_timeout(&state, Duration::from_millis(50))
            .await
            .unwrap();

        // Round 1 is enqueued under its own key and completed; round 2 waits.
        let delivered = review::get_round(&state.db, round1.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.delivery_state, "delivered");
        let queued = review::get_round(&state.db, round2.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.delivery_state, "queued");
        let inbox: (i64, i64, String) = sqlx::query_as(
            "SELECT review_id, round_id, payload FROM conversation_inbox
             WHERE delivery_key = ?",
        )
        .bind(&round1.delivery_key)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(inbox, (envelope.id, round1.id, round1.message.clone()));
        assert!(inbox.2.contains("Code review round 1 on changes"));
        let rounds_in_inbox: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM conversation_inbox WHERE review_id = ?")
                .bind(envelope.id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(rounds_in_inbox, 1);

        // The second sweep picks up round 2 now that round 1 is delivered.
        drain_with_timeout(&state, Duration::from_millis(50))
            .await
            .unwrap();
        let delivered = review::get_round(&state.db, round2.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.delivery_state, "delivered");
        let (round_id, _): (i64, i64) = sqlx::query_as(
            "SELECT round_id, review_id FROM conversation_inbox WHERE delivery_key = ?",
        )
        .bind(&round2.delivery_key)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(round_id, round2.id);
        let rounds_in_inbox: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM conversation_inbox WHERE review_id = ?")
                .bind(envelope.id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(rounds_in_inbox, 2);
        // Each enqueued round woke the ACP task at least once (the delivery
        // path and the protected-inbox sweep both notify best-effort).
        assert!(wakes.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn a_crashed_delivery_lease_does_not_starve_later_rounds() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let branch = weaver_core::branch::upsert(&db, "/repo", "weaver/round-crash", "main")
            .await
            .unwrap();
        acp_session(&db, &branch.id, "acp-fifo", "running").await;
        let (_, round1, round2) = submit_two_rounds(&db, &branch.id).await;

        // A worker claims round 1 and dies mid-flight: the round is left
        // `delivering` with a lease that expires without a verdict.
        review::claim_round_delivery(&db, round1.id)
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "UPDATE review_rounds SET lease_expires_at = '1970-01-01T00:00:00.000Z'
             WHERE id = ?",
        )
        .bind(round1.id)
        .execute(&db)
        .await
        .unwrap();

        let state = test_state(db.clone());
        let wakes = Arc::new(AtomicUsize::new(0));
        state
            .acp
            .register_review_wake_probe("acp-fifo", true, Arc::clone(&wakes));

        drain_with_timeout(&state, Duration::from_millis(50))
            .await
            .unwrap();

        // The sweep reclaimed round 1 and delivered it; round 2 waited
        // strictly behind it.
        let delivered = review::get_round(&state.db, round1.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.delivery_state, "delivered");
        let queued = review::get_round(&state.db, round2.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.delivery_state, "queued");
        let inbox: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM conversation_inbox WHERE round_id = ?")
                .bind(round1.id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(inbox, 1);

        // The next sweep picks up round 2.
        drain_with_timeout(&state, Duration::from_millis(50))
            .await
            .unwrap();
        let delivered = review::get_round(&state.db, round2.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.delivery_state, "delivered");
    }

    #[tokio::test]
    async fn an_offline_branch_keeps_its_round_queued_with_zero_attempts() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let branch = weaver_core::branch::upsert(&db, "/repo", "weaver/round-offline", "main")
            .await
            .unwrap();
        // No session row at all: the branch has no live conversation.
        let (_, round1, round2) = submit_two_rounds(&db, &branch.id).await;

        let state = test_state(db.clone());
        for _ in 0..2 {
            drain_with_timeout(&state, Duration::from_millis(50))
                .await
                .unwrap();
        }
        for round in [&round1, &round2] {
            let fresh = review::get_round(&state.db, round.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fresh.delivery_state, "queued");
            assert_eq!(fresh.attempts, 0, "an offline branch burns no attempts");
        }
        let inbox: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM conversation_inbox WHERE review_id = ?")
                .bind(round1.review_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(inbox, 0);
    }

    #[tokio::test]
    async fn wedged_acp_wake_does_not_block_later_branches() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut branches = vec![
            weaver_core::branch::upsert(&db, "/repo", "a-wedged", "main")
                .await
                .unwrap(),
            weaver_core::branch::upsert(&db, "/repo", "b-ready", "main")
                .await
                .unwrap(),
        ];
        branches.sort_by(|left, right| left.id.cmp(&right.id));
        for (index, branch) in branches.into_iter().enumerate() {
            let (session_id, key) = if index == 0 {
                ("acp-wedged", "review:wedged")
            } else {
                ("acp-ready", "review:ready")
            };
            let review_id = index as i64 + 1;
            sqlx::query(
                "INSERT INTO sessions
                    (id, branch_id, work_dir, term_session, status, protocol)
                 VALUES (?, ?, '/repo', ?, 'running', 'acp')",
            )
            .bind(session_id)
            .bind(&branch.id)
            .bind(session_id)
            .execute(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO reviews
                    (id, repo_root, branch_id, session_id, subject_kind, subject_id,
                     subject_key, subject_label, created_by)
                 VALUES (?, '/repo', ?, ?, 'artifact', ?, 'design', 'design', 'alice')",
            )
            .bind(review_id)
            .bind(&branch.id)
            .bind(session_id)
            .bind(review_id.to_string())
            .execute(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO conversation_inbox
                    (delivery_key, review_id, branch_id, preferred_session_id, payload)
                 VALUES (?, ?, ?, ?, 'immutable')",
            )
            .bind(key)
            .bind(review_id)
            .bind(&branch.id)
            .bind(session_id)
            .execute(&db)
            .await
            .unwrap();
        }
        let state = test_state(db);
        let wedged_wakes = Arc::new(AtomicUsize::new(0));
        let ready_wakes = Arc::new(AtomicUsize::new(0));
        state
            .acp
            .register_review_wake_probe("acp-wedged", false, Arc::clone(&wedged_wakes));
        state
            .acp
            .register_review_wake_probe("acp-ready", true, Arc::clone(&ready_wakes));

        drain_with_timeout(&state, Duration::from_millis(10))
            .await
            .unwrap();

        assert_eq!(wedged_wakes.load(Ordering::SeqCst), 1);
        assert_eq!(
            ready_wakes.load(Ordering::SeqCst),
            1,
            "the sweep must continue after the bounded wake times out"
        );
    }
}
