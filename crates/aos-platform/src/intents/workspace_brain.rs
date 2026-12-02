//! Dev Assistant adapter for the scoped local Brain MCP pilot.
use crate::{subsystem::PlatformSubsystem, workspace_debug, workspace_policy};
use aos_agent::mcp::{check_host_mcp_mode, load_servers_config, McpServerConfig, McpSession};
use aos_proto::AuditAppendRequest;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

const SERVER: &str = "akasha_brain";
// Keep this profile out of the MCP server catalogue exposed to agents.
const PROFILE_PATH: &str = "var/mcp/brain-pilot.yaml";
const CAPABILITY: &str = "mcp.use:akasha_brain";

pub(crate) struct Session {
    config: McpServerConfig,
    mcp: McpSession,
}

#[derive(Deserialize)]
struct Prepare {
    target: String,
    replacement: String,
    test: String,
    #[serde(default)]
    inputs: String,
}

fn check_profile(config: &McpServerConfig, root: &Path) -> Result<(), String> {
    // This profile deliberately accepts only a trusted Python/script and the
    // documented Brain launch options. Inputs supplied by agents are MCP data.
    let [script, pilot, project_flag, project, runs_flag, runs, runtime_flag, runtime] =
        config.args.as_slice()
    else {
        return Err("invalid Brain pilot launch profile".into());
    };
    if pilot != "--host-pilot"
        || project_flag != "--project"
        || runs_flag != "--runs"
        || runtime_flag != "--python-runtime"
        || ![config.command.as_str(), script, project, runs, runtime]
            .iter()
            .all(|path| Path::new(path).is_absolute())
        || !config.env.is_empty()
    {
        return Err("invalid Brain pilot launch profile".into());
    }
    let configured = Path::new(project)
        .canonicalize()
        .map_err(|_| "configured Brain project is unavailable")?;
    if configured != root {
        return Err("Brain is configured for a different workspace".into());
    }
    Ok(())
}

pub async fn dispatch(
    sub: &PlatformSubsystem,
    intent: &str,
    args: Value,
    actor: &str,
    caps: &[String],
    trace: &str,
) -> Result<Value, String> {
    if !cfg!(windows) {
        return Err("Brain project validation requires Windows Sandbox".into());
    }
    let root_arg = args["root"].as_str().ok_or("missing workspace root")?;
    let (id, root) = {
        let mgr = sub.workspaces.lock().unwrap();
        workspace_debug::root(&mgr, root_arg)?
    };
    let read = format!("fs.read:/host/{id}/**");
    for cap in [CAPABILITY, read.as_str()] {
        if !caps.iter().any(|granted| granted == cap) {
            return Err(format!("required capability: {cap}"));
        }
    }
    let Some(config) = load_servers_config(Path::new(PROFILE_PATH))
        .servers
        .remove(SERVER)
    else {
        sub.brain_mcp.lock().await.take();
        return Err(format!("Brain pilot is disabled. Configure {SERVER} in {PROFILE_PATH}."));
    };
    check_profile(&config, &root)?;

    let (tool, payload) = if intent == "brain.prepare" {
        let request: Prepare = serde_json::from_value(args).map_err(|e| e.to_string())?;
        let inputs: Vec<_> = request
            .inputs
            .lines()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .collect();
        if inputs.len() > 30 || request.replacement.len() > 65_536 {
            return Err("Brain pilot input limit exceeded".into());
        }
        let mut policy = workspace_policy::WorkspacePolicy::new(&root)?;
        for path in [request.target.as_str(), request.test.as_str()]
            .into_iter()
            .chain(inputs.iter().copied())
        {
            policy.read_text(path)?;
        }
        if !workspace_policy::secret_findings(&request.replacement).is_empty() {
            return Err("replacement withheld by workspace secret policy".into());
        }
        (
            "project_prepare",
            json!({
                "target": request.target, "test": request.test,
                "replacement": request.replacement, "inputs": inputs
            }),
        )
    } else {
        let proposal = args["proposal_id"].as_str().ok_or("missing proposal ID")?;
        ("project_status", json!({"proposal_id":proposal}))
    };

    let bus = sub.bus().ok_or("Brain pilot needs the running host")?;
    let mut slot = sub.brain_mcp.lock().await;
    if slot
        .as_ref()
        .is_some_and(|session| session.config != config)
    {
        slot.take();
    }
    if slot.is_none() {
        check_host_mcp_mode(&bus).await?;
        let mut mcp =
            tokio::time::timeout(Duration::from_secs(30), McpSession::spawn(SERVER, &config))
                .await
                .map_err(|_| "Brain MCP connection timed out")??;
        mcp.watch_policy(bus.clone());
        *slot = Some(Session { config, mcp });
    }
    let result = slot
        .as_mut()
        .expect("connected above")
        .mcp
        .call_tool_guarded(&bus, tool, payload)
        .await;
    if result.is_err() {
        slot.take();
    }
    let result = result.and_then(|raw| {
        let reply: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        if reply["isError"] == true {
            return Err(reply["content"][0]["text"]
                .as_str()
                .unwrap_or("Brain rejected the request")
                .into());
        }
        let status = reply["structuredContent"].clone();
        if status["status"].as_str().is_none() {
            return Err("Brain returned an invalid proposal status".into());
        }
        Ok(status)
    });
    sub.audit(AuditAppendRequest {
        trace_id: trace.into(),
        actor: actor.into(),
        action: intent.into(),
        target: format!("/host/{id}"),
        detail: json!({"ok": result.is_ok(), "proposal_id": result.as_ref().ok().and_then(|v| v["proposal_id"].as_str())}),
    });
    result
}
