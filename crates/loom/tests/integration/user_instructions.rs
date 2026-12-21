//! Personal agent instructions over the API: the settings-bundle operations
//! (`preferences.instructions.*`), their isolation from the scalar personal
//! preferences, and the session-scoped live read `sessions.user_instructions.get`
//! serves to the session-start hook.

use reqwest::StatusCode;
use serde_json::{json, Value};
use serial_test::serial;

use super::fixtures::TestServer;

fn url(ts: &TestServer, path: &str) -> String {
    format!("http://{}{}", ts.addr, path)
}

async fn post(ts: &TestServer, path: &str, token: Option<&str>, body: Value) -> reqwest::Response {
    let mut request = reqwest::Client::new().post(url(ts, path)).json(&body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().await.unwrap()
}

/// A session row with launch-time policy stamps, inserted directly so the
/// journey needs no running agent process. Returns its branch id.
async fn insert_session(
    ts: &TestServer,
    id: &str,
    origin: &str,
    class: &str,
    created_by: Option<&str>,
) -> String {
    let branch = weaver_core::branch::upsert(
        &ts.state.db,
        "/user-instructions",
        &format!("weaver/{id}"),
        id,
    )
    .await
    .unwrap();
    loom::session::insert(
        &ts.state.db,
        &loom::session::NewSession {
            id: id.to_string(),
            branch_id: branch.id.clone(),
            work_dir: format!("/worktrees/{id}"),
            term_session: format!("term-{id}"),
            agent_kind: "shell".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "running".to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: None,
            created_by: created_by.map(str::to_string),
            protocol: "terminal".to_string(),
            origin: origin.to_string(),
            class: class.to_string(),
            tracking_issue_id: None,
        },
    )
    .await
    .unwrap();
    branch.id
}

/// `preferences.instructions.get` / `.set` round-trip: unset reads empty with
/// no `updated_at`, writes trim and stamp, oversized markdown is refused with
/// a 400, and clearing removes the row — all for the calling operator only.
#[tokio::test]
#[serial]
async fn personal_instructions_round_trip_per_user() {
    let ts = TestServer::start_api_only().await;

    let initial: Value = post(&ts, "/api/preferences/instructions/get", None, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(initial["instructions"], "");
    assert_eq!(initial["updated_at"], Value::Null);
    assert_eq!(
        initial["max_bytes"],
        serde_json::json!(weaver_core::agent::MAX_USER_INSTRUCTIONS_BYTES)
    );

    let saved: Value = post(
        &ts,
        "/api/preferences/instructions/set",
        None,
        json!({ "instructions": "\n  Use bullet points.  \n" }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(saved["instructions"], "Use bullet points.");
    assert!(saved["updated_at"].is_string());

    let reread: Value = post(&ts, "/api/preferences/instructions/get", None, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(reread["instructions"], "Use bullet points.");

    // Exactly the cap is accepted; one byte more is a 400.
    let exact = "a".repeat(weaver_core::agent::MAX_USER_INSTRUCTIONS_BYTES);
    let response = post(
        &ts,
        "/api/preferences/instructions/set",
        None,
        json!({ "instructions": exact }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let over = format!("{exact}!");
    let response = post(
        &ts,
        "/api/preferences/instructions/set",
        None,
        json!({ "instructions": over }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Clearing reads back as unset.
    let cleared: Value = post(
        &ts,
        "/api/preferences/instructions/set",
        None,
        json!({ "instructions": "  " }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(cleared["instructions"], "");
    assert_eq!(cleared["updated_at"], Value::Null);
}

/// The instructions row lives in the same table as the scalar UI preferences
/// but is invisible to them: `preferences.get` never lists `agent.instructions`
/// as a preference, and `preferences.patch` rejects the key rather than letting
/// a generic patch bypass the size cap and trimming.
#[tokio::test]
#[serial]
async fn instructions_are_isolated_from_scalar_preferences() {
    let ts = TestServer::start_api_only().await;
    loom::auth::set_user_instructions(&ts.state.db, "rjpower", "Personal conventions.")
        .await
        .unwrap();

    let envelope: Value = post(&ts, "/api/preferences/get", None, json!({}))
        .await
        .json()
        .await
        .unwrap();
    let keys: Vec<&str> = envelope["preferences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|preference| preference["key"].as_str().unwrap())
        .collect();
    assert!(
        !keys.contains(&loom::auth::USER_INSTRUCTIONS_KEY),
        "preferences.get exposed {}: {keys:?}",
        loom::auth::USER_INSTRUCTIONS_KEY
    );

    let response = post(
        &ts,
        "/api/preferences/patch",
        None,
        json!({ "changes": { "agent.instructions": "smuggled" } }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    // The rejected patch left the stored instructions untouched.
    let record = loom::auth::user_instructions(&ts.state.db, "rjpower")
        .await
        .unwrap();
    assert_eq!(record.instructions, "Personal conventions.");
}

/// `sessions.user_instructions.get` live-reads the owning user's current
/// instructions for an eligible session, reads empty for an ineligible one,
/// and a session credential cannot reach outside its own tree.
#[tokio::test]
#[serial]
async fn session_user_instructions_live_read_and_scope() {
    let ts = TestServer::start_api_only().await;
    loom::auth::set_user_instructions(&ts.state.db, "rjpower", "Prefer examples.")
        .await
        .unwrap();
    let eligible_branch =
        insert_session(&ts, "ui-eligible", "user", "interactive", Some("rjpower")).await;
    insert_session(&ts, "ui-other", "user", "interactive", Some("rjpower")).await;
    let warm_branch = insert_session(&ts, "ui-warm", "user", "interactive", Some("rjpower")).await;
    sqlx::query("UPDATE sessions SET managed_by = 'watch-1' WHERE id = 'ui-warm'")
        .execute(&ts.state.db)
        .await
        .unwrap();

    let token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        "ui-eligible",
        &eligible_branch,
    )
    .await
    .unwrap();

    // Live read: edits made after the session existed are what come back.
    let own: Value = post(
        &ts,
        "/api/sessions/user_instructions/get",
        Some(&token),
        json!({ "session": "ui-eligible" }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(own["instructions"], "Prefer examples.");
    loom::auth::set_user_instructions(&ts.state.db, "rjpower", "Prefer brevity.")
        .await
        .unwrap();
    let updated: Value = post(
        &ts,
        "/api/sessions/user_instructions/get",
        Some(&token),
        json!({ "session": "ui-eligible" }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(updated["instructions"], "Prefer brevity.");

    // A warm watcher session is not eligible, so its own token reads empty
    // rather than an error.
    let warm_token =
        loom::auth::create_session_token(&ts.state.db, Some("rjpower"), "ui-warm", &warm_branch)
            .await
            .unwrap();
    let warm: Value = post(
        &ts,
        "/api/sessions/user_instructions/get",
        Some(&warm_token),
        json!({ "session": "ui-warm" }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(warm["instructions"], "");

    // Session scope: naming another session outside the caller's tree is a
    // 403 before the handler runs.
    let response = post(
        &ts,
        "/api/sessions/user_instructions/get",
        Some(&token),
        json!({ "session": "ui-other" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Actor isolation: a human operator cannot call the session-only read
    // endpoint, and a session token cannot overwrite its owner's instructions.
    let human_read = post(
        &ts,
        "/api/sessions/user_instructions/get",
        None,
        json!({ "session": "ui-eligible" }),
    )
    .await;
    assert_eq!(human_read.status(), StatusCode::FORBIDDEN);

    let session_write = post(
        &ts,
        "/api/preferences/instructions/set",
        Some(&token),
        json!({ "instructions": "hijacked" }),
    )
    .await;
    assert_eq!(session_write.status(), StatusCode::FORBIDDEN);
}

/// Cold-resume fallback (`resume_prompt_files`) refreshes `goal.txt` with live
/// user instructions for an eligible session with a real goal, and omits them
/// when the goal is empty or the session is ineligible.
#[tokio::test]
#[serial]
async fn resume_prompt_files_refreshes_live_user_instructions() {
    let ts = TestServer::start_api_only().await;
    loom::auth::set_user_instructions(&ts.state.db, "rjpower", "Prefer short functions.")
        .await
        .unwrap();

    // Eligible session with a non-empty goal gets the refreshed live section.
    let branch_id = insert_session(&ts, "ui-resume", "user", "interactive", Some("rjpower")).await;
    weaver_core::branch::set_goal(&ts.state.db, &branch_id, "Refactor the parser", "user")
        .await
        .unwrap();
    let run_dir = loom::db::run_dir("ui-resume");
    tokio::fs::create_dir_all(&run_dir).await.unwrap();
    tokio::fs::write(run_dir.join("goal.txt"), "stale")
        .await
        .unwrap();

    let (session, branch) = loom::session::with_branch(&ts.state.db, "ui-resume")
        .await
        .unwrap()
        .unwrap();
    let (_, goal_file) = loom::lifecycle::resume_prompt_files(&ts.state, &session, &branch).await;
    let refreshed = tokio::fs::read_to_string(goal_file.unwrap()).await.unwrap();
    assert!(refreshed.starts_with("Refactor the parser"));
    assert!(refreshed.contains("## User instructions"));
    assert!(refreshed.contains("Prefer short functions."));

    // Empty goal stays empty so cold resume never fires a preferences-only turn.
    let empty_branch_id = insert_session(
        &ts,
        "ui-resume-empty",
        "user",
        "interactive",
        Some("rjpower"),
    )
    .await;
    let empty_dir = loom::db::run_dir("ui-resume-empty");
    tokio::fs::create_dir_all(&empty_dir).await.unwrap();
    tokio::fs::write(empty_dir.join("goal.txt"), "stale")
        .await
        .unwrap();
    let (empty_session, empty_branch) = loom::session::with_branch(&ts.state.db, "ui-resume-empty")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty_branch.id, empty_branch_id);
    let (_, empty_goal_file) =
        loom::lifecycle::resume_prompt_files(&ts.state, &empty_session, &empty_branch).await;
    let refreshed_empty = tokio::fs::read_to_string(empty_goal_file.unwrap())
        .await
        .unwrap();
    assert_eq!(refreshed_empty, "");

    // Ineligible session (GitHub trigger) refreshes the goal without user instructions.
    let gh_branch_id = insert_session(
        &ts,
        "ui-resume-gh",
        "github",
        "interactive",
        Some("rjpower"),
    )
    .await;
    weaver_core::branch::set_goal(&ts.state.db, &gh_branch_id, "Triage issue", "github")
        .await
        .unwrap();
    let gh_dir = loom::db::run_dir("ui-resume-gh");
    tokio::fs::create_dir_all(&gh_dir).await.unwrap();
    tokio::fs::write(gh_dir.join("goal.txt"), "stale")
        .await
        .unwrap();
    let (gh_session, gh_branch) = loom::session::with_branch(&ts.state.db, "ui-resume-gh")
        .await
        .unwrap()
        .unwrap();
    let (_, gh_goal_file) =
        loom::lifecycle::resume_prompt_files(&ts.state, &gh_session, &gh_branch).await;
    let refreshed_gh = tokio::fs::read_to_string(gh_goal_file.unwrap())
        .await
        .unwrap();
    assert_eq!(refreshed_gh, "Triage issue");
}
