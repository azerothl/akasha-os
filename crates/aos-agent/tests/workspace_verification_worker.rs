use aos_agent::{intents, ReportPayload};
use aos_ipc::{BusClient, BusService, Status};
use aos_proto::{AgentOutputEvent, AgentState, InferRequest, TokenEvent};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Refused,
    LostPatchReply,
    Accepted,
    Contradictory,
    Interrupted,
    MissingDone,
    FailedStream,
}

#[tokio::test]
async fn worker_completes_after_plan_edit_check_and_positive_verdict() {
    run_worker(Case::Accepted).await;
}

#[tokio::test]
async fn worker_rejects_contradictory_verdict() {
    run_worker(Case::Contradictory).await;
}

#[tokio::test]
async fn worker_rejects_interrupted_verdict() {
    run_worker(Case::Interrupted).await;
}

#[tokio::test]
async fn worker_rejects_unfinished_verdict() {
    run_worker(Case::MissingDone).await;
}

#[tokio::test]
async fn worker_rejects_failed_verdict_stream() {
    run_worker(Case::FailedStream).await;
}

#[tokio::test]
async fn worker_reports_failure_when_a_workspace_check_is_refused() {
    run_worker(Case::Refused).await;
}

#[tokio::test]
async fn worker_rejects_stale_check_after_losing_a_later_patch_reply() {
    run_worker(Case::LostPatchReply).await;
}

async fn run_worker(case: Case) {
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
    let patches = Arc::new(AtomicUsize::new(0));
    let observed_patches = patches.clone();
    service.on("fs.apply_patch", move |ctx| {
        let index = observed_patches.fetch_add(1, Ordering::SeqCst);
        async move {
            let reply = if case == Case::LostPatchReply && index == 1 {
                json!({"ok":false,"error":"project_operation_timeout","execution_state":"unknown","retry_safe":false})
            } else {
                json!({"ok":true,"applied":["/host/demo/main.rs"]})
            };
            ctx.respond(Status::Ok, &reply).await.unwrap()
        }
    });
    for (name, reply) in [
        ("module.list", json!([])),
        ("net.status", json!({"mode":"online"})),
        (
            "process.run",
            if case == Case::Refused {
                json!({"ok":false,"error":"confirmation denied"})
            } else {
                json!({"ok":true,"exit_code":0})
            },
        ),
    ] {
        service.on(name, move |ctx| {
            let reply = reply.clone();
            async move { ctx.respond(Status::Ok, &reply).await.unwrap() }
        });
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let verdicts = Arc::new(AtomicUsize::new(0));
    let observed_verdicts = verdicts.clone();
    service.on("model.infer", move |ctx| {
        let calls = calls.clone();
        let verdicts = observed_verdicts.clone();
        async move {
            let req: InferRequest = ctx.payload().unwrap();
            let judge = req.messages.iter()
                .any(|m| m.content.contains("Critères: Verify the edit"));
            let text = if judge {
                verdicts.fetch_add(1, Ordering::SeqCst);
                match case {
                    Case::Contradictory => "NO, not YES",
                    _ => " YES ",
                }.to_owned()
            } else if req.messages.first().is_some_and(|m| m.content.starts_with("Tu es un critique.")) {
                "Check the task outcome before concluding.".to_owned()
            } else {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let response = match index {
                    0 => json!({"complexity":"complex","needs_plan":true,"reason":"sequential edit"}),
                    1 => json!({"action":"plan.update","args":{"nodes":[{"id":"edit","title":"Apply the fixture edit","status":"Pending"},{"id":"check","title":"Run verify","status":"Pending"}]}}),
                    2 => json!({"action":"fs.apply_patch","args":{"hunks":[{"path":"/host/demo/main.rs","diff":"// fixture update","replace_all":true}]}}),
                    3 => {
                        if case == Case::Accepted {
                            assert!(req.messages.iter().any(|m| m.role == "assistant" &&
                                serde_json::from_str::<serde_json::Value>(&m.content).is_ok_and(|v|
                                    v["action"] == "fs.apply_patch" && v["args"]["hunks"][0]["path"] == "/host/demo/main.rs"
                                )));
                            assert!(!req.messages.iter().any(|m| m.content.contains("output sans action JSON")));
                        }
                        json!({"action":"process.run","args":{"root":"demo","task":"verify"}})
                    }
                    4 if case == Case::LostPatchReply => json!({"action":"fs.apply_patch","args":{"hunks":[{"path":"/host/demo/main.rs","diff":"// second fixture update","replace_all":true}]}}),
                    4 => json!({"action":"goal.complete","args":{"summary":"Verified"}}),
                    5 if case == Case::LostPatchReply => json!({"action":"goal.complete","args":{"summary":"Verified"}}),
                    _ => json!({"action":"goal.fail","args":{"reason":"Verification refused"}}),
                };
                if index == 2 && case == Case::Accepted {
                    format!("<tool_call><function=fs.apply_patch><parameter=hunks>{}</parameter></function></tool_call>", response["args"]["hunks"])
                } else {
                    response.to_string()
                }
            };
            let stream = ctx.open_stream();
            stream.send(&TokenEvent::Delta { text }).await.unwrap();
            if judge && case == Case::Interrupted {
                stream.send(&TokenEvent::Error { message:"fixture interruption".into() }).await.unwrap();
            }
            if !(judge && case == Case::MissingDone) {
                stream.send(&TokenEvent::Done { prompt_tokens:30,generated_tokens:20,ttft_ms:1.0,tok_s:100.0 }).await.unwrap();
            }
            let status = if judge && case == Case::FailedStream {
                Status::InternalError
            } else {
                Status::Ok
            };
            stream.finish(status).await.unwrap();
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
    let home = std::env::temp_dir().join(format!("aos-workspace-verification-{case:?}-{stamp}"));
    std::fs::create_dir(&home).unwrap();
    let spec = json!({
        "agent_id":id,
        "goal":{"statement":"Modify the linked demo project and run its verify task.","success_criteria":["Verify the edit"],"max_steps":9,"timeout_secs":20},
        "model_id":"local:test",
        "caps":["fs.write:/host/demo/**","process.run:/host/demo/**"],
        "tools":["plan.update","fs.apply_patch","process.run"],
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
    assert!(events.iter().any(|event| matches!(event, AgentOutputEvent::Step(step)
        if step.action == "plan.update" && step.tool_result.contains("Exécute maintenant cette étape") && step.tool_result.contains("Apply the fixture edit"))), "{events:?}");
    for action in ["fs.apply_patch", "process.run"] {
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentOutputEvent::Step(step) if step.action == action)));
    }
    if case == Case::LostPatchReply {
        assert_eq!(patches.load(Ordering::SeqCst), 2);
        assert!(events.iter().any(|event| matches!(event, AgentOutputEvent::Step(step)
            if step.action == "fs.apply_patch" && step.tool_result.contains("execution_state") && step.tool_result.contains("unknown"))));
    }
    let pending = matches!(case, Case::Refused | Case::LostPatchReply);
    assert_eq!(
        verdicts.load(Ordering::SeqCst),
        usize::from(!pending),
        "{events:?}"
    );
    if pending {
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentOutputEvent::Step(step)
        if step.action == "goal.complete" && step.tool_result.contains("verify sur /host/demo"))));
    }
    let accepted = case == Case::Accepted;
    assert_eq!(
        events.iter().any(
            |event| matches!(event,AgentOutputEvent::Log{line} if line=="goal.complete : Verified")
        ),
        accepted
    );
    let expected = if accepted {
        AgentState::Done
    } else {
        AgentState::Failed
    };
    assert!(matches!(
        events.last(),
        Some(AgentOutputEvent::StateChanged {
            state
        }) if *state == expected
    ));
    service.abort();
    broker.abort();
    let home = home.canonicalize().unwrap();
    assert!(home.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    std::fs::remove_dir_all(home).unwrap();
}
