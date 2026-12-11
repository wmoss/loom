//! Three process-boundary journeys for staged artifact reviews.
//!
//! Pure draft, identity, lease, and concurrency behavior belongs in
//! `weaver_core::review` and `loom::review_delivery` module tests. These tests
//! retain only the REST/CLI, ACP, and terminal wiring boundaries.

use reqwest::StatusCode;
use serde_json::{json, Value};
use serial_test::serial;
use std::os::unix::fs::MetadataExt;
use std::{process::Output, time::Duration};
use tokio::process::Command;
use weaver_api::{
    ArtifactTextAnchorDto, ChangeAnchorDto, ChangeSideDto, ChangeSourceDto, ReviewAnchorDto,
    ReviewAnchorKindDto, ReviewAuthorKindDto, ReviewSubjectKindDto,
};

use super::fixtures::TestServer;
use weaver_api::operations::artifacts;
use weaver_api::operations::{reviews, sessions};

async fn insert_api_session(ts: &TestServer, id: &str) -> weaver_api::SessionView {
    let branch =
        weaver_core::branch::upsert(&ts.state.db, &ts.cwd(), &format!("weaver/{id}"), "main")
            .await
            .unwrap();
    loom::session::insert(
        &ts.state.db,
        &loom::session::NewSession {
            id: id.to_string(),
            branch_id: branch.id,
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

async fn seed_artifact(ts: &TestServer, session: &weaver_api::SessionView) {
    ts.client
        .invoke::<artifacts::write::Op>(&artifacts::write::Input {
            name: "design".to_string(),
            content: ("# Design\n\nAlpha beta gamma.\n".to_string()).clone(),
            title: (Some("Design".to_string())).clone(),
            kind: (Some("markdown".to_string())).clone(),
            base_rev: None,
            repo: false,
            branch: session.branch.id.to_string(),
        })
        .await
        .unwrap();
}

fn new_review(session: &str, version: &str) -> reviews::create::Input {
    reviews::create::Input {
        session: session.to_string(),
        subject_kind: ReviewSubjectKindDto::Artifact,
        subject_key: "design".to_string(),
        subject_version: version.to_string(),
    }
}

fn comment(
    id: i64,
    expected_revision: i64,
    version: &str,
    body: &str,
) -> reviews::comments::create::Input {
    reviews::comments::create::Input {
        id,
        expected_revision,
        subject_version: version.to_string(),
        anchor_kind: ReviewAnchorKindDto::Text,
        anchor: ReviewAnchorDto::Text(ArtifactTextAnchorDto {
            quote: "beta".to_string(),
            prefix: "Alpha ".to_string(),
            suffix: " gamma".to_string(),
            block_index: Some(1),
        }),
        body: body.to_string(),
    }
}

async fn draft_with_comment(
    ts: &TestServer,
    session: &weaver_api::SessionView,
    body: &str,
) -> weaver_api::ReviewDto {
    let draft = ts
        .client
        .invoke::<reviews::create::Op>(&new_review(&session.id, "1"))
        .await
        .unwrap();
    ts.client
        .invoke::<reviews::comments::create::Op>(&comment(
            draft.id,
            draft.draft_revision,
            "1",
            body,
        ))
        .await
        .unwrap()
}

async fn make_delivery_due(db: &loom::db::Db, review_id: i64) {
    sqlx::query(
        "UPDATE review_delivery_outbox
         SET next_attempt_at = '2000-01-01T00:00:00.000Z'
         WHERE review_id = ?",
    )
    .bind(review_id)
    .execute(db)
    .await
    .unwrap();
}

async fn loom_review_cli(ts: &TestServer, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(args)
        .env("WEAVER_API", format!("http://{}", ts.addr))
        .output()
        .await
        .unwrap()
}

fn assert_cli_ok(output: &Output) {
    assert!(
        output.status.success(),
        "CLI failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_and_cli_share_the_private_optimistic_review_contract() {
    let ts = TestServer::start().await;
    super::fixtures::sh(ts.repo_path(), "git", &["switch", "-c", "weaver/reviewapi"]);
    std::fs::write(ts.repo_path().join("committed.txt"), "committed\n").unwrap();
    super::fixtures::sh(ts.repo_path(), "git", &["add", "committed.txt"]);
    super::fixtures::sh(ts.repo_path(), "git", &["commit", "-m", "branch change"]);
    std::fs::write(ts.repo_path().join("README.md"), "hello\nstaged\n").unwrap();
    super::fixtures::sh(ts.repo_path(), "git", &["add", "README.md"]);
    std::fs::write(
        ts.repo_path().join("README.md"),
        "hello\nstaged\nunstaged\n",
    )
    .unwrap();
    std::fs::write(ts.repo_path().join("untracked.txt"), "untracked\n").unwrap();
    let session = insert_api_session(&ts, "reviewapi").await;
    seed_artifact(&ts, &session).await;

    let draft = ts
        .client
        .invoke::<reviews::create::Op>(&new_review(&session.id, "01"))
        .await
        .unwrap();
    assert_eq!(draft.subject.version, "1");
    assert_eq!(draft.subject.key, "design");
    assert!(draft.subject.id.parse::<i64>().unwrap() > 0);
    let summarized = ts
        .client
        .invoke::<reviews::update::Op>(&reviews::update::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
            summary: (Some("Review the safety argument.".to_string())).clone(),
        })
        .await
        .unwrap();
    let added = ts
        .client
        .invoke::<reviews::comments::create::Op>(&comment(
            draft.id,
            summarized.draft_revision,
            "01",
            "Explain why this is safe.",
        ))
        .await
        .unwrap();
    assert_eq!(added.comments[0].subject_version, "1");
    // The delivery prompt is compact: the anchor's location makes the cut —
    // with the comment id the reply tool needs — its surrounding context
    // does not, and the closing line tells the session how to respond.
    assert!(added.message.contains(&format!(
        "1. \"beta\", block 1 (revision 1, comment id {}):\nExplain why this is safe.",
        added.comments[0].id
    )));
    assert!(added.message.contains(
        "Take action on any comment that calls for a change, then respond to every \
            comment with the `review_comment_reply` tool"
    ));
    assert!(added
        .message
        .contains("Resolving a comment is the reviewer's action, not yours."));
    assert!(!added.message.contains("Alpha "));

    let session_token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        &session.id,
        &session.branch.id,
    )
    .await
    .unwrap();
    let session_client =
        weaver_api::Client::new(format!("http://{}", ts.addr)).with_token(Some(session_token));
    assert!(
        session_client
            .invoke::<reviews::list::Op>(&reviews::list::Input {
                subject_kind: "artifact".parse().unwrap(),
                subject_key: "design".to_string(),
                session: session.id.to_string(),
            })
            .await
            .unwrap()
            .is_empty(),
        "a same-owner session credential must not inherit the operator's draft"
    );

    loom::auth::add_user(
        &ts.state.db,
        "bob",
        None,
        None,
        None,
        loom::auth::UserRole::Admin,
    )
    .await
    .unwrap();
    let (token, _) = loom::auth::create_token(&ts.state.db, "bob", "reviewer", None)
        .await
        .unwrap();
    let bob =
        weaver_api::Client::new(format!("http://{}", ts.addr)).with_token(Some(token.clone()));
    assert!(bob
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: "artifact".parse().unwrap(),
            subject_key: "design".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap()
        .is_empty());
    let hidden_mutation = reqwest::Client::new()
        .post(format!("http://{}/api/reviews/update", ts.addr))
        .bearer_auth(&token)
        .json(&json!({
            "id": draft.id,
            "expected_revision": added.draft_revision,
            "summary": "not mine",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(hidden_mutation.status(), StatusCode::NOT_FOUND);

    let stale_mutation = reqwest::Client::new()
        .post(format!("http://{}/api/reviews/comments/update", ts.addr))
        .json(&json!({
            "id": draft.id,
            "comment_id": added.comments[0].id,
            "expected_revision": summarized.draft_revision,
            "body": "unseen overwrite",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_mutation.status(), StatusCode::CONFLICT);
    let conflict: Value = stale_mutation.json().await.unwrap();
    assert_eq!(
        conflict["details"]["review"]["draft_revision"],
        added.draft_revision
    );

    ts.client
        .invoke::<artifacts::write::Op>(&artifacts::write::Input {
            name: "design".to_string(),
            content: ("# Design\n\nAlpha beta gamma, revised.\n".to_string()).clone(),
            title: None.clone(),
            kind: None.clone(),
            base_rev: None,
            repo: false,
            branch: session.branch.id.to_string(),
        })
        .await
        .unwrap();
    let reanchored = ts
        .client
        .invoke::<reviews::comments::update::Op>(&reviews::comments::update::Input {
            id: draft.id,
            comment_id: added.comments[0].id,
            expected_revision: added.draft_revision,
            body: None.clone(),
            subject_version: (Some("02".to_string())).clone(),
            anchor_kind: (Some(ReviewAnchorKindDto::Text)),
            anchor: (Some(ReviewAnchorDto::Text(ArtifactTextAnchorDto {
                quote: "beta gamma, revised".to_string(),
                prefix: "Alpha ".to_string(),
                suffix: ".".to_string(),
                block_index: Some(1),
            })))
            .clone(),
        })
        .await
        .unwrap();
    // The envelope keeps the revision it began against — provenance — while
    // the re-anchored comment carries its own newer revision.
    assert_eq!(reanchored.subject.version, "1");
    assert_eq!(reanchored.comments[0].subject_version, "2");
    let preview = reanchored.message.clone();
    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: reanchored.draft_revision,
        })
        .await
        .unwrap();
    assert_eq!(submitted.message, preview);
    assert_eq!(submitted.delivery_state, "queued");
    assert!(
        session_client
            .invoke::<reviews::list::Op>(&reviews::list::Input {
                subject_kind: "artifact".parse().unwrap(),
                subject_key: "design".to_string(),
                session: session.id.to_string(),
            })
            .await
            .unwrap()
            .iter()
            .any(|review| review.id == submitted.id),
        "the submitted review is visible to its session credential"
    );

    let stale_retry = reqwest::Client::new()
        .post(format!("http://{}/api/reviews/submit", ts.addr))
        .json(&json!({
            "id": draft.id,
            "expected_revision": 0,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_retry.status(), StatusCode::CONFLICT);
    assert_eq!(
        ts.client
            .invoke::<reviews::submit::Op>(&reviews::submit::Input {
                id: draft.id,
                expected_revision: reanchored.draft_revision,
            })
            .await
            .unwrap()
            .message,
        preview
    );
    let (events, deliveries): (i64, i64) = (
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM events
             WHERE branch_id = ? AND kind = 'review_submitted'",
        )
        .bind(&session.branch.id)
        .fetch_one(&ts.state.db)
        .await
        .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM review_delivery_outbox WHERE review_id = ?")
            .bind(draft.id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap(),
    );
    assert_eq!((events, deliveries), (1, 1));

    let visible = bob
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: "artifact".parse().unwrap(),
            subject_key: "design".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert!(visible.iter().any(|review| review.id == submitted.id));
    let comment_id = submitted.comments[0].id;
    assert_eq!(
        bob.invoke::<reviews::comments::resolve::Op>(&reviews::comments::resolve::Input {
            id: submitted.id,
            comment_id,
            resolved: true,
        })
        .await
        .unwrap()
        .status,
        "resolved"
    );
    assert_eq!(
        bob.invoke::<reviews::comments::resolve::Op>(&reviews::comments::resolve::Input {
            id: submitted.id,
            comment_id,
            resolved: false,
        })
        .await
        .unwrap()
        .status,
        "submitted"
    );

    let overall = loom_review_cli(
        &ts,
        &[
            "review",
            "overall",
            &session.id,
            "design",
            "--rev",
            "2",
            "CLI",
            "overall",
        ],
    )
    .await;
    assert_cli_ok(&overall);
    let cli_draft = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: "artifact".parse().unwrap(),
            subject_key: "design".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap()
        .into_iter()
        .find(|review| review.status == "draft")
        .unwrap();
    ts.client
        .invoke::<artifacts::write::Op>(&artifacts::write::Input {
            name: "design".to_string(),
            content: ("# Design\n\nThird revision.\n".to_string()).clone(),
            title: None.clone(),
            kind: None.clone(),
            base_rev: None,
            repo: false,
            branch: session.branch.id.to_string(),
        })
        .await
        .unwrap();
    assert_cli_ok(
        &loom_review_cli(
            &ts,
            &[
                "review",
                "add",
                &session.id,
                "design",
                "--rev",
                "3",
                "--quote",
                "Third",
                "--prefix",
                "# Design\n\n",
                "--suffix",
                " revision.",
                "--block",
                "1",
                "CLI",
                "anchored",
                "body",
            ],
        )
        .await,
    );
    let shown = loom_review_cli(&ts, &["review", "show", &cli_draft.id.to_string()]).await;
    assert_cli_ok(&shown);
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    // The envelope keeps the revision it began against (the draft opened at
    // artifact revision 2); the fresh comment carries the revision it was
    // anchored to.
    assert_eq!(shown["subject"]["version"], "2");
    assert_eq!(shown["comments"][0]["subject_version"], "3");
    assert_eq!(shown["summary"], "CLI overall");
    assert_eq!(shown["comments"][0]["anchor"]["quote"], "Third");
    assert_eq!(shown["comments"][0]["anchor"]["prefix"], "# Design\n\n");
    assert_eq!(shown["comments"][0]["anchor"]["suffix"], " revision.");
    assert_eq!(shown["comments"][0]["body"], "CLI anchored body");

    let index_path = ts.repo_path().join(".git/index");
    let index_before = std::fs::read(&index_path).unwrap();
    let index_stat_before = std::fs::metadata(&index_path).unwrap();
    let changes = ts
        .client
        .invoke::<sessions::changes::get::Op>(&sessions::changes::get::Input {
            session: session.id.to_string(),
            rev: None,
        })
        .await
        .unwrap();
    let version = changes.version.clone().unwrap();
    let readme = changes
        .files
        .iter()
        .find(|file| file.path.display == "README.md")
        .unwrap();
    assert_eq!(
        readme.sources,
        vec![ChangeSourceDto::Staged, ChangeSourceDto::Unstaged]
    );
    assert!(changes.files.iter().any(|file| {
        file.path.display == "committed.txt" && file.sources == vec![ChangeSourceDto::Committed]
    }));
    assert!(changes.files.iter().any(|file| {
        file.path.display == "untracked.txt" && file.sources == vec![ChangeSourceDto::Untracked]
    }));
    let cli_changes = loom_review_cli(&ts, &["session", "changes", &session.id]).await;
    assert_cli_ok(&cli_changes);
    let cli_changes: weaver_api::ChangeSetDto =
        serde_json::from_slice(&cli_changes.stdout).unwrap();
    assert_eq!(cli_changes.version.as_deref(), Some(version.as_str()));
    let index_stat_after = std::fs::metadata(&index_path).unwrap();
    assert_eq!(std::fs::read(&index_path).unwrap(), index_before);
    assert_eq!(
        (
            index_stat_after.dev(),
            index_stat_after.ino(),
            index_stat_after.mode(),
            index_stat_after.len(),
            index_stat_after.mtime(),
            index_stat_after.mtime_nsec(),
            index_stat_after.ctime(),
            index_stat_after.ctime_nsec(),
        ),
        (
            index_stat_before.dev(),
            index_stat_before.ino(),
            index_stat_before.mode(),
            index_stat_before.len(),
            index_stat_before.mtime(),
            index_stat_before.mtime_nsec(),
            index_stat_before.ctime(),
            index_stat_before.ctime_nsec(),
        ),
        "Changes reads must not refresh or rewrite the real index"
    );

    let line = readme
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .find(|line| line.new_line == Some(2))
        .unwrap();
    let change_draft = ts
        .client
        .invoke::<reviews::create::Op>(&reviews::create::Input {
            session: session.id.to_string(),
            subject_kind: ReviewSubjectKindDto::Changes,
            subject_key: ("changes".to_string()).clone(),
            subject_version: version.clone(),
        })
        .await
        .unwrap();
    let change_draft = ts
        .client
        .invoke::<reviews::comments::create::Op>(&reviews::comments::create::Input {
            id: change_draft.id,
            expected_revision: change_draft.draft_revision,
            subject_version: version.clone(),
            anchor_kind: ReviewAnchorKindDto::Change,
            anchor: (ReviewAnchorDto::Change(ChangeAnchorDto {
                path: readme.path.clone(),
                side: ChangeSideDto::New,
                start_line: 2,
                end_line: 2,
                hunk_header: readme.hunks[0].header.clone(),
                context_before: vec!["hello".to_string()],
                selected: vec![line.text.clone()],
                context_after: vec!["unstaged".to_string()],
            }))
            .clone(),
            body: ("Explain this staged line.".to_string()).clone(),
        })
        .await
        .unwrap();
    std::fs::write(
        ts.repo_path().join("README.md"),
        "hello\nstaged\nunstaged\nmoved\n",
    )
    .unwrap();
    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: change_draft.id,
            expected_revision: change_draft.draft_revision,
        })
        .await
        .unwrap();
    let ReviewAnchorDto::Change(anchor) = &submitted.comments[0].anchor else {
        panic!("submitted changes review lost its typed anchor");
    };
    assert_eq!(anchor.path, readme.path);
    assert_eq!(submitted.delivery_state, "queued");

    // A comment sent at once is a submitted review of its own, refused while a
    // review of the artifact is in progress.
    ts.client
        .invoke::<artifacts::write::Op>(&artifacts::write::Input {
            name: "notes".to_string(),
            content: "# Notes\n\nAlpha beta gamma.\n".to_string(),
            title: None,
            kind: None,
            base_rev: None,
            repo: false,
            branch: session.branch.id.to_string(),
        })
        .await
        .unwrap();
    let send = |body: &str| reviews::send::Input {
        session: session.id.to_string(),
        subject_key: "notes".to_string(),
        subject_version: "1".to_string(),
        anchor: ArtifactTextAnchorDto {
            quote: "beta".to_string(),
            prefix: "Alpha ".to_string(),
            suffix: " gamma".to_string(),
            block_index: Some(1),
        },
        body: body.to_string(),
    };
    let sent = ts
        .client
        .invoke::<reviews::send::Op>(&send("Name the editor."))
        .await
        .unwrap();
    assert_eq!(sent.status, "submitted");
    assert_eq!(sent.comments.len(), 1);
    ts.client
        .invoke::<reviews::create::Op>(&reviews::create::Input {
            subject_key: "notes".to_string(),
            ..new_review(&session.id, "1")
        })
        .await
        .unwrap();
    let refused = reqwest::Client::new()
        .post(format!("http://{}/api/reviews/send", ts.addr))
        .json(&send("And this."))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
}

async fn poll_review_turn(ts: &TestServer, session_id: &str, payload: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let chat = ts
            .client
            .post("/api/sessions/chat", json!({ "session": session_id }))
            .await
            .unwrap();
        let count = chat["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["kind"] == "user_message" && block["payload"]["text"] == payload)
            .count();
        if count == 1 {
            return chat;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "protected review did not settle as one logical turn: {chat}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_delivery_has_one_protected_crash_boundary_and_can_rehome() {
    let ts = TestServer::start().await;
    super::acp::start_new(&ts, "acp-review", None, None).await;
    let session = ts
        .client
        .invoke::<sessions::get::Op>(&sessions::get::Input {
            session: "acp-review".to_string(),
        })
        .await
        .unwrap();
    seed_artifact(&ts, &session).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": "acp-review", "text": "wait:1200|say:first" }),
        )
        .await
        .unwrap();

    let draft = draft_with_comment(&ts, &session, "Protected immutable feedback.").await;
    let payload = draft.message.clone();
    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
        })
        .await
        .unwrap();
    assert_eq!(submitted.delivery_state, "delivered");
    let chat = poll_review_turn(&ts, &session.id, &payload).await;
    let protected = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["kind"] == "user_message" && block["payload"]["text"] == payload)
        .unwrap();
    assert_eq!(protected["payload"]["delivery_key"], submitted.delivery_key);

    sqlx::query("UPDATE reviews SET delivery_state = 'queued' WHERE id = ?")
        .bind(draft.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE review_delivery_outbox
         SET state = 'queued', next_attempt_at = '2000-01-01T00:00:00.000Z'
         WHERE review_id = ?",
    )
    .bind(draft.id)
    .execute(&ts.state.db)
    .await
    .unwrap();
    loom::review_delivery::deliver_review(&ts.state, draft.id)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-review" }))
        .await
        .unwrap();
    assert_eq!(
        chat["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["kind"] == "user_message" && block["payload"]["text"] == payload)
            .count(),
        1
    );
    let inbox: (String, i64) =
        sqlx::query_as("SELECT state, COUNT(*) FROM conversation_inbox WHERE delivery_key = ?")
            .bind(&submitted.delivery_key)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert_eq!(inbox, ("consumed".to_string(), 1));

    super::acp::start_new(&ts, "acp-review-rehome", None, None).await;
    let original = ts
        .client
        .invoke::<sessions::get::Op>(&sessions::get::Input {
            session: "acp-review-rehome".to_string(),
        })
        .await
        .unwrap();
    seed_artifact(&ts, &original).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": "acp-review-rehome", "text": "wait:30000|say:keep-busy" }),
        )
        .await
        .unwrap();
    // A standalone Stop deliberately pauses automatic delivery. This leaves
    // the subsequently submitted review in the protected inbox so a successor
    // can prove the cross-runtime rehome path.
    ts.client
        .post(
            "/api/sessions/interrupt",
            json!({ "session": "acp-review-rehome" }),
        )
        .await
        .unwrap();
    let rehomed = draft_with_comment(&ts, &original, "Rehome this immutable review.").await;
    let rehome_payload = rehomed.message.clone();
    let rehomed = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: rehomed.id,
            expected_revision: rehomed.draft_revision,
        })
        .await
        .unwrap();
    assert!(ts.state.acp.stop(&original.id));
    sqlx::query("UPDATE sessions SET status = 'archived' WHERE id = ?")
        .bind(&original.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let terminal = ts
        .client
        .invoke::<sessions::launch::Op>(&sessions::launch::Input {
            goal: (Some("terminal review successor".to_string())).clone(),
            cwd: (ts.cwd()).clone(),
            agent: (Some("shell".to_string())).clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    crate::fixtures::wait_until_running(&ts, &terminal.id).await;
    sqlx::query("UPDATE sessions SET branch_id = ? WHERE id = ?")
        .bind(&original.branch.id)
        .bind(&terminal.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    loom::review_delivery::drain(&ts.state).await.unwrap();
    let consumed: (String, String, String) = sqlx::query_as(
        "SELECT state, claimed_session_id, payload
         FROM conversation_inbox WHERE delivery_key = ?",
    )
    .bind(&rehomed.delivery_key)
    .fetch_one(&ts.state.db)
    .await
    .unwrap();
    assert_eq!(
        consumed,
        ("consumed".to_string(), terminal.id, rehome_payload)
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_delivery_queues_offline_recovers_and_reports_real_failure() {
    let ts = TestServer::start().await;
    let session = ts
        .client
        .invoke::<sessions::launch::Op>(&sessions::launch::Input {
            goal: (Some("review an artifact".to_string())).clone(),
            cwd: (ts.cwd()).clone(),
            agent: (Some("shell".to_string())).clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    // The launch returns before the worktree and agent exist; the seeded
    // artifact and the SQL flip below both assume the live session.
    crate::fixtures::wait_until_running(&ts, &session.id).await;
    seed_artifact(&ts, &session).await;
    let original_terminal: String =
        sqlx::query_scalar("SELECT term_session FROM sessions WHERE id = ?")
            .bind(&session.id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    let offline = draft_with_comment(&ts, &session, "Queue while offline.").await;
    sqlx::query(
        "UPDATE sessions
         SET term_session = 'missing-review-terminal', status = 'orphaned'
         WHERE id = ?",
    )
    .bind(&session.id)
    .execute(&ts.state.db)
    .await
    .unwrap();
    let offline = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: offline.id,
            expected_revision: offline.draft_revision,
        })
        .await
        .unwrap();
    let attempts: i64 =
        sqlx::query_scalar("SELECT attempts FROM review_delivery_outbox WHERE review_id = ?")
            .bind(offline.id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert_eq!((offline.delivery_state.as_str(), attempts), ("queued", 0));

    sqlx::query("UPDATE sessions SET term_session = ?, status = 'running' WHERE id = ?")
        .bind(original_terminal)
        .bind(&session.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    make_delivery_due(&ts.state.db, offline.id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let review = ts
            .client
            .invoke::<reviews::get::Op>(&reviews::get::Input { id: offline.id })
            .await
            .unwrap();
        let screen = ts.client.preview(&session.id, 1_000).await.unwrap();
        let marker_count = screen.matches(&offline.delivery_key).count();
        if review.delivery_state == "delivered" && marker_count == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background sweep did not deliver one structured marker: \
             state={}, marker_count={marker_count}\n{screen}",
            review.delivery_state
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    super::acp::start_new(&ts, "review-transport-failure", None, None).await;
    let incompatible = ts
        .client
        .invoke::<sessions::get::Op>(&sessions::get::Input {
            session: "review-transport-failure".to_string(),
        })
        .await
        .unwrap();
    seed_artifact(&ts, &incompatible).await;
    sqlx::query("UPDATE sessions SET protocol = 'terminal' WHERE id = ?")
        .bind(&incompatible.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let failing =
        draft_with_comment(&ts, &incompatible, "Exercise an actual rejected transport.").await;
    let failing = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: failing.id,
            expected_revision: failing.draft_revision,
        })
        .await
        .unwrap();
    assert_eq!(failing.delivery_state, "retrying");
    for expected in ["retrying", "failed"] {
        make_delivery_due(&ts.state.db, failing.id).await;
        let error = loom::review_delivery::deliver_review(&ts.state, failing.id)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("pasting review feedback"));
        assert_eq!(
            ts.client
                .invoke::<reviews::get::Op>(&reviews::get::Input { id: failing.id })
                .await
                .unwrap()
                .delivery_state,
            expected
        );
    }
    assert_eq!(
        ts.client
            .invoke::<reviews::retry_delivery::Op>(&reviews::retry_delivery::Input {
                id: failing.id
            })
            .await
            .unwrap()
            .delivery_state,
        "failed"
    );
}

/// Drive Loom's built-in MCP server over stdio with a session credential,
/// exactly the way the reviewed session's agent runtime does. `allowed_tools`
/// simulates the tool list the session's launch stamped into
/// `LOOM_MCP_ALLOWED_TOOLS`.
async fn run_mcp_tool_calls(
    ts: &TestServer,
    token: &str,
    allowed_tools: Option<&str>,
    calls: &[Value],
) -> Vec<Value> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut command = Command::new(env!("CARGO_BIN_EXE_loom"));
    command
        .args(["mcp", "serve"])
        .env("WEAVER_API", format!("http://{}", ts.addr))
        .env("LOOM_TOKEN", token);
    if let Some(allowed) = allowed_tools {
        command.env("LOOM_MCP_ALLOWED_TOOLS", allowed);
    }
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for call in calls {
        stdin
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
    }
    drop(stdin);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut values = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        values.push(serde_json::from_str(&line).unwrap());
    }
    assert!(child.wait().await.unwrap().success());
    values
}

/// The delivered prompt is compact — a comment contributes its one-line
/// location, not its full anchor — while the durable review stays readable
/// through the reviewed session's own MCP tool, complete anchors included.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_reads_full_review_detail_through_its_mcp_tool() {
    let ts = TestServer::start().await;
    let session = insert_api_session(&ts, "mcp-review-detail").await;
    seed_artifact(&ts, &session).await;
    let draft = draft_with_comment(&ts, &session, "Explain why this is safe.").await;
    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
        })
        .await
        .unwrap();

    assert!(submitted.message.contains(&format!(
        "1. \"beta\", block 1 (revision 1, comment id {}):\nExplain why this is safe.",
        submitted.comments[0].id
    )));
    assert!(submitted.message.contains(
        "Take action on any comment that calls for a change, then respond to every \
            comment with the `review_comment_reply` tool"
    ));

    let token =
        loom::auth::create_session_token(&ts.state.db, None, &session.id, &session.branch.id)
            .await
            .unwrap();
    let comment_id = submitted.comments[0].id;
    let responses = run_mcp_tool_calls(
        &ts,
        &token,
        None,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "review_list", "arguments": {
                "subject_kind": "artifact", "subject_key": "design" } }
        })],
    )
    .await;
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["result"]["isError"], false);
    let listed = &responses[0]["result"]["structuredContent"]["items"];
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], submitted.id);
    assert_eq!(listed[0]["message"], submitted.message);
    let anchor = &listed[0]["comments"][0]["anchor"];
    assert_eq!(anchor["quote"], "beta");
    assert_eq!(anchor["prefix"], "Alpha ");
    assert_eq!(anchor["suffix"], " gamma");

    // The reviewed session answers through its own credential, and the reply
    // is durably visible to the reviewer on the next read.
    let responses = run_mcp_tool_calls(
        &ts,
        &token,
        None,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "review_comment_reply", "arguments": {
                "comment_id": comment_id, "body": "Fixed in commit 4f2c." } }
        })],
    )
    .await;
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["result"]["isError"], false);
    assert_eq!(
        responses[0]["result"]["structuredContent"]["replies"][0]["body"],
        "Fixed in commit 4f2c."
    );

    // The reviewer joins the thread their side of the loop created: an
    // operator reply lands in the same conversation, attributed by username.
    let answered = ts
        .client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            comment_id,
            body: "Thank you — closing after checks.".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(answered.replies.len(), 2);
    assert_eq!(
        answered.replies[0].author_kind,
        ReviewAuthorKindDto::Session
    );
    assert_eq!(answered.replies[0].author, "");
    assert_eq!(
        answered.replies[1].author_kind,
        ReviewAuthorKindDto::Operator
    );
    assert!(!answered.replies[1].author.is_empty());

    let listed = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Artifact,
            subject_key: "design".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    let replies = &listed[0].comments[0].replies;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0].body, "Fixed in commit 4f2c.");
    assert_eq!(replies[1].body, "Thank you — closing after checks.");
}

/// Even a fully restricted session — a policy that grants no capability set
/// at all — keeps the review tools. Reading feedback addressed to one's own
/// work, and answering it, is inherent: delivery pastes the compact prompt
/// into the conversation and points the agent at exactly these tools, so no
/// profile narrowing may strand that loop.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restricted_session_keeps_the_review_detail_tool() {
    let ts = TestServer::start().await;
    let session = insert_api_session(&ts, "restricted-review-detail").await;
    seed_artifact(&ts, &session).await;
    let draft = draft_with_comment(&ts, &session, "Explain why this is safe.").await;
    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
        })
        .await
        .unwrap();

    let token = loom::auth::create_session_token_with_policy(
        &ts.state.db,
        None,
        &session.id,
        &session.branch.id,
        true,
        &serde_json::to_string(&weaver_api::McpPolicySnapshot::default()).unwrap(),
    )
    .await
    .unwrap();

    // The tool list a restricted session's launch stamps: the inherent
    // review tools and nothing else.
    let responses = run_mcp_tool_calls(
        &ts,
        &token,
        Some("[\"review_list\", \"review_comment_reply\"]"),
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "review_list", "arguments": {
                    "subject_kind": "artifact", "subject_key": "design" } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "review_comment_reply", "arguments": {
                    "comment_id": submitted.comments[0].id,
                    "body": "Answered from a restricted profile." } }
            }),
        ],
    )
    .await;
    assert_eq!(responses.len(), 3);
    let advertised: Vec<&str> = responses[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(advertised, ["review_list", "review_comment_reply"]);
    assert_eq!(responses[1]["result"]["isError"], false);
    let listed = &responses[1]["result"]["structuredContent"]["items"];
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], submitted.id);
    assert_eq!(responses[2]["result"]["isError"], false);
    assert_eq!(
        responses[2]["result"]["structuredContent"]["replies"][0]["body"],
        "Answered from a restricted profile."
    );
}

/// A review scoped to one commit anchors and submits against that commit's
/// own snapshot, not the branch's whole change-set.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_scoped_review_anchors_against_its_own_snapshot() {
    let ts = TestServer::start().await;
    let session = insert_api_session(&ts, "commit-scoped-review").await;
    let repo = ts.repo_path();
    let sh = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    };
    std::fs::write(repo.join("committed.txt"), "one\ntwo\nthree\n").unwrap();
    sh(&["add", "-A"]);
    sh(&["commit", "-m", "seed committed lines"]);
    std::fs::write(repo.join("committed.txt"), "one\nTWO\nthree\n").unwrap();
    sh(&["add", "-A"]);
    sh(&["commit", "-m", "touch the second line"]);

    // The commit-scoped snapshot the Code Review UI renders for this commit.
    let snapshot = ts
        .client
        .invoke::<sessions::changes::get::Op>(&sessions::changes::get::Input {
            session: session.id.clone(),
            rev: Some("HEAD".to_string()),
        })
        .await
        .unwrap();
    let version = snapshot.version.clone().unwrap();
    assert!(
        version.starts_with("changes-commit-v1:"),
        "a commit snapshot must carry a commit-scoped version, got {version}"
    );

    // Drafting against the commit snapshot is the flow that used to 409 with
    // "change-set version moved" because the backend only knew the branch
    // change-set.
    let draft = ts
        .client
        .invoke::<reviews::create::Op>(&reviews::create::Input {
            session: session.id.to_string(),
            subject_kind: ReviewSubjectKindDto::Changes,
            subject_key: "changes".to_string(),
            subject_version: version.clone(),
        })
        .await
        .unwrap();
    let commented = ts
        .client
        .invoke::<reviews::comments::create::Op>(&reviews::comments::create::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
            subject_version: version.clone(),
            anchor_kind: ReviewAnchorKindDto::Change,
            anchor: ReviewAnchorDto::Change(ChangeAnchorDto {
                path: snapshot.files[0].path.clone(),
                side: ChangeSideDto::New,
                start_line: 2,
                end_line: 2,
                hunk_header: snapshot.files[0].hunks[0].header.clone(),
                context_before: Vec::new(),
                selected: Vec::new(),
                context_after: Vec::new(),
            }),
            body: "Explain the second line.".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(commented.comments.len(), 1);
    assert_eq!(commented.comments[0].subject_version, version);

    // The pinned commit is immutable, so the review is never outdated and
    // the list reports it as fresh against its own snapshot.
    let listed = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Changes,
            subject_key: "changes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    ts.client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: commented.draft_revision,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn an_unstaged_scoped_review_anchors_against_its_own_snapshot() {
    let ts = TestServer::start().await;
    let session = insert_api_session(&ts, "unstaged-scoped-review").await;
    let repo = ts.repo_path();
    let sh = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    };
    std::fs::write(repo.join("committed.txt"), "one\ntwo\nthree\n").unwrap();
    sh(&["add", "-A"]);
    sh(&["commit", "-m", "seed committed lines"]);
    // A staged edit, then an unstaged one on top: the unstaged scope sees
    // only the second.
    std::fs::write(repo.join("committed.txt"), "one\nTWO\nthree\n").unwrap();
    sh(&["add", "-A"]);
    std::fs::write(repo.join("committed.txt"), "one\nTWO\nthree\nfour\n").unwrap();

    let snapshot = ts
        .client
        .invoke::<sessions::changes::get::Op>(&sessions::changes::get::Input {
            session: session.id.clone(),
            rev: Some("unstaged".to_string()),
        })
        .await
        .unwrap();
    let version = snapshot.version.clone().unwrap();
    assert!(
        version.starts_with("changes-unstaged-v1:"),
        "the unstaged scope carries its own version spelling, got {version}"
    );
    assert_eq!(snapshot.files.len(), 1);
    assert_eq!(snapshot.files[0].path.display, "committed.txt");

    // Drafting against the unstaged snapshot used to 409 with "change-set
    // version moved" because the backend only knew the branch and commit
    // spellings.
    let draft = ts
        .client
        .invoke::<reviews::create::Op>(&reviews::create::Input {
            session: session.id.to_string(),
            subject_kind: ReviewSubjectKindDto::Changes,
            subject_key: "changes".to_string(),
            subject_version: version.clone(),
        })
        .await
        .unwrap();
    let commented = ts
        .client
        .invoke::<reviews::comments::create::Op>(&reviews::comments::create::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
            subject_version: version.clone(),
            anchor_kind: ReviewAnchorKindDto::Change,
            anchor: ReviewAnchorDto::Change(ChangeAnchorDto {
                path: snapshot.files[0].path.clone(),
                side: ChangeSideDto::New,
                start_line: 4,
                end_line: 4,
                hunk_header: snapshot.files[0].hunks[0].header.clone(),
                context_before: Vec::new(),
                selected: Vec::new(),
                context_after: Vec::new(),
            }),
            body: "Explain the fourth line.".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(commented.comments.len(), 1);

    // Fresh while the worktree still matches, then the live scope moves
    // under it and the review reports itself outdated.
    let fresh = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Changes,
            subject_key: "changes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(fresh.len(), 1);
    // A further unstaged edit moves the live snapshot the review was pinned
    // to; the review keeps its captured version as provenance, and
    // staleness is decided per anchor where it renders — never here.
    std::fs::write(repo.join("committed.txt"), "one\nTWO\nthree\nfour\nfive\n").unwrap();
    let moved = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: ReviewSubjectKindDto::Changes,
            subject_key: "changes".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(moved[0].subject.version, fresh[0].subject.version);
    assert_ne!(
        moved[0].subject.current_version, fresh[0].subject.current_version,
        "the live snapshot moved under the review's captured provenance"
    );
}

#[tokio::test]
async fn a_follow_up_round_sends_new_comments_and_replies_together() {
    let ts = TestServer::start().await;
    let session = insert_api_session(&ts, "reply-round-delivery").await;
    seed_artifact(&ts, &session).await;
    let draft = draft_with_comment(&ts, &session, "change this").await;

    // The initial submission: comments deliver (or queue) as before.
    let submitted = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: draft.id,
            expected_revision: draft.draft_revision,
        })
        .await
        .unwrap();
    assert_eq!(submitted.delivery_state, "queued");
    assert_eq!(submitted.pending_replies, 0);
    let base_key = submitted.delivery_key.clone();
    let comment_id = submitted.comments[0].id;

    // The session answers, the reviewer replies, and the reviewer also
    // writes a brand-new comment on the submitted review: the create op
    // resolves to the same envelope, and the comment queues there exactly
    // like a draft comment does.
    ts.client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            comment_id,
            body: "Fixed in the follow-up commit.".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    let answered = ts
        .client
        .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
            comment_id,
            body: "Thanks — one more thing.".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(answered.replies.len(), 2);

    // A brand-new comment attaches to the still-open envelope directly —
    // composing a fresh draft stays a separate, CLI-style workflow.
    let with_new_comment = ts
        .client
        .invoke::<reviews::comments::create::Op>(&comment(
            submitted.id,
            submitted.draft_revision,
            "1",
            "a brand-new follow-up comment",
        ))
        .await
        .unwrap();
    assert_eq!(
        with_new_comment.id, submitted.id,
        "one envelope, still open"
    );
    assert_eq!(with_new_comment.comments.last().unwrap().status, "pending");

    let listed = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: "artifact".parse().unwrap(),
            subject_key: "design".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        listed[0].pending_replies, 2,
        "the operator replies are waiting"
    );

    // One submission sends both kinds as one round. The frozen payload
    // quotes the new comment and the reviewer's reply, never the session's
    // own words, and the pending comment joins the delivered set.
    let round = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: submitted.id,
            expected_revision: with_new_comment.draft_revision,
        })
        .await
        .unwrap();
    assert_eq!(round.delivery_key, format!("{base_key}#1"));
    assert_eq!(round.delivery_state, "queued");
    assert_eq!(
        round.comments.last().unwrap().status,
        "submitted",
        "the round owns the pending comment now"
    );
    assert_eq!(
        round.pending_replies, 0,
        "the batch owns both replies now — frozen for byte-identical delivery, \
         not pending words, until the transport says otherwise"
    );
    let payload: String =
        sqlx::query_scalar("SELECT payload FROM review_delivery_outbox WHERE review_id = ?")
            .bind(submitted.id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert!(
        payload.contains("a brand-new follow-up comment"),
        "{payload}"
    );
    assert!(payload.contains("Thanks — one more thing."), "{payload}");
    // Both replies are the reviewer's words here, so both ride; and the
    // initial submission never delivered in this fixture, so its comment
    // rides too — the batch is everything past the delivered cursors.
    assert!(
        payload.contains("Fixed in the follow-up commit."),
        "{payload}"
    );
    assert!(payload.contains("change this"), "{payload}");

    // The round delivers: the cursors advance past everything it carried,
    // and a resubmit with nothing new is the read it always was.
    let lease = weaver_core::review::claim_delivery(&ts.state.db, submitted.id)
        .await
        .unwrap()
        .expect("the queued round is claimable");
    assert!(
        weaver_core::review::mark_delivered(&ts.state.db, submitted.id, &lease.token)
            .await
            .unwrap()
    );
    let read = ts
        .client
        .invoke::<reviews::submit::Op>(&reviews::submit::Input {
            id: submitted.id,
            expected_revision: round.draft_revision,
        })
        .await
        .unwrap();
    assert_eq!(read.pending_replies, 0);
    let listed = ts
        .client
        .invoke::<reviews::list::Op>(&reviews::list::Input {
            subject_kind: "artifact".parse().unwrap(),
            subject_key: "design".to_string(),
            session: session.id.to_string(),
        })
        .await
        .unwrap();
    assert_eq!(listed[0].pending_replies, 0);
    assert_eq!(
        listed[0]
            .comments
            .iter()
            .filter(|comment| comment.status == "pending")
            .count(),
        0
    );
}
