//! Conformance tests for the crate-migrated ACP client against the upstream
//! reference agent: `agent-client-protocol-test`'s Testy, built as the
//! `acp-testy` fixture binary. The SDK validates clients with this same
//! deterministic agent, so a passing round trip here is the strongest signal
//! loom's client speaks v1 as the reference implementation expects — no live
//! harness, no credentials.
//!
//! Each surface the session stack uses rides the real crate connection paths:
//! the catalogue probe, the transient launch validation a custom agent's
//! create form runs, and the one-shot prompt (the relay, the bridge, and the
//! dispatch handler in between).

mod common;

use std::time::Duration;

use loom_agent::acp::probe::LiveSession;
use loom_agent::acp::{
    prompt_once, validate_launch, AcpLaunch, AcpPromptEffort, AcpPromptModel, NewOrLoad,
};
use loom_agent::backend::TransientSessionRegistry;

/// A fresh-session launch of the reference agent in `cwd`.
fn testy_launch(cwd: std::path::PathBuf) -> AcpLaunch {
    AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: common::fixture_bin("acp-testy"),
        cwd: cwd.clone(),
        env: vec![],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::New { cwd, meta: None },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: None,
        session_hook: None,
        setup_timeout: Duration::from_secs(10),
    }
}

#[tokio::test]
async fn the_probe_handshakes_with_the_reference_agent() {
    // Testy advertises a verbosity selector but no model control. A harness
    // with no model surface cannot be catalogued — the probe refuses it with
    // the modelless error rather than journaling an empty handshake, and the
    // picker stays raw-id-only for such an adapter.
    let error = match LiveSession::open(&common::fixture_bin("acp-testy"), "testy", &[]).await {
        Err(error) => error,
        Ok(_) => panic!("the reference agent advertises no model selector"),
    };
    assert!(
        error.to_string().contains("advertised no models"),
        "unexpected probe failure: {error}"
    );
}

/// The transient flows spawn a real relay supervisor, so isolate its sockets
/// in a throwaway home like the server integration fixtures do. A test binary
/// runs from `target/debug/deps`, so the sibling-`tapestry` resolution the
/// production launcher uses cannot find the supervisor — point at it
/// explicitly. A suite launched from inside a container session also inherits
/// `LOOM_RUNNER`, whose container placement refuses a temp-directory cwd.
fn isolated_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("isolated weaver home");
    std::env::set_var("WEAVER_HOME", home.path());
    std::env::set_var("WEAVER_TAPESTRY_BIN", common::workspace_bin("tapestry"));
    std::env::set_var("LOOM_RUNNER", "local");
    home
}

#[tokio::test]
#[serial_test::serial]
async fn launch_validation_accepts_the_reference_agent() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let registry = TransientSessionRegistry::default();
    let cwd = tempfile::tempdir().unwrap();
    validate_launch(
        &db,
        &registry,
        testy_launch(cwd.path().to_path_buf()),
        Duration::from_secs(30),
    )
    .await
    .expect("a fresh reference-agent session passes launch validation");
}

#[tokio::test]
#[serial_test::serial]
async fn a_one_shot_prompt_round_trips_with_the_reference_agent() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let registry = TransientSessionRegistry::default();
    let cwd = tempfile::tempdir().unwrap();
    let output = prompt_once(
        &db,
        &registry,
        testy_launch(cwd.path().to_path_buf()),
        "echo testy-conformance",
        AcpPromptModel::Default,
        AcpPromptEffort::Default,
        Duration::from_secs(30),
    )
    .await
    .expect("the transient relay session starts")
    .expect("the reference agent answers the echo scenario");
    assert!(
        output.text.contains("testy-conformance"),
        "the echoed prose arrived over the bridged connection: {output:?}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_cancelled_permission_round_trips_the_schema_shaped_payload() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let registry = TransientSessionRegistry::default();
    let cwd = tempfile::tempdir().unwrap();
    // The callbacks scenario raises `session/request_permission`, which the
    // transient handler cancels. The reference agent strict-deserializes the
    // response as RequestPermissionResponse — a flat, schema-less
    // {"outcome": "cancelled"} would kill the connection at that step. The
    // scenario then refuses at its elicitation stage (loom advertises no
    // elicitation capability), which is exactly how far a correctly
    // cancelled exchange gets.
    let error = prompt_once(
        &db,
        &registry,
        testy_launch(cwd.path().to_path_buf()),
        "callbacks",
        AcpPromptModel::Default,
        AcpPromptEffort::Default,
        Duration::from_secs(30),
    )
    .await
    .expect_err("the callbacks scenario ends at the elicitation refusal");
    assert!(
        format!("{error:#}").contains("client does not support form elicitation"),
        "the prompt must get past the cancelled permission exchange: {error:#}"
    );
}

/// The journal blocks of one session, newest page first, as plain values.
async fn journal_blocks(
    db: &loom_agent::db::Db,
    session: &str,
) -> Vec<loom_agent::chat::ChatBlockView> {
    let (blocks, _) = loom_agent::chat::list_page(db, session, None, 200)
        .await
        .unwrap();
    blocks
}

/// Poll the journal until `pred` accepts it (bounded), returning the blocks.
async fn poll_journal(
    db: &loom_agent::db::Db,
    session: &str,
    timeout: Duration,
    pred: impl Fn(&[loom_agent::chat::ChatBlockView]) -> bool,
) -> Vec<loom_agent::chat::ChatBlockView> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let blocks = journal_blocks(db, session).await;
        if pred(&blocks) {
            return blocks;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the journal never satisfied the predicate; last: {blocks:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A live session task against the reference agent: the callbacks scenario
/// exercises the full agent→client request surface end to end — a permission
/// request answered over the handle, then three form elicitations (accept,
/// decline, cancel) whose responses the reference agent strict-deserializes
/// as `CreateElicitationResponse`. A client that advertised the capability
/// but answered with a malformed payload would die at the first exchange.
/// The scenario then refuses at its URL stage (loom advertises form only),
/// ending the goal turn with the error stop reason.
#[tokio::test]
#[serial_test::serial]
async fn a_live_session_round_trips_form_elicitations_with_the_reference_agent() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let branch = weaver_core::branch::upsert(
        &db,
        &cwd.path().to_string_lossy(),
        "weaver/testy-live",
        "main",
    )
    .await
    .unwrap();
    loom_agent::session::insert(
        &db,
        &loom_agent::session::NewSession {
            id: "testy-live".to_string(),
            branch_id: branch.id,
            work_dir: cwd.path().to_string_lossy().into_owned(),
            term_session: "weaver-testy-live".to_string(),
            agent_kind: String::new(),
            model: String::new(),
            effort: String::new(),
            status: "running".to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: None,
            created_by: None,
            protocol: "acp".to_string(),
            origin: "user".to_string(),
            class: "interactive".to_string(),
            tracking_issue_id: None,
        },
    )
    .await
    .unwrap();
    let state = loom_agent::acp::AcpCtx {
        ctx: loom_agent::Ctx {
            db: db.clone(),
            bus: weaver_core::events::EventBus::new(),
            addr: "127.0.0.1:0".to_string(),
        },
        acp: loom_agent::acp::AcpRegistry::new(),
    };
    let mut launch = testy_launch(cwd.path().to_path_buf());
    launch.goal = Some("callbacks".to_string());
    loom_agent::acp::start(&state, "testy-live", launch)
        .await
        .expect("the live reference-agent session starts");

    // Stage 1: the scenario's permission request stays open until answered.
    let blocks = poll_journal(&db, "testy-live", Duration::from_secs(30), |blocks| {
        blocks
            .iter()
            .any(|b| b.kind == "permission_request" && b.payload["outcome"].is_null())
    })
    .await;
    let permission_id = blocks
        .iter()
        .find(|b| b.kind == "permission_request")
        .unwrap()
        .payload["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    state
        .acp
        .get("testy-live")
        .expect("the live session task is registered")
        .answer_permission(
            permission_id,
            "allow_once".to_string(),
            "conformance".to_string(),
        )
        .await
        .unwrap();

    // Stage 2: the first form elicitation (the reference agent's full
    // field-shape matrix) — accept with schema-valid content.
    let blocks = poll_journal(&db, "testy-live", Duration::from_secs(30), |blocks| {
        blocks
            .iter()
            .any(|b| b.kind == "elicitation_request" && b.payload["outcome"].is_null())
    })
    .await;
    let first_id = blocks
        .iter()
        .find(|b| b.kind == "elicitation_request")
        .unwrap()
        .payload["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        blocks
            .iter()
            .find(|b| b.kind == "elicitation_request")
            .unwrap()
            .payload["message"],
        "Accept the Testy session-scoped form elicitation"
    );
    let handle = state.acp.get("testy-live").unwrap();
    handle
        .answer_elicitation(
            first_id,
            "accept",
            Some(serde_json::json!({
                "name": "Testy",
                "confidence": 0.5,
                "age": 30,
                "confirmed": true,
                "tags": ["rust", "acp"],
            })),
            "conformance".to_string(),
        )
        .await
        .unwrap();

    // Stage 3: the decline-elicitation — decline it.
    let blocks = poll_journal(&db, "testy-live", Duration::from_secs(30), |blocks| {
        blocks
            .iter()
            .filter(|b| b.kind == "elicitation_request")
            .count()
            >= 2
            && blocks.iter().any(|b| {
                b.kind == "elicitation_request"
                    && b.payload["message"] == "Decline the Testy session-scoped form elicitation"
            })
    })
    .await;
    let decline_id = blocks
        .iter()
        .find(|b| {
            b.kind == "elicitation_request"
                && b.payload["message"] == "Decline the Testy session-scoped form elicitation"
        })
        .unwrap()
        .payload["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    handle
        .answer_elicitation(decline_id, "decline", None, "conformance".to_string())
        .await
        .unwrap();

    // Stage 4: the request-scoped cancel-elicitation — dismiss it. This one
    // carries no sessionId, exercising the request-scope shape.
    let blocks = poll_journal(&db, "testy-live", Duration::from_secs(30), |blocks| {
        blocks.iter().any(|b| {
            b.kind == "elicitation_request"
                && b.payload["message"] == "Cancel the Testy request-scoped form elicitation"
        })
    })
    .await;
    let cancel_id = blocks
        .iter()
        .find(|b| {
            b.kind == "elicitation_request"
                && b.payload["message"] == "Cancel the Testy request-scoped form elicitation"
        })
        .unwrap()
        .payload["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    handle
        .answer_elicitation(cancel_id, "cancel", None, "conformance".to_string())
        .await
        .unwrap();

    // Stage 5: the scenario refuses at its URL stage (form-only client), so
    // the goal turn ends with the error stop reason and every exchange it
    // completed stays resolved in the journal.
    let blocks = poll_journal(&db, "testy-live", Duration::from_secs(30), |blocks| {
        blocks.iter().any(|b| b.kind == "turn_end")
    })
    .await;
    let elicitations: Vec<_> = blocks
        .iter()
        .filter(|b| b.kind == "elicitation_request")
        .collect();
    assert_eq!(elicitations.len(), 3, "three form elicitations journaled");
    assert_eq!(elicitations[0].payload["outcome"]["action"], "accept");
    assert_eq!(
        elicitations[0].payload["outcome"]["content"]["name"],
        "Testy"
    );
    assert_eq!(elicitations[1].payload["outcome"]["action"], "decline");
    assert_eq!(elicitations[2].payload["outcome"]["action"], "cancel");
    let stop_reasons: Vec<_> = blocks
        .iter()
        .filter(|b| b.kind == "turn_end")
        .map(|b| b.payload["stop_reason"].clone())
        .collect();
    assert_eq!(
        stop_reasons,
        vec!["error"],
        "the scenario ends at the URL refusal"
    );
}
