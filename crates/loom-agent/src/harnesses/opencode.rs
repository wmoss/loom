//! The Opencode harness: availability, adapter command, launch stages, mode
//! vocabulary, credentials, and the post-compaction re-orientation plugin.

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use super::{acp_cmd_override, binary_on_path, Harness};
use crate::agent::{
    join_args, sh_single_quote, spaced, start_terminal, AgentLaunchContext, AgentMetadata,
    AgentType, LaunchMode, OpenCodeAgentType,
};
use crate::agent_kind::BuiltinAgentKind;
use crate::db::Db;

pub(crate) static OPENCODE_AGENT_TYPE: OpenCodeAgentType = OpenCodeAgentType;

/// The `plugin` config key Opencode reads (`plugins` is the current name;
/// `plugin` the legacy alias).
const PLUGIN_KEY: &str = "plugins";
const LEGACY_PLUGIN_KEY: &str = "plugin";

/// The post-compaction re-orientation plugin Loom installs for its Opencode
/// ACP sessions. Opencode has no hook runner; its plugin API is the equivalent
/// surface. The plugin watches the server's compaction events and, on the
/// first model request after a compaction, asks Loom for the re-orientation
/// Claude Code's SessionStart hook injects (`loom hook --event session-start`
/// with `source: "compact"` on stdin) and pushes it into the request's system
/// context. `"{loom_bin}"` is replaced with the absolute Loom executable —
/// as a JSON string literal, so any path escapes safely — when the plugin is
/// written; everything is best-effort so a failure never disturbs the
/// session. The plugin speaks Opencode's 2.x plugin API (`{ id, setup }`);
/// a 1.x Opencode loads nothing and the session runs without re-orientation.
const REORIENTATION_PLUGIN: &str = r##"// Loom: post-compaction re-orientation for Opencode harness sessions.
import { spawn } from "node:child_process";

const LOOM_BIN = "{loom_bin}";
const reorient = new Set();

// The exact command Claude Code's SessionStart hook runs; source "compact"
// makes it answer with the concise re-orientation instead of the full primer.
function reorientation() {
  return new Promise((resolve) => {
    let settled = false;
    const done = (value) => {
      if (!settled) {
        settled = true;
        resolve(value);
      }
    };
    let out = "";
    const child = spawn(LOOM_BIN, ["hook", "--event", "session-start"], {
      stdio: ["pipe", "pipe", "ignore"],
    });
    const timer = setTimeout(() => {
      child.kill();
      done(null);
    }, 30000);
    child.on("error", () => {
      clearTimeout(timer);
      done(null);
    });
    child.stdout.on("data", (chunk) => {
      out += chunk;
    });
    child.on("close", () => {
      clearTimeout(timer);
      try {
        done(JSON.parse(out).hookSpecificOutput.additionalContext ?? null);
      } catch {
        done(null);
      }
    });
    child.stdin.end(JSON.stringify({ hook_event_name: "SessionStart", source: "compact" }));
  });
}

export default {
  id: "loom-reorientation",
  async setup(ctx) {
    let abort;
    try {
      await ctx.session.hook("context", async (event) => {
        if (!reorient.delete(event.sessionID)) return;
        // A failed or empty reply gives up on this compaction's replay — a
        // later compaction re-arms it — rather than retrying on every request.
        const text = await reorientation();
        if (text) event.system.push({ type: "text", text });
      });
      const controller = new AbortController();
      abort = () => controller.abort();
      const events = ctx.event.subscribe({ signal: controller.signal });
      void (async () => {
        try {
          for await (const event of events) {
            if (event?.type === "session.compaction.ended" && event.data?.sessionID) {
              reorient.add(event.data.sessionID);
            }
          }
        } catch {}
      })();
    } catch (error) {
      console.error("loom re-orientation plugin inactive:", error);
    }
    return () => abort?.();
  },
};
"##;

/// Opencode's built-in ACP server (`opencode acp`); `WEAVER_OPENCODE_ACP_CMD`
/// or the `acp.opencode_cmd` setting override it.
pub async fn acp_cmd(db: &Db) -> String {
    acp_cmd_override(db, "WEAVER_OPENCODE_ACP_CMD", "acp.opencode_cmd")
        .await
        .unwrap_or_else(|| "opencode acp".to_string())
}

/// Write the re-orientation plugin into the session's run directory and load
/// it for this session by merging its path into the adapter's
/// `OPENCODE_CONFIG_CONTENT` (the operator's config travels as that env var,
/// so the merge stays process-local — the stored credential is untouched).
/// The plugin path is appended to whichever plugin array the operator's config
/// already uses, so both layers keep loading; an absent or unparseable value
/// degrades to launching without the plugin rather than breaking the config.
pub async fn configure_acp(
    env: &mut Vec<(String, String)>,
    session_id: &str,
    loom_bin: &str,
) -> Result<()> {
    let directory = crate::db::run_dir(session_id).join("opencode-plugin");
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| format!("creating {}", directory.display()))?;
    tokio::fs::write(
        directory.join("package.json"),
        json!({
            "name": "loom-reorientation",
            "version": "1.0.0",
            "type": "module",
        })
        .to_string(),
    )
    .await
    .with_context(|| format!("writing {}", directory.join("package.json").display()))?;
    tokio::fs::write(
        directory.join("index.js"),
        // Replace the quoted placeholder as a whole so the path lands in the
        // plugin source as a JSON string literal — JSON escaping is
        // JS-compatible, so quotes and backslashes in the binary path survive.
        REORIENTATION_PLUGIN.replace("\"{loom_bin}\"", &json!(loom_bin).to_string()),
    )
    .await
    .with_context(|| format!("writing {}", directory.join("index.js").display()))?;
    let path = json!(directory.display().to_string());
    match env
        .iter_mut()
        .find(|(name, _)| name == "OPENCODE_CONFIG_CONTENT")
    {
        Some((_, value)) => {
            let mut config: Value =
                serde_json::from_str(value).context("OPENCODE_CONFIG_CONTENT")?;
            let object = config
                .as_object_mut()
                .ok_or_else(|| anyhow!("OPENCODE_CONFIG_CONTENT must be a JSON object"))?;
            let key = if object.contains_key(PLUGIN_KEY) {
                PLUGIN_KEY
            } else if object.contains_key(LEGACY_PLUGIN_KEY) {
                LEGACY_PLUGIN_KEY
            } else {
                PLUGIN_KEY
            };
            let plugins = object.entry(key.to_string()).or_insert_with(|| json!([]));
            let plugins = plugins
                .as_array_mut()
                .ok_or_else(|| anyhow!("OPENCODE_CONFIG_CONTENT.{key} must be an array"))?;
            if !plugins.contains(&path) {
                plugins.push(path);
            }
            *value = config.to_string();
        }
        None => env.push((
            "OPENCODE_CONFIG_CONTENT".to_string(),
            json!({ PLUGIN_KEY: [path] }).to_string(),
        )),
    }
    Ok(())
}

impl AgentType for OpenCodeAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "opencode".to_string(),
            label: "Opencode".to_string(),
            // The picker reads models from the stored catalogue.
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: true,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::OpenCode)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            start_terminal(&ctx, "opencode", &command(&ctx, LaunchMode::Fresh)).await
        })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            start_terminal(&ctx, "opencode", &command(&ctx, LaunchMode::Adopt)).await
        })
    }
}

/// The Opencode TUI is the terminal fallback for the ACP builtin: `--continue`
/// resumes in an existing worktree, a fresh run preloads the goal via
/// `--prompt`.
pub fn command(ctx: &AgentLaunchContext<'_>, mode: LaunchMode) -> String {
    let args = spaced(join_args([(!ctx.model.trim().is_empty())
        .then(|| format!("--model {}", sh_single_quote(ctx.model.trim())))]));
    match (mode, ctx.goal_file.or(ctx.primer_file)) {
        (LaunchMode::Adopt, _) => format!("opencode --continue{args}"),
        (LaunchMode::Fresh, Some(f)) => {
            format!(
                "opencode{args} --prompt \"$(cat {})\"",
                crate::agent::sh_single_quote_path(f)
            )
        }
        (LaunchMode::Fresh, None) => format!("opencode{args}"),
    }
}

pub(super) static HARNESS: OpenCodeHarness = OpenCodeHarness;

pub(super) struct OpenCodeHarness;

impl Harness for OpenCodeHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::OpenCode
    }

    fn label(&self) -> &'static str {
        "Opencode"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &OPENCODE_AGENT_TYPE
    }

    /// A credential rotation is applied by the boot import and by the
    /// per-pass list/prune; the payload itself is stripped from the
    /// environment before fingerprinting runs, so it is fingerprinted by name.
    fn credentials(&self) -> &'static [&'static str] {
        &["OPENCODE_CONFIG_CONTENT"]
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        // Opencode ships two agents: `build` runs tools under its own
        // permission prompts, `plan` is read-only. There is no accepted-edits
        // or bypass posture, so neither is offered rather than silently
        // running with different prompts than the name implies.
        let posture = posture.trim();
        Some(match posture {
            "default" | "auto" | "" | "build" => "build",
            "plan" => "plan",
            _ => return None,
        })
    }

    /// Opencode has no hook runner; a Weaver-prelude launch loads Loom's
    /// re-orientation plugin instead (see [`configure_acp`]).
    fn session_plugin(&self) -> bool {
        true
    }

    fn auto_approves_permissions(&self, _mode: &str) -> bool {
        // Opencode prompts per its own permission config in both of its modes.
        false
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(binary_on_path("opencode"))
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }
}
