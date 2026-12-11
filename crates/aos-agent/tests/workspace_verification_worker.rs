use aos_agent::{intents, ReportPayload};
use aos_ipc::{BusClient, BusService, Status};
use aos_proto::{AgentOutputEvent, AgentState, TokenEvent};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

#[tokio::test]
async fn worker_reports_failure_when_a_workspace_check_is_refused() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let broker = tokio::spawn(aos_ipc::broker::serve(listener));
    let mut service = BusService::new("workspace-verification-fixture");
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    service.on(intents::REPORT, move |ctx| {
        let observed = observed.clone();
        async move {
            let report: ReportPayload = ctx.payload().unwrap();
            observed.lock().await.push(report.event);
            ctx.respond(Status::Ok, &true).await.unwrap();
        }
    });
    for (name, reply) in [
        ("module.list", json!([])),
        ("net.status", json!({"mode":"online"})),
        (
            "fs.apply_patch",
            json!({"ok":true,"applied":["/host/demo/main.rs"]}),
        ),
        (
            "process.run",
            json!({"ok":false,"error":"confirmation denied"}),
        ),
    ] {
        service.on(name, move |ctx| {
            let reply = reply.clone();
            async move { ctx.respond(Status::Ok, &reply).await.unwrap() }
        });
    }
    let calls = Arc::new(AtomicUsize::new(0));
    service.on("model.infer", move |ctx| {
        let calls = calls.clone();
        async move {
            let response = match calls.fetch_add(1, Ordering::SeqCst) {
                0 => json!({"complexity":"simple","needs_plan":false,"reason":"sequential edit"}),
                1 => json!({"action":"fs.apply_patch","args":{"hunks":[{"path":"/host/demo/main.rs","diff":"// fixture update","replace_all":true}]}}),
                2 => json!({"action":"process.run","args":{"root":"demo","task":"verify"}}),
                3 => json!({"action":"goal.complete","args":{"summary":"Verified"}}),
                _ => json!({"action":"goal.fail","args":{"reason":"Verification refused"}}),
            };
            let stream = ctx.open_stream();
            stream.send(&TokenEvent::Delta { text: response.to_string() }).await.unwrap();
            stream.send(&TokenEvent::Done { prompt_tokens:30,generated_tokens:20,ttft_ms:1.0,tok_s:100.0 }).await.unwrap();
            stream.finish(Status::Ok).await.unwrap();
        }
    });
    let service_address = address.clone();
    let service = tokio::spawn(async move { service.serve(&service_address).await });
    let bus = BusClient::connect(&address, "workspace-verification-test")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for name in [
            intents::REPORT,
            "model.infer",
            "module.list",
            "net.status",
            "fs.apply_patch",
            "process.run",
        ] {
            while !bus.lookup(name).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .unwrap();

    let id = "workspace-verification";
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!("aos-workspace-verification-{stamp}"));
    std::fs::create_dir(&home).unwrap();
    let spec = json!({
        "agent_id":id,
        "goal":{"statement":"Modify the linked demo project and run its verify task.","max_steps":9,"timeout_secs":20},
        "model_id":"local:test",
        "caps":["fs.write:/host/demo/**","process.run:/host/demo/**"],
        "tools":["fs.apply_patch","process.run"],
        "policy":{"fs_write":true,"net":"allow"}
    });
    let spec_path = home.join("spec.json");
    std::fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aos-agent-worker"));
    command
        .args(["--agent-id", id, "--bus", &address, "--spec-path"])
        .arg(&spec_path)
        .env("AOS_HOME", &home)
        .env("AOS_MODEL_GATE", "off")
        .current_dir(&home)
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(25), command.status())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());

    let events = events.lock().await;
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentOutputEvent::Step(step)
        if step.action == "goal.complete" && step.tool_result.contains("verify sur /host/demo"))));
    assert!(matches!(
        events.last(),
        Some(AgentOutputEvent::StateChanged {
            state: AgentState::Failed
        })
    ));
    service.abort();
    broker.abort();
    let home = home.canonicalize().unwrap();
    assert!(home.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    std::fs::remove_dir_all(home).unwrap();
}
