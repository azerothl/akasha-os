//! Dev Assistant adapter for the scoped local Brain MCP pilot.
use crate::{subsystem::PlatformSubsystem, workspace_debug, workspace_policy};
use aos_agent::mcp::{check_host_mcp_mode, load_servers_config, McpServerConfig, McpSession};
use aos_proto::AuditAppendRequest;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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

fn check_caps(id: &str, caps: &[String]) -> Result<(), String> {
    let read = format!("fs.read:/host/{id}/**");
    for cap in [CAPABILITY, read.as_str()] {
        if !caps.iter().any(|granted| granted == cap) {
            return Err(format!("required capability: {cap}"));
        }
    }
    Ok(())
}

// Brain retains the initial preparation verdict even after a human applies
// the change. Only the refreshed application state describes its current effect.
fn decode(raw: &str, expected: Option<&str>, root: &Path) -> Result<Value, String> {
    let reply: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if reply["isError"] == true {
        return Err(reply["content"][0]["text"]
            .as_str()
            .unwrap_or("Brain rejected the request")
            .into());
    }
    let mut record = reply["structuredContent"].clone();
    let field = |key: &str| {
        record[key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Brain returned an invalid {key}"))
    };
    let id = field("proposal_id")?;
    let status = field("status")?;
    let Some(expected) = expected else {
        if status != "waiting" {
            return Err("Brain did not queue the proposal".into());
        }
        return Ok(json!({"proposal_id": id, "status": status}));
    };
    if id != expected {
        return Err("Brain returned a different proposal ID".into());
    }
    let project = Path::new(field("project_path")?);
    if !project.is_absolute() || project.canonicalize().ok().as_deref() != Some(root) {
        return Err("Brain returned a different workspace".into());
    }
    let current = match status {
        "waiting" | "running" | "failed" => {
            if [
                "application_status",
                "verified_diff",
                "diff_sha256",
                "proposal_path",
                "approval_expires_at",
                "validation",
            ]
            .iter()
            .any(|key| record.get(*key).is_some())
            {
                return Err("Brain returned review data without a validated proposal".into());
            }
            status
        }
        "awaiting_approval" => {
            let state = field("application_status")?;
            if !matches!(
                state,
                "awaiting_approval"
                    | "expired"
                    | "stale_target"
                    | "applied"
                    | "application_in_doubt"
            ) {
                return Err("Unknown Brain application state".into());
            }
            for key in ["file", "test", "proposal_path", "approval_expires_at"] {
                field(key)?;
            }
            if record["validation"]["status"] != "passed"
                || record["validation"]["guest_exit_code"] != 0x4700
            {
                return Err("Brain did not confirm sandbox validation".into());
            }
            let digest = Sha256::digest(field("verified_diff")?.as_bytes());
            if field("diff_sha256")? != format!("{digest:x}") {
                return Err("Brain diff digest mismatch".into());
            }
            state
        }
        _ => return Err("Unknown Brain preparation state".into()),
    };
    record["current_status"] = json!(current);
    Ok(record)
}

// Native review only. Never register this as a bus intent or an MCP tool.
// Nothing in a module response is used as an executable or a command line.
pub fn open_desktop_review(record: &Value) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("Brain review requires Windows".into());
    }
    let config = load_servers_config(Path::new(PROFILE_PATH))
        .servers
        .remove(SERVER)
        .ok_or("Brain pilot is disabled")?;
    let mut command = desktop_command(&config, record)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "Cannot open the Brain desktop")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn desktop_command(
    config: &McpServerConfig,
    record: &Value,
) -> Result<std::process::Command, String> {
    let invalid = "Refresh this proposal in Brain before continuing";
    let configured_project = Path::new(config.args.get(3).ok_or(invalid)?);
    let id = record["proposal_id"].as_str().ok_or(invalid)?;
    if record["current_status"] != "awaiting_approval"
        || !configured_project.is_absolute()
        || id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    {
        return Err(invalid.into());
    }
    let project = configured_project.canonicalize().map_err(|_| invalid)?;
    check_profile(config, &project)?;
    let checked = decode(
        &json!({"structuredContent":record}).to_string(),
        Some(id),
        &project,
    )?;
    if checked["current_status"] != "awaiting_approval" {
        return Err(invalid.into());
    }
    let python = Path::new(&config.command);
    let configured_runs = Path::new(&config.args[5]);
    let runs = configured_runs.canonicalize().map_err(|_| invalid)?;
    let expected = runs.join("projects").join(id).join("proposal");
    let proposal = Path::new(record["proposal_path"].as_str().ok_or(invalid)?);
    if python.file_name() != Some(std::ffi::OsStr::new("python.exe"))
        || runs.starts_with(&project)
        || project.starts_with(&runs)
        || !proposal.is_absolute()
        || proposal.canonicalize().map_err(|_| invalid)? != expected
        || !expected.is_dir()
    {
        return Err(invalid.into());
    }
    // Brain ships as a source checkout. Resolve its trusted import root
    // from the configured MCP script, never the project or the proposal.
    let script = Path::new(&config.args[0])
        .canonicalize()
        .map_err(|_| invalid)?;
    if !script.ends_with("scripts/akasha-mcp.py") || !script.is_file() {
        return Err(invalid.into());
    }
    let checkout = script.ancestors().nth(2).ok_or(invalid)?;
    if checkout.starts_with(&project)
        || project.starts_with(checkout)
        || checkout.starts_with(&runs)
        || runs.starts_with(checkout)
        || !checkout.join("akasha_brain/desktop.py").is_file()
    {
        return Err(invalid.into());
    }
    // Brain identifies the project from the Python-resolved MCP launch path.
    // Rust canonicalization can add the Windows verbatim prefix, which changes
    // that identity. Keep canonical paths for all checks above and launch with
    // the same trusted profile paths as MCP, never a path from the response.
    let review_dir = configured_runs.join("projects").join(id).join("proposal");
    let mut command = std::process::Command::new(python);
    command
        .current_dir(checkout)
        .args(["-E", "-s", "-B", "-m", "akasha_brain.desktop", "--project"])
        .arg(configured_project)
        .arg("--proposal")
        .arg(review_dir)
        .arg("--python-runtime")
        .arg(&config.args[7])
        .stdin(std::process::Stdio::null());
    Ok(command)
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
    check_caps(&id, caps)?;
    let Some(config) = load_servers_config(Path::new(PROFILE_PATH))
        .servers
        .remove(SERVER)
    else {
        sub.brain_mcp.lock().await.take();
        return Err(format!(
            "Brain pilot is disabled. Configure {SERVER} in {PROFILE_PATH}."
        ));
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
    let expected = payload["proposal_id"].as_str().map(str::to_owned);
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
        let mut record = decode(&raw, expected.as_deref(), &root)?;
        record["workspace_id"] = json!(id);
        Ok(record)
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

#[cfg(test)]
mod tests;
