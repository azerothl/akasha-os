//! Exercise the real external-harness worker and trace export with a deterministic
//! CLI stand-in. This checks transport and retention, not provider judgment.
#![cfg(unix)]
use aos_agent::{intents, persist::export_trace_markdown, CognitiveState, ReportPayload};
use aos_ipc::{BusClient, BusService, Status};
use aos_proto::{AgentOutputEvent, AgentState, AgentTrace};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

#[tokio::test]
async fn repository_decisions_survive_cli_progress_and_trace_export() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let broker = tokio::spawn(aos_ipc::broker::serve(listener));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut service = BusService::new("repository-decisions-probe");
    let captured = events.clone();
    service.on(intents::REPORT, move |ctx| {
        let captured = captured.clone();
        async move {
            let payload: ReportPayload = ctx.payload().unwrap();
            captured.lock().await.push(payload.event);
            ctx.respond(Status::Ok, &true).await.unwrap();
        }
    });
    let service_address = address.clone();
    let service = tokio::spawn(async move { service.serve(&service_address).await });
    let bus = BusClient::connect(&address, "probe-listener")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !bus.lookup(intents::REPORT).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!("aos-decisions-{}-{stamp}", std::process::id()));
    fs::create_dir(&home).unwrap();
    // Only the child process sees this PATH. Never call a real provider.
    let stub = r#"#!/bin/sh
case "$1" in
  exec) [ "$2" = --skip-git-repo-check ] && [ "$#" = 3 ] || exit 1; prompt="$3" ;;
  -p) prompt="$2" ;;
  *) exit 1 ;;
esac
case "$prompt" in
  *"follow the convention"*"follow that target"*"guidance path"*"Task request:"*) ;;
  *) exit 2 ;;
esac
case "$prompt" in
  *"Keep the current format") source="implementation and tests" ;;
  *"Approved migration to v2") source="approved target v2" ;;
  *) exit 3 ;;
esac
printf '%s\n' "Progress"
i=0
while [ "$i" -lt 400 ]; do printf '%090d\n' "$i"; i=$((i+1)); done
printf '## Repository decisions\r\nAGENTS.md says v0; parser.rs and tests.rs show v1. Followed %s.\r\n' "$source"
"#;
    for harness in ["codex", "claude", "grok"] {
        let cli = home.join(harness);
        fs::write(&cli, stub).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        for (id, task, expected) in [
            (
                "stale",
                "Keep the current format",
                "implementation and tests",
            ),
            ("migrate", "Approved migration to v2", "approved target v2"),
        ] {
            let id = format!("{harness}-{id}");
            events.lock().await.clear();
            let spec = json!({"agent_id":id, "goal":{"statement":task,"max_steps":1,"timeout_secs":20},
            "caps":["harness.run"], "tools":["harness.run"],
            "execution_backend":{"kind":"external_harness","harness":harness}});
            let path = home.join("spec.json");
            fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aos-agent-worker"));
            command
                .args(["--agent-id", &id, "--bus", &address, "--spec-path"])
                .arg(path)
                .env("AOS_HOME", &home)
                .env("PATH", &home)
                .current_dir(&home)
                .kill_on_drop(true);
            assert!(
                tokio::time::timeout(Duration::from_secs(25), command.status())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
            let events = events.lock().await;
            assert!(matches!(
                events.last(),
                Some(AgentOutputEvent::StateChanged {
                    state: AgentState::Done
                })
            ));
            let persisted =
                fs::read_to_string(home.join("var/agents").join(&id).join("state.json")).unwrap();
            let state = CognitiveState::from_json(&persisted).unwrap();
            assert_eq!(state.trace.len(), 1);
            assert_eq!(state.trace[0].args["prompt"], task);
            assert_eq!(state.cap_set_snapshot, ["harness.run"]);
            let result = &state.trace[0].tool_result;
            assert!(events
                .iter()
                .any(|e| matches!(e, AgentOutputEvent::Step(s) if &s.tool_result == result)));
            let trace = AgentTrace {
                agent_id: id,
                steps: state.trace,
                ..AgentTrace::default()
            };
            let md = export_trace_markdown(&trace, None, "en", None);
            assert!(md.contains("Progress"));
            assert!(md.contains("## Repository decisions"));
            assert!(md.contains("AGENTS.md says v0; parser.rs and tests.rs show v1."));
            assert!(md.contains(&format!("Followed {expected}.")));
        }
    }
    service.abort();
    broker.abort();
    fs::remove_dir_all(home).unwrap();
}
