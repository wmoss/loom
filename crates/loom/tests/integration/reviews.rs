//! Process-boundary journeys for the code-review envelope.
//!
//! Pure draft, identity, lease, round-message, and concurrency behavior
//! belongs in `weaver_core::review` and `loom_deliver::review_delivery` unit
//! tests. These retain the wiring boundaries: the REST contract, scope lenses
//! over one envelope, anchor validation against real git snapshots, the
//! human/session permission split, delivery queueing into a real terminal,
//! and the operator preference.

use anyhow::Result as InvokeResult;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use reqwest::StatusCode;
use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};
use std::time::Duration;
use weaver_api::operations::{artifacts, preferences, reviews, sessions};
use weaver_api::{
    ArtifactTextAnchorDto, ChangeAnchorInputDto, ChangeScopeDto, ChangeSideDto,
    CommentAnchorInputDto, ReviewAuthorRoleDto, ReviewDto, ReviewSubjectKindDto,
    ReviewThreadKindDto,
};

use super::fixtures::TestServer;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

async fn insert_session(ts: &TestServer, id: &str) -> weaver_api::SessionView {
    let branch =
        weaver_core::branch::upsert(&ts.state.db, &ts.cwd(), &format!("weaver/{id}"), "main")
            .await
            .unwrap();
    loom::session::insert(
        &ts.state.db,
        &loom::session::NewSession {
            id: id.to_string(),
            branch_id: branch.id.clone(),
            work_dir: ts.cwd(),
            term_session: format!("weaver-{id}"),
            agent_kind: "shell".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "orphaned".to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: None,
            created_by: Some("rjpower".to_string()),
            protocol: "terminal".to_string(),
            origin: "user".to_string(),
            class: "interactive".to_string(),
            tracking_issue_id: None,
        },
    )
    .await
    .unwrap();
    ts.client
        .invoke::<sessions::get::Op>(&sessions::get::Input {
            session: id.to_string(),
        })
        .await
        .unwrap()
}

fn git(ts: &TestServer, args: &[&str]) -> String {
    super::fixtures::sh(ts.repo_path(), "git", args);
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(ts.repo_path())
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_file(ts: &TestServer, path: &str, content: &str) {
    let full = ts.repo_path().join(path);
    std::fs::create_dir_all(full.parent().expect("parent dir")).unwrap();
    std::fs::write(full, content).unwrap();
}

fn path_bytes(path: &str) -> String {
    URL_SAFE_NO_PAD.encode(path.as_bytes())
}

fn lines_hash(lines: &[&str]) -> String {
    hex::encode(Sha256::digest(lines.join("\n").as_bytes()))
}

/// A change anchor input the server must re-derive from the real snapshot.
fn anchor_input(
    scope: ChangeScopeDto,
    path: &str,
    side: ChangeSideDto,
    start_line: u32,
    end_line: u32,
    lines: &[&str],
) -> ChangeAnchorInputDto {
    ChangeAnchorInputDto {
        scope,
        path_bytes: path_bytes(path),
        side,
        start_line,
        end_line,
        expected_text_hash: lines_hash(lines),
    }
}

fn document_anchor(quote: &str, prefix: &str, suffix: &str) -> ArtifactTextAnchorDto {
    ArtifactTextAnchorDto {
        quote: quote.to_string(),
        prefix: prefix.to_string(),
        suffix: suffix.to_string(),
        block_index: Some(1),
    }
}

fn create_changes_review(session: &str) -> reviews::create::Input {
    reviews::create::Input {
        session: session.to_string(),
        subject_kind: ReviewSubjectKindDto::Changes,
        subject_key: "changes".to_string(),
    }
}

fn create_artifact_review(session: &str, artifact: &str) -> reviews::create::Input {
    reviews::create::Input {
        session: session.to_string(),
        subject_kind: ReviewSubjectKindDto::Artifact,
        subject_key: artifact.to_string(),
    }
}

async fn add_comment(
    ts: &TestServer,
    review_id: i64,
    revision: i64,
    anchor: CommentAnchorInputDto,
    body: &str,
) -> InvokeResult<ReviewDto> {
    let is_document = matches!(anchor, CommentAnchorInputDto::Document(_));
    ts.client
        .invoke::<reviews::comments::create::Op>(&reviews::comments::create::Input {
            id: review_id,
            expected_revision: revision,
            anchor,
            subject_version: is_document.then(|| "1".to_string()),
            body: body.to_string(),
        })
        .await
}

async fn list_reviews(
    ts: &TestServer,
    session: &str,
    kind: ReviewSubjectKindDto,
    key: &str,
) -> Vec<ReviewDto> {
    ts.client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: kind,
            subject_key: key.to_string(),
            session: session.to_string(),
        })
        .await
        .unwrap()
}

async fn own_changes_review(ts: &TestServer, session: &str, owner: &str) -> ReviewDto {
    list_reviews(ts, session, ReviewSubjectKindDto::Changes, "changes")
        .await
        .into_iter()
        .find(|review| review.created_by == owner)
        .expect("the operator's own changes review")
}

async fn seed_artifact(ts: &TestServer, session: &weaver_api::SessionView, name: &str) {
    ts.client
        .invoke::<artifacts::write::Op>(&artifacts::write::Input {
            name: name.to_string(),
            content: "# Notes\n\nAlpha beta gamma.\n".to_string(),
            title: Some("Notes".to_string()),
            kind: Some("markdown".to_string()),
            base_rev: None,
            repo: false,
            branch: session.branch.id.to_string(),
        })
        .await
        .unwrap();
}

fn client_with(token: &str, addr: &std::net::SocketAddr) -> weaver_api::Client {
    weaver_api::Client::new(format!("http://{addr}")).with_token(Some(token.to_string()))
}

async fn session_credential(
    ts: &TestServer,
    session: &weaver_api::SessionView,
) -> (weaver_api::Client, String) {
    let token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        &session.id,
        &session.branch.id,
    )
    .await
    .unwrap();
    (client_with(&token, &ts.addr), token)
}

/// A session credential whose restricted policy grants exactly `groups`. The
/// session row carries the policy the way a restricted launch stamps it, so
/// the credential keeps exactly its launch-time capabilities.
async fn restricted_session_credential(
    ts: &TestServer,
    session: &weaver_api::SessionView,
    groups: &[&str],
) -> (weaver_api::Client, String) {
    let snapshot = loom::mcp::resolve_access(
        &ts.state.db,
        &weaver_api::McpAccess {
            mode: "groups".to_string(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
        },
    )
    .await
    .unwrap();
    let policy = serde_json::to_string(&snapshot).unwrap();
    sqlx::query("UPDATE sessions SET policy_restricted = 1, policy_mcp_access = ? WHERE id = ?")
        .bind(&policy)
        .bind(&session.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let token = loom::auth::create_session_token_with_policy(
        &ts.state.db,
        Some("rjpower"),
        &session.id,
        &session.branch.id,
        true,
        &policy,
    )
    .await
    .unwrap();
    (client_with(&token, &ts.addr), token)
}

async fn human_credential(ts: &TestServer, username: &str) -> (weaver_api::Client, String) {
    loom::auth::add_user(
        &ts.state.db,
        username,
        None,
        None,
        None,
        loom::auth::UserRole::Admin,
    )
    .await
    .unwrap();
    let (token, _) = loom::auth::create_token(&ts.state.db, username, "review", None)
        .await
        .unwrap();
    (client_with(&token, &ts.addr), token)
}

async fn post(ts: &TestServer, path: &str, token: Option<&str>, body: Value) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .post(format!("http://{}/api/{path}", ts.addr))
        .json(&body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().await.unwrap()
}

// ---------------------------------------------------------------------------
// A session worktree with committed and unstaged work
// ---------------------------------------------------------------------------

const LIB_ONE: &[&str] = &[
    "one 1", "one 2", "one 3", "one 4", "one 5", "one 6", "one 7", "one 8", "one 9", "one 10",
];
const LIB_TWO: &[&str] = &[
    "two 11", "two 12", "two 13", "two 14", "two 15", "two 16", "two 17", "two 18", "two 19",
    "two 20",
];
const LIB_UNSTAGED: &[&str] = &["unstaged 21", "unstaged 22", "unstaged 23"];

fn lib_lines() -> Vec<String> {
    LIB_ONE
        .iter()
        .chain(LIB_TWO)
        .chain(LIB_UNSTAGED)
        .map(|line| line.to_string())
        .collect()
}

fn lib_file(lines: &[String]) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// A session whose worktree carries: two commits over `main` (adding
/// `src/lib.rs` in two steps) and one unstaged edit.
async fn changes_session(ts: &TestServer, id: &str) -> (weaver_api::SessionView, String) {
    git(ts, &["switch", "-c", &format!("weaver/{id}")]);
    write_file(ts, "src/lib.rs", &lib_file(&lib_lines()[..10]));
    git(ts, &["add", "."]);
    git(ts, &["commit", "-m", "add lib part one"]);
    write_file(ts, "src/lib.rs", &lib_file(&lib_lines()[..20]));
    git(ts, &["add", "."]);
    git(ts, &["commit", "-m", "add lib part two"]);
    let head = git(ts, &["rev-parse", "HEAD"]);
    write_file(ts, "src/lib.rs", &lib_file(&lib_lines()));
    write_file(ts, "notes-untracked.txt", "untracked\n");
    let session = insert_session(ts, id).await;
    (session, head)
}

// ---------------------------------------------------------------------------
// One envelope across every scope; multi-round submit; conflicts; discard
// ---------------------------------------------------------------------------

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_envelope_across_scopes_with_multi_round_submit_and_conflicts() {
    let ts = TestServer::start().await;
    let (session, head) = changes_session(&ts, "scopes").await;

    // The subject is scope-agnostic: creating from every lens returns the
    // same envelope, and words drafted under each compose onto it.
    let all = ts
        .client
        .invoke::<reviews::create::Op>(&create_changes_review(&session.id))
        .await
        .unwrap();
    let owner = all.created_by.clone();
    let again = ts
        .client
        .invoke::<reviews::create::Op>(&create_changes_review(&session.id))
        .await
        .unwrap();
    assert_eq!(all.id, again.id, "one envelope per reviewer and subject");
    assert_eq!(all.subject.id, session.branch.id);
    assert_eq!(all.subject.key, "changes");

    // One word per scope: all-changes, one commit's own changes (on a line
    // far outside that commit's -U3 hunk), and the unstaged edit.
    let mut review = add_comment(
        &ts,
        all.id,
        all.revision,
        CommentAnchorInputDto::Change(anchor_input(
            ChangeScopeDto::All,
            "src/lib.rs",
            ChangeSideDto::New,
            5,
            5,
            &["one 5"],
        )),
        "all-scope word",
    )
    .await
    .unwrap();
    review = add_comment(
        &ts,
        review.id,
        review.revision,
        CommentAnchorInputDto::Change(anchor_input(
            ChangeScopeDto::Commit { sha: head.clone() },
            "src/lib.rs",
            ChangeSideDto::New,
            3,
            3,
            &["one 3"],
        )),
        "commit-scope word on a context line outside the hunk",
    )
    .await
    .unwrap();
    review = add_comment(
        &ts,
        review.id,
        review.revision,
        CommentAnchorInputDto::Change(anchor_input(
            ChangeScopeDto::Unstaged,
            "src/lib.rs",
            ChangeSideDto::New,
            22,
            22,
            &["unstaged 22"],
        )),
        "unstaged-scope word",
    )
    .await
    .unwrap();
    assert_eq!(review.pending_count, 3);
    assert_eq!(review.threads.len(), 3);
    assert_eq!(review.threads[0].scope, "all");
    assert_eq!(review.threads[1].scope, format!("commit:{head}"));
    assert!(review.threads[1].snapshot_label.starts_with("commit "));
    assert_eq!(review.threads[2].scope, "unstaged");
    // The exact message the next submit would deliver names all three words.
    for word in ["all-scope word", "unstaged-scope word", "outside the hunk"] {
        assert!(review.pending_message.contains(word), "missing {word}");
    }
    assert!(review.pending_message.contains("Code review round 1"));

    // An optimistic-concurrency refusal carries the fresh review back.
    let conflict = post(
        &ts,
        "reviews/comments/create",
        None,
        json!({
            "id": review.id,
            "expected_revision": 1,
            "anchor": {"kind": "change", "scope": {"kind": "all"},
                       "path_bytes": path_bytes("src/lib.rs"), "side": "new",
                       "start_line": 1, "end_line": 1,
                       "expected_text_hash": lines_hash(&["one 1"])},
            "body": "raced word",
        }),
    )
    .await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let conflict: Value = conflict.json().await.unwrap();
    assert_eq!(
        conflict["details"]["review"]["id"], review.id,
        "the 409 must return the fresh review under details.review"
    );
    assert_eq!(conflict["details"]["review"]["revision"], review.revision);

    // A pending overall note joins the same envelope from any scope.
    let review = ts
        .client
        .invoke::<reviews::update_note::Op>(&reviews::update_note::Input {
            id: review.id,
            expected_revision: review.revision,
            note: "Overall: solid shape, three follow-ups.".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(review.pending_count, 4);

    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: review.id,
            expected_revision: review.revision,
        })
        .await
        .unwrap();
    assert_eq!(submitted.rounds.len(), 1);
    assert_eq!(submitted.pending_count, 0);
    assert_eq!(submitted.pending_note, "");
    assert_eq!(submitted.threads.len(), 4);
    assert_eq!(submitted.threads[3].kind, ReviewThreadKindDto::Overall);
    assert!(submitted.rounds[0].message.contains("Overall note [id #"));
    for word in ["all-scope word", "outside the hunk", "unstaged-scope word"] {
        assert!(submitted.rounds[0].message.contains(word));
    }

    // A resubmit with nothing pending is a harmless read: no new round, no
    // revision change, no duplicate delivery.
    let noop = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: submitted.id,
            expected_revision: submitted.revision,
        })
        .await
        .unwrap();
    assert_eq!(noop.rounds.len(), 1);
    assert_eq!(noop.revision, submitted.revision);

    // Follow-up words become a second round on the same envelope.
    let delivered_thread = submitted
        .threads
        .iter()
        .find(|thread| thread.body == "all-scope word")
        .unwrap()
        .clone();
    let followup = ts
        .client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            id: submitted.id,
            comment_id: delivered_thread.id,
            expected_revision: Some(submitted.revision),
            body: "And this too.".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(followup.pending_count, 1);
    let thread = followup
        .threads
        .iter()
        .find(|t| t.id == delivered_thread.id)
        .unwrap();
    let reply = &thread.replies[0];
    assert_eq!(reply.author_role, ReviewAuthorRoleDto::Reviewer);
    assert!(
        reply.round_id.is_none(),
        "a reviewer reply queues as pending"
    );

    // A pending reviewer reply is editable and deletable until the batch
    // freezes it.
    let edited = ts
        .client
        .invoke::<reviews::replies::update::Op>(&reviews::replies::update::Input {
            id: followup.id,
            reply_id: reply.id,
            expected_revision: followup.revision,
            body: "And this too, revised.".to_string(),
        })
        .await
        .unwrap();
    let thread = edited
        .threads
        .iter()
        .find(|t| t.id == delivered_thread.id)
        .unwrap();
    assert_eq!(thread.replies[0].body, "And this too, revised.");

    let deleted = ts
        .client
        .invoke::<reviews::replies::delete::Op>(&reviews::replies::delete::Input {
            id: edited.id,
            reply_id: reply.id,
            expected_revision: edited.revision,
        })
        .await
        .unwrap();
    let thread = deleted
        .threads
        .iter()
        .find(|t| t.id == delivered_thread.id)
        .unwrap();
    assert!(thread.replies.is_empty(), "a pending reply is deletable");
    assert_eq!(deleted.pending_count, 0);

    // Round 2 carries a fresh note and a now-frozen reply together.
    let queued_again = ts
        .client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            id: deleted.id,
            comment_id: delivered_thread.id,
            expected_revision: Some(deleted.revision),
            body: "Frozen with round two.".to_string(),
        })
        .await
        .unwrap();
    let noted = ts
        .client
        .invoke::<reviews::update_note::Op>(&reviews::update_note::Input {
            id: queued_again.id,
            expected_revision: queued_again.revision,
            note: "Second note.".to_string(),
        })
        .await
        .unwrap();
    let round2 = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: noted.id,
            expected_revision: noted.revision,
        })
        .await
        .unwrap();
    assert_eq!(round2.rounds.len(), 2);
    assert!(round2.rounds[1].message.contains("Second note."));
    assert!(round2.rounds[1].message.contains("Frozen with round two."));
    let thread = round2
        .threads
        .iter()
        .find(|t| t.id == delivered_thread.id)
        .unwrap();
    assert!(
        thread.replies[0].round_id.is_some(),
        "submit freezes the batch's replies"
    );

    // Delivered words are immutable history.
    let frozen_reply = ts
        .client
        .invoke::<reviews::replies::update::Op>(&reviews::replies::update::Input {
            id: round2.id,
            reply_id: thread.replies[0].id,
            expected_revision: round2.revision,
            body: "cannot rewrite history".to_string(),
        })
        .await;
    assert!(frozen_reply.is_err(), "a delivered reply must be immutable");
    let frozen_comment = ts
        .client
        .invoke::<reviews::comments::delete::Op>(&reviews::comments::delete::Input {
            id: round2.id,
            comment_id: delivered_thread.id,
            expected_revision: round2.revision,
        })
        .await;
    assert!(frozen_comment.is_err(), "a delivered comment is history");

    // Discard on a review with delivered rounds clears only pending words
    // and keeps the envelope; on a never-submitted draft it removes the row.
    seed_artifact(&ts, &session, "notes").await;
    let fresh = ts
        .client
        .invoke::<reviews::create::Op>(&create_artifact_review(&session.id, "notes"))
        .await
        .unwrap();
    let fresh = add_comment(
        &ts,
        fresh.id,
        fresh.revision,
        CommentAnchorInputDto::Document(document_anchor("beta", "Alpha ", " gamma")),
        "note word",
    )
    .await
    .unwrap();
    let discarded = ts
        .client
        .invoke::<reviews::discard::Op>(&reviews::discard::Input {
            id: fresh.id,
            expected_revision: fresh.revision,
        })
        .await
        .unwrap();
    assert!(discarded.discarded, "a never-submitted draft is deleted");
    assert!(
        list_reviews(&ts, &session.id, ReviewSubjectKindDto::Artifact, "notes")
            .await
            .is_empty()
    );

    let open = ts
        .client
        .invoke::<reviews::update_note::Op>(&reviews::update_note::Input {
            id: round2.id,
            expected_revision: round2.revision,
            note: "Pending words to discard.".to_string(),
        })
        .await
        .unwrap();
    let kept = ts
        .client
        .invoke::<reviews::discard::Op>(&reviews::discard::Input {
            id: open.id,
            expected_revision: open.revision,
        })
        .await
        .unwrap();
    assert!(!kept.discarded, "an open review's history stays");
    let after = own_changes_review(&ts, &session.id, &owner).await;
    assert_eq!(after.rounds.len(), 2);
    assert_eq!(after.pending_count, 0);
}

// ---------------------------------------------------------------------------
// Single-file anchor validation, staleness, and the body-edit refresh
// ---------------------------------------------------------------------------

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anchor_validation_is_per_file_and_staleness_is_content_keyed() {
    let ts = TestServer::start().await;
    let (session, _head) = changes_session(&ts, "anchors").await;

    let review = ts
        .client
        .invoke::<reviews::create::Op>(&create_changes_review(&session.id))
        .await
        .unwrap();
    let owner = review.created_by.clone();

    // A hash that does not match what the snapshot holds is rejected before
    // anything is stored.
    let mismatch = add_comment(
        &ts,
        review.id,
        review.revision,
        CommentAnchorInputDto::Change(anchor_input(
            ChangeScopeDto::All,
            "src/lib.rs",
            ChangeSideDto::New,
            5,
            5,
            &["one 5 tampered"],
        )),
        "hash mismatch",
    )
    .await;
    let err = mismatch.unwrap_err().to_string();
    assert!(
        err.contains("anchored lines changed"),
        "a text-hash mismatch must be rejected, got: {err}"
    );

    // Editing an unrelated file never blocks commenting on this one: the
    // validation reads only the target file.
    write_file(&ts, "notes-untracked.txt", "edited elsewhere\n");
    let review = add_comment(
        &ts,
        review.id,
        review.revision,
        CommentAnchorInputDto::Change(anchor_input(
            ChangeScopeDto::All,
            "src/lib.rs",
            ChangeSideDto::New,
            5,
            5,
            &["one 5"],
        )),
        "anchored to one 5",
    )
    .await
    .unwrap();
    assert_eq!(review.threads.len(), 1);

    // Content drift on the anchored line marks the comment stale — content
    // keyed, never revision keyed — without moving or hiding it.
    let mut drifted = lib_lines();
    drifted[4] = "one 5 EDITED".to_string();
    write_file(&ts, "src/lib.rs", &lib_file(&drifted));
    let review = own_changes_review(&ts, &session.id, &owner).await;
    assert!(
        review.threads[0].is_stale,
        "the edited line must read as stale"
    );
    assert_eq!(review.threads[0].body, "anchored to one 5");

    // Saving a body edit re-accepts the anchor where it sits: the recorded
    // text is refreshed to what currently renders, and the badge clears.
    let review = ts
        .client
        .invoke::<reviews::comments::update::Op>(&reviews::comments::update::Input {
            id: review.id,
            comment_id: review.threads[0].id,
            expected_revision: review.revision,
            body: Some("anchored to one 5, re-read".to_string()),
            anchor: None,
            subject_version: None,
            refresh_anchor_input: None,
        })
        .await
        .unwrap();
    let thread = &review.threads[0];
    assert!(!thread.is_stale, "the body edit must re-accept the anchor");
    let Some(weaver_api::ReviewAnchorDto::Change(anchor)) = &thread.anchor else {
        panic!("the change anchor must survive the refresh");
    };
    assert_eq!(anchor.selected, vec!["one 5 EDITED".to_string()]);

    // A comment whose file left the worktree persists — unplaceable and
    // stale, never deleted — and its body edit goes through without
    // inventing a range for it.
    write_file(&ts, "gone.md", "temporary\n");
    let review = add_comment(
        &ts,
        review.id,
        review.revision,
        CommentAnchorInputDto::Change(anchor_input(
            ChangeScopeDto::All,
            "gone.md",
            ChangeSideDto::New,
            1,
            1,
            &["temporary"],
        )),
        "on a doomed file",
    )
    .await
    .unwrap();
    let doomed_id = review
        .threads
        .iter()
        .find(|thread| thread.body == "on a doomed file")
        .unwrap()
        .id;
    std::fs::remove_file(ts.repo_path().join("gone.md")).unwrap();
    let review = own_changes_review(&ts, &session.id, &owner).await;
    let doomed = review.threads.iter().find(|t| t.id == doomed_id).unwrap();
    assert!(doomed.is_stale, "a vanished file reads as stale");
    let review = ts
        .client
        .invoke::<reviews::comments::update::Op>(&reviews::comments::update::Input {
            id: review.id,
            comment_id: doomed_id,
            expected_revision: review.revision,
            body: Some("still applies, wherever".to_string()),
            anchor: None,
            subject_version: None,
            refresh_anchor_input: None,
        })
        .await
        .unwrap();
    let doomed = review.threads.iter().find(|t| t.id == doomed_id).unwrap();
    assert_eq!(doomed.body, "still applies, wherever");
    assert!(doomed.is_stale, "no range was invented for a vanished file");

    // An explicit re-anchor moves a pending comment to fresh content.
    let reanchored = ts
        .client
        .invoke::<reviews::comments::update::Op>(&reviews::comments::update::Input {
            id: review.id,
            comment_id: doomed_id,
            expected_revision: review.revision,
            body: None,
            anchor: Some(CommentAnchorInputDto::Change(anchor_input(
                ChangeScopeDto::All,
                "src/lib.rs",
                ChangeSideDto::New,
                7,
                7,
                &["one 7"],
            ))),
            subject_version: None,
            refresh_anchor_input: None,
        })
        .await
        .unwrap();
    let moved = reanchored
        .threads
        .iter()
        .find(|t| t.id == doomed_id)
        .unwrap();
    assert!(!moved.is_stale, "re-anchoring clears the badge");
    let Some(weaver_api::ReviewAnchorDto::Change(anchor)) = &moved.anchor else {
        panic!("re-anchored comment keeps a change anchor");
    };
    assert_eq!(anchor.start_line, 7);
    assert_eq!(anchor.selected, vec!["one 7".to_string()]);
}

// ---------------------------------------------------------------------------
// Peers, sessions, and the permission boundary
// ---------------------------------------------------------------------------

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_and_sessions_hold_their_own_halves_of_the_loop() {
    let ts = TestServer::start().await;
    let (session, _head) = changes_session(&ts, "perms").await;
    seed_artifact(&ts, &session, "notes").await;

    // The reviewer drafts privately: neither the reviewed session nor a peer
    // operator may see a word of it.
    let draft = ts
        .client
        .invoke::<reviews::create::Op>(&create_artifact_review(&session.id, "notes"))
        .await
        .unwrap();
    let draft = add_comment(
        &ts,
        draft.id,
        draft.revision,
        CommentAnchorInputDto::Document(document_anchor("beta", "Alpha ", " gamma")),
        "private until submitted",
    )
    .await
    .unwrap();
    assert_eq!(draft.pending_count, 1);

    let (session_client, session_token) = session_credential(&ts, &session).await;
    let session_list = session_client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Artifact,
            subject_key: "notes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert!(
        session_list.is_empty(),
        "the reviewed session must not see the reviewer's pending draft"
    );

    let (bob, _bob_token) = human_credential(&ts, "bob-reviewer").await;
    let bob_list = bob
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Artifact,
            subject_key: "notes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert!(
        bob_list.is_empty(),
        "a peer must not see another operator's pending draft"
    );

    // Session credentials cannot reach the reviewer's operations at all.
    for (path, body) in [
        (
            "reviews/comments/create",
            json!({
                "id": draft.id, "expected_revision": draft.revision,
                "anchor": {"kind": "document", "quote": "beta",
                            "prefix": "Alpha ", "suffix": " gamma"},
                "subject_version": "1", "body": "agent words"
            }),
        ),
        (
            "reviews/comments/delete",
            json!({"id": draft.id, "comment_id": draft.threads[0].id,
                    "expected_revision": draft.revision}),
        ),
        (
            "reviews/comments/resolve",
            json!({"id": draft.id, "comment_id": draft.threads[0].id, "resolved": true}),
        ),
        (
            "reviews/submit",
            json!({"id": draft.id, "expected_revision": draft.revision}),
        ),
        (
            "reviews/update_note",
            json!({"id": draft.id, "expected_revision": draft.revision, "note": "x"}),
        ),
    ] {
        let denied = post(&ts, path, Some(&session_token), body).await;
        assert_eq!(
            denied.status(),
            StatusCode::FORBIDDEN,
            "the session credential must not reach {path}"
        );
    }

    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: draft.revision,
        })
        .await
        .unwrap();

    // The session now sees the delivered review in full — complete anchor,
    // thread state — and can reply by id; its reply is visible immediately
    // and immutable from creation.
    let session_list = session_client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Artifact,
            subject_key: "notes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(session_list.len(), 1);
    assert_eq!(session_list[0].id, submitted.id);
    assert_eq!(session_list[0].pending_count, 0);
    assert_eq!(session_list[0].pending_note, "");
    assert_eq!(session_list[0].pending_message, "");
    let thread_id = session_list[0].threads[0].id;
    let answered = session_client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            id: submitted.id,
            comment_id: thread_id,
            expected_revision: None,
            body: "Fixed in the follow-up commit.".to_string(),
        })
        .await
        .unwrap();
    let thread = answered.threads.iter().find(|t| t.id == thread_id).unwrap();
    assert_eq!(thread.replies.len(), 1);
    assert_eq!(thread.replies[0].author_role, ReviewAuthorRoleDto::Session);
    assert!(thread.replies[0].round_id.is_none());
    assert_eq!(thread.replies[0].body, "Fixed in the follow-up commit.");
    // A session reply never moves the reviewer's draft revision, so it can
    // never cause a spurious 409 on the reviewer's next word.
    assert_eq!(answered.revision, submitted.revision);

    // A peer human may resolve and reopen any delivered thread — also
    // without bumping the reviewer's draft revision.
    let bob_list = bob
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Artifact,
            subject_key: "notes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(bob_list.len(), 1, "submitted reviews are public");
    let resolved = bob
        .invoke::<reviews::comments::resolve::Op>(&reviews::comments::resolve::Input {
            id: submitted.id,
            comment_id: thread_id,
            resolved: true,
        })
        .await
        .unwrap();
    assert!(
        resolved
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .unwrap()
            .resolved
    );
    assert_eq!(
        resolved.revision, submitted.revision,
        "resolution never conflicts with the reviewer's draft"
    );

    // Any reply on a resolved thread reopens it, whichever side replies.
    let reopened_by_session = session_client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            id: submitted.id,
            comment_id: thread_id,
            expected_revision: None,
            body: "This reopens the thread.".to_string(),
        })
        .await
        .unwrap();
    let thread = reopened_by_session
        .threads
        .iter()
        .find(|t| t.id == thread_id)
        .unwrap();
    assert!(
        !thread.resolved,
        "a session reply must reopen a resolved thread"
    );

    // A restricted session without the review grants can neither read nor
    // reply; with exactly the review group it can do both and nothing more.
    let (_restricted_bare, bare_token) =
        restricted_session_credential(&ts, &session, &["github"]).await;
    let denied_read = post(
        &ts,
        "reviews/list",
        Some(&bare_token),
        json!({
            "subject_kind": "artifact", "subject_key": "notes",
            "session": session.id
        }),
    )
    .await;
    assert_eq!(denied_read.status(), StatusCode::FORBIDDEN);
    let denied_reply = post(
        &ts,
        "reviews/comments/reply",
        Some(&bare_token),
        json!({"id": submitted.id, "comment_id": thread_id, "body": "not granted"}),
    )
    .await;
    assert_eq!(denied_reply.status(), StatusCode::FORBIDDEN);

    let (restricted_review, review_token) =
        restricted_session_credential(&ts, &session, &["review"]).await;
    let granted = restricted_review
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Artifact,
            subject_key: "notes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(granted.len(), 1);
    restricted_review
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            id: submitted.id,
            comment_id: thread_id,
            expected_revision: None,
            body: "Granted reply.".to_string(),
        })
        .await
        .unwrap();
    let still_denied = post(
        &ts,
        "reviews/submit",
        Some(&review_token),
        json!({"id": submitted.id, "expected_revision": granted[0].revision}),
    )
    .await;
    assert_eq!(
        still_denied.status(),
        StatusCode::FORBIDDEN,
        "the review grants confer read and reply only"
    );
}

// ---------------------------------------------------------------------------
// FIFO delivery behind a failed round, retried by any operator
// ---------------------------------------------------------------------------

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rounds_deliver_in_fifo_order_and_a_failed_round_retries() {
    let ts = TestServer::start().await;
    let session = ts
        .client
        .invoke::<sessions::launch::Op>(&sessions::launch::Input {
            goal: Some("review delivery target".to_string()),
            cwd: ts.cwd(),
            agent: Some("shell".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    seed_artifact(&ts, &session, "notes").await;

    // Take the terminal offline: rounds queue honestly behind it.
    let original_terminal: String =
        sqlx::query_scalar("SELECT term_session FROM sessions WHERE id = ?")
            .bind(&session.id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE sessions SET term_session = 'missing-review-terminal', status = 'orphaned' \
         WHERE id = ?",
    )
    .bind(&session.id)
    .execute(&ts.state.db)
    .await
    .unwrap();

    let review = ts
        .client
        .invoke::<reviews::create::Op>(&create_artifact_review(&session.id, "notes"))
        .await
        .unwrap();
    let round1 = add_comment(
        &ts,
        review.id,
        review.revision,
        CommentAnchorInputDto::Document(document_anchor("beta", "Alpha ", " gamma")),
        "round one word",
    )
    .await
    .unwrap();
    let round1 = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: round1.id,
            expected_revision: round1.revision,
        })
        .await
        .unwrap();
    assert_eq!(round1.rounds[0].delivery_state, "queued");
    // The reviewer can keep drafting immediately and submit round 2 while
    // round 1 is still queued.
    let round2 = add_comment(
        &ts,
        round1.id,
        round1.revision,
        CommentAnchorInputDto::Document(document_anchor("gamma", "beta ", ".\n")),
        "round two word",
    )
    .await
    .unwrap();
    let round2 = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: round2.id,
            expected_revision: round2.revision,
        })
        .await
        .unwrap();
    assert_eq!(round2.rounds.len(), 2);
    assert_eq!(round2.rounds[1].delivery_state, "queued");

    // A failed earlier round blocks the later one: the sweep delivers
    // nothing while round 1 is parked as failed.
    sqlx::query(
        "UPDATE review_rounds SET delivery_state = 'failed', delivery_error = 'simulated crash' \
         WHERE review_id = ? AND round_number = 1",
    )
    .bind(round1.id)
    .execute(&ts.state.db)
    .await
    .unwrap();
    loom::review_delivery::drain(&ts.state).await.unwrap();
    let states: Vec<(i64, String)> = sqlx::query_as(
        "SELECT round_number, delivery_state FROM review_rounds \
         WHERE review_id = ? ORDER BY round_number",
    )
    .bind(round1.id)
    .fetch_all(&ts.state.db)
    .await
    .unwrap();
    assert_eq!(
        states,
        vec![(1, "failed".to_string()), (2, "queued".to_string())],
        "a failed round must hold back every later round"
    );

    // Any operator's retry resets the failed round; the sweep then delivers
    // both rounds in strict FIFO order.
    sqlx::query("UPDATE sessions SET term_session = ?, status = 'running' WHERE id = ?")
        .bind(&original_terminal)
        .bind(&session.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let (bob, _bob_token) = human_credential(&ts, "bob-retry").await;
    let retried = bob
        .invoke::<reviews::rounds::retry::Op>(&reviews::rounds::retry::Input {
            id: round1.id,
            round_id: round1.rounds[0].id,
        })
        .await
        .unwrap();
    let round_one = retried
        .rounds
        .iter()
        .find(|round| round.round_number == 1)
        .unwrap();
    assert_ne!(round_one.delivery_state, "failed");

    // The durable record is the FIFO proof: both rounds deliver, and the
    // earlier round never lands after the later one. (The terminal's echo of
    // a multi-line paste races the shell's own error spew, so the screen is
    // only checked for the first round's arrival.)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let refreshed = bob
            .invoke::<reviews::get::Op>(&reviews::get::Input { id: round1.id })
            .await
            .unwrap();
        let all_delivered = refreshed
            .rounds
            .iter()
            .all(|round| round.delivery_state == "delivered");
        if all_delivered && refreshed.rounds.len() == 2 {
            let first = refreshed.rounds[0].delivered_at.as_deref();
            let second = refreshed.rounds[1].delivered_at.as_deref();
            assert!(
                first.is_some() && second.is_some() && first <= second,
                "rounds delivered out of order: {first:?} then {second:?}"
            );
            break;
        }
        loom::review_delivery::drain(&ts.state).await.unwrap();
        assert!(
            tokio::time::Instant::now() < deadline,
            "the retried rounds never delivered; latest view: {:#?}",
            refreshed.rounds
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let screen = ts.client.preview(&session.id, 2_000).await.unwrap();
    assert!(
        screen.contains("Code review round 1"),
        "the delivered round never reached the terminal; screen:\n{screen}"
    );
}

// ---------------------------------------------------------------------------
// Document quick-send and the diff-layout preference
// ---------------------------------------------------------------------------

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn document_quick_send_refuses_pending_words_and_layout_preference_round_trips() {
    let ts = TestServer::start().await;
    let session = insert_session(&ts, "cr-send").await;
    seed_artifact(&ts, &session, "notes").await;

    // The operator preference is personal and persists across visits.
    let before = ts
        .client
        .invoke::<preferences::get::Op>(&preferences::get::Input {})
        .await
        .unwrap();
    let layout = before
        .preferences
        .iter()
        .find(|p| p.key == "review.diff_layout")
        .expect("review.diff_layout is a personal preference");
    assert_eq!(layout.value, "split");
    let patched = ts
        .client
        .invoke::<preferences::patch::Op>(&preferences::patch::Input {
            changes: [("review.diff_layout".to_string(), Some(json!("unified")))]
                .into_iter()
                .collect(),
        })
        .await
        .unwrap();
    let layout = patched
        .preferences
        .iter()
        .find(|p| p.key == "review.diff_layout")
        .unwrap();
    assert_eq!(layout.value, "unified");
    let after = ts
        .client
        .invoke::<preferences::patch::Op>(&preferences::patch::Input {
            changes: [("review.diff_layout".to_string(), Some(json!("split")))]
                .into_iter()
                .collect(),
        })
        .await
        .unwrap();
    assert_eq!(
        after
            .preferences
            .iter()
            .find(|p| p.key == "review.diff_layout")
            .unwrap()
            .value,
        "split"
    );

    // A quote that does not hold in the named revision is refused.
    let refused = ts
        .client
        .invoke::<reviews::send::Op>(&reviews::send::Input {
            session: session.id.to_string(),
            subject_key: "notes".to_string(),
            subject_version: "1".to_string(),
            anchor: document_anchor("not in the document", "", ""),
            body: "cannot anchor this".to_string(),
        })
        .await;
    assert!(
        refused.is_err(),
        "a quote absent from the revision is refused"
    );

    // With no review in progress, a comment goes to the agent at once as a
    // review of its own.
    let sent = ts
        .client
        .invoke::<reviews::send::Op>(&reviews::send::Input {
            session: session.id.to_string(),
            subject_key: "notes".to_string(),
            subject_version: "1".to_string(),
            anchor: document_anchor("beta", "Alpha ", " gamma"),
            body: "Name the editor.".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(sent.rounds.len(), 1);
    assert_eq!(sent.threads.len(), 1);
    assert_eq!(sent.threads[0].kind, ReviewThreadKindDto::Document);
    assert_eq!(sent.pending_count, 0);

    // Once the operator has pending words on the document, the send-at-once
    // path refuses and the refusal names the open review.
    let open = ts
        .client
        .invoke::<reviews::create::Op>(&create_artifact_review(&session.id, "notes"))
        .await
        .unwrap();
    ts.client
        .invoke::<reviews::update_note::Op>(&reviews::update_note::Input {
            id: open.id,
            expected_revision: open.revision,
            note: "A pending note joins the open review.".to_string(),
        })
        .await
        .unwrap();
    let refused = post(
        &ts,
        "reviews/send",
        None,
        json!({
            "session": session.id,
            "subject_key": "notes",
            "subject_version": "1",
            "anchor": {"quote": "beta", "prefix": "Alpha ", "suffix": " gamma", "block_index": 1},
            "body": "And this.",
        }),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let refused: Value = refused.json().await.unwrap();
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|message| message.contains("review is in progress")),
        "quick-send must refuse while words are pending: {refused}"
    );
    assert_eq!(
        refused["details"]["review"]["id"], open.id,
        "the refusal hands back the open review"
    );

    // Document staleness: rewriting the document so the quote vanishes marks
    // the delivered thread stale.
    ts.client
        .invoke::<artifacts::write::Op>(&artifacts::write::Input {
            name: "notes".to_string(),
            content: "# Notes\n\nCompletely rewritten.\n".to_string(),
            title: None,
            kind: None,
            base_rev: None,
            repo: false,
            branch: session.branch.id.to_string(),
        })
        .await
        .unwrap();
    let listed = list_reviews(&ts, &session.id, ReviewSubjectKindDto::Artifact, "notes").await;
    let mine = listed.iter().find(|r| r.id == sent.id).unwrap();
    assert!(
        mine.threads[0].is_stale,
        "a vanished quote marks the document thread stale"
    );
}
