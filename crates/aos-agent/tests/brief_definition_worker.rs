use aos_agent::{intents, ControlCmd, ControlResp, ReportPayload};
use aos_ipc::{BusClient, BusService, Status};
use aos_proto::{AgentOutputEvent, AgentState, InferRequest, TokenEvent};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify};

#[tokio::test]
async fn definition_uses_one_inference_and_only_conversational_actions() {
    run_definition("Définis un hexagone en une phrase.", false).await;
    run_definition("Qu'est-ce qu'un hexagone ?", false).await;
}

#[tokio::test]
async fn steering_a_definition_restores_selected_module_capabilities() {
    run_definition("Qu'est-ce qu'un hexagone ?", true).await;
}

async fn run_definition(statement: &str, steer: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let broker = tokio::spawn(aos_ipc::broker::serve(listener));
    let events = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut service = BusService::new("definition-test");
    let module_calls = Arc::new(AtomicUsize::new(0));
    let observed_modules = module_calls.clone();
    service.on("module.list", move |ctx| {
        let observed_modules = observed_modules.clone();
        async move {
            observed_modules.fetch_add(1, Ordering::Relaxed);
            let modules = if steer {
                serde_json::json!([{"name":"fixture-notes","version":"0.0.1",
                    "granted_caps":[],"tools":["fixture-notes.read"],"quarantined":false}])
            } else {
                serde_json::json!([])
            };
            ctx.respond(Status::Ok, &modules).await.unwrap();
        }
    });
    service.on("module.describe", |ctx| async move {
        ctx.respond(Status::Ok, &serde_json::json!({}))
            .await
            .unwrap();
    });
    let captured = events.clone();
    service.on(intents::REPORT, move |ctx| {
        let captured = captured.clone();
        async move {
            let payload: ReportPayload = ctx.payload().unwrap();
            captured.lock().await.push(payload.event);
            ctx.respond(Status::Ok, &true).await.unwrap();
        }
    });
    let captured = calls.clone();
    let first_inference = Arc::new(Notify::new());
    let resume_inference = Arc::new(Notify::new());
    let first = first_inference.clone();
    let resume = resume_inference.clone();
    let answer = "Un hexagone est un polygone à six côtés.";
    service.on("model.infer", move |ctx| {
        let captured = captured.clone();
        let first = first.clone();
        let resume = resume.clone();
        async move {
            let req: InferRequest = ctx.payload().unwrap();
            let index = {
                let mut calls = captured.lock().await;
                let index = calls.len();
                calls.push(req);
                index
            };
            let stream = ctx.open_stream();
            let text = match (steer, index) {
                (true, 0) => {
                    first.notify_one();
                    resume.notified().await;
                    answer
                }
                (true, 1) => {
                    r#"{"complexity":"simple","needs_plan":false,"reason":"one module operation"}"#
                }
                (true, _) => {
                    r#"{"action":"goal.complete","args":{"summary":"Steering processed."}}"#
                }
                _ => answer,
            };
            stream
                .send(&TokenEvent::Delta { text: text.into() })
                .await
                .unwrap();
            stream
                .send(&TokenEvent::Done {
                    prompt_tokens: 30,
                    generated_tokens: 11,
                    ttft_ms: 10.0,
                    tok_s: 100.0,
                })
                .await
                .unwrap();
            stream.finish(Status::Ok).await.unwrap();
        }
    });
    let service_address = address.clone();
    let service = tokio::spawn(async move { service.serve(&service_address).await });
    let bus = BusClient::connect(&address, "definition-test-client")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !bus.lookup("model.infer").await.unwrap()
            || !bus.lookup(intents::REPORT).await.unwrap()
            || !bus.lookup("module.list").await.unwrap()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let id = "agent-definition-test";
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!("aos-definition-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&home).unwrap();
    let spec = serde_json::json!({
        "agent_id": id,
        "goal": {"statement": statement},
        "model_id": "local:qwen-test"
    });
    let spec_path = home.join("spec.json");
    std::fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aos-agent-worker"));
    command
        .args(["--agent-id", id, "--bus", &address, "--spec-path"])
        .arg(&spec_path)
        .current_dir(&home)
        .env("AOS_HOME", &home)
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    if steer {
        tokio::time::timeout(Duration::from_secs(5), async {
            first_inference.notified().await;
            let control = format!("agent.{id}.control");
            while !bus.lookup(&control).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            for command in [
                ControlCmd::Pause,
                ControlCmd::Steer {
                    directive: "Read a note using the fixture-notes module.".into(),
                },
            ] {
                let reply: ControlResp = bus.call(&control, &command, vec![]).await.unwrap();
                assert!(matches!(reply, ControlResp::Ack));
            }
            resume_inference.notify_one();
        })
        .await
        .unwrap();
    }
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());

    if steer {
        let saved = home.join("var/agents").join(id).join("spec.json");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
        assert!(saved["caps"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("tool.invoke:fixture-notes")));
        assert!(module_calls.load(Ordering::Relaxed) > 0);
    } else {
        assert_eq!(module_calls.load(Ordering::Relaxed), 0);
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert!(calls[0].tools.is_empty());
        let prompt = &calls[0].messages[0].content;
        assert_eq!(prompt, aos_agent::assess::BRIEF_DEFINITION_INSTRUCTION);
        assert!(!prompt.contains("web.search"));
        assert!(!prompt.contains("module.list"));
        assert_eq!(calls[0].messages.len(), 2);
        assert_eq!(calls[0].messages[1].role, "user");
        assert_eq!(calls[0].messages[1].content, spec["goal"]["statement"]);
        let events = events.lock().await;
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentOutputEvent::PlanUpdated { .. })));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentOutputEvent::Step(step)
        if step.action == "task.assess" && step.args["model_calls"] == 0)));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentOutputEvent::Log { line }
        if line == &format!("goal.complete : {answer}"))));
        assert!(matches!(
            events.last(),
            Some(AgentOutputEvent::StateChanged {
                state: AgentState::Done
            })
        ));
    }
    service.abort();
    broker.abort();
    let home = home.canonicalize().unwrap();
    assert!(home.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    std::fs::remove_dir_all(home).unwrap();
}
