//! Process-level fixture for tools explicitly requested by the user.
//! The model, module inventory and search service are scripted; the worker is real.
use aos_agent::{intents, ReportPayload};
use aos_ipc::{BusClient, BusService, Status};
use aos_proto::{AgentOutputEvent, AgentState, InferRequest, TokenEvent, WebSearchRequest};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

#[tokio::test]
async fn explicit_tools_are_executed_or_refused_in_the_worker_trace() {
    replay("allow", false).await;
    replay("deny", true).await;
}

async fn replay(network: &str, offline: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let broker = tokio::spawn(aos_ipc::broker::serve(listener));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut service = BusService::new("tools-probe");
    let captured = events.clone();
    service.on(intents::REPORT, move |ctx| {
        let captured = captured.clone();
        async move {
            let payload: ReportPayload = ctx.payload().unwrap();
            captured.lock().await.push(payload.event);
            ctx.respond(Status::Ok, &true).await.unwrap();
        }
    });
    service.on("module.list", move |ctx| async move {
        ctx.respond(
            Status::Ok,
            &json!([{"name":"fixture-notes","version":"0.0.1",
            "granted_caps":[],"tools":[],"quarantined":false}]),
        )
        .await
        .unwrap();
    });
    let web = Arc::new(Mutex::new(Vec::new()));
    let observed = web.clone();
    service.on("web.search", move |ctx| {
        let observed = observed.clone();
        async move {
            let req: WebSearchRequest = ctx.payload().unwrap();
            observed.lock().await.push(req);
            ctx.respond(
                Status::Ok,
                &json!({"results":[{"title":"Fixture result",
                "url":"https://example.test/wasm","snippet":"Example search fixture"}]}),
            )
            .await
            .unwrap();
        }
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    service.on("model.infer", move |ctx| {
        let observed = observed.clone();
        async move {
            let req: InferRequest = ctx.payload().unwrap();
            let index = observed.fetch_add(1, Ordering::SeqCst);
            let result = match index {
                0 => json!({"complexity":"complex","needs_plan":true,"reason":"two explicit steps"}),
                1 => {
                    let has_web = req.tools.iter().any(|t| t["function"]["name"] == "web.search");
                    assert_eq!(has_web, !offline);
                    assert!(req.tools.iter().any(|t| t["function"]["name"] == "module.list"));
                    json!({"action":"plan.update","args":{"nodes":[{"id":"inventory","title":"Inventory","status":"Pending"},{"id":"research","title":"Research","status":"Pending"}]}})
                }
                2 => json!({"action":"module.list","args":{}}),
                3 => json!({"action":"web.search","args":{"query":"WebAssembly module isolation"}}),
                _ => json!({"action":"goal.complete","args":{"summary":"Inventory and search fixture checked."}}),
            };
            let stream = ctx.open_stream();
            stream.send(&TokenEvent::Delta { text: result.to_string() }).await.unwrap();
            stream.send(&TokenEvent::Done { prompt_tokens:30,generated_tokens:20,ttft_ms:1.0,tok_s:100.0 }).await.unwrap();
            stream.finish(Status::Ok).await.unwrap();
        }
    });
    let service_address = address.clone();
    let service = tokio::spawn(async move { service.serve(&service_address).await });
    let bus = BusClient::connect(&address, "probe-listener")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !bus.lookup("model.infer").await.unwrap()
            || !bus.lookup("module.list").await.unwrap()
            || !bus.lookup("web.search").await.unwrap()
            || !bus.lookup(intents::REPORT).await.unwrap()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let id = "agent-explicit-tools-probe";
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!(
        "aos-explicit-tools-{}-{network}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir(&home).unwrap();
    let spec = json!({"agent_id":id,"goal":{"statement":"Liste les modules installés puis recherche sur le web l'isolation des modules WebAssembly.","max_steps":9,"timeout_secs":20},
        "model_id":"local:test","skills":["planner"],"tools":["module.list","web.search"],"policy":{"net":network}});
    let spec_path = home.join("spec.json");
    std::fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aos-agent-worker"));
    command
        .args(["--agent-id", id, "--bus", &address, "--spec-path"])
        .arg(&spec_path)
        .env("AOS_HOME", &home)
        .current_dir(&home)
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(25), command.status())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    let events = events.lock().await;
    let steps = events
        .iter()
        .filter_map(|event| match event {
            AgentOutputEvent::Step(step) => Some(step),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentOutputEvent::PlanUpdated { .. })));
    assert!(matches!(
        events.last(),
        Some(AgentOutputEvent::StateChanged {
            state: AgentState::Done
        })
    ));
    let assessment = steps
        .iter()
        .find(|step| step.action == "task.assess")
        .unwrap();
    assert_eq!(assessment.args["model_calls"], 1);
    assert_eq!(assessment.args["needs_plan"], true);
    let module = steps
        .iter()
        .find(|step| step.action == "module.list")
        .unwrap();
    assert!(module.tool_result.contains("fixture-notes"));
    let search = steps
        .iter()
        .find(|step| step.action == "web.search")
        .unwrap();
    let web = web.lock().await;
    assert_eq!(web.len(), usize::from(!offline));
    if offline {
        assert!(search.tool_result.contains("net:deny"));
    } else {
        assert_eq!(web[0].query, "WebAssembly module isolation");
        assert!(search.tool_result.contains("Fixture result"));
    }
    assert!(calls.load(Ordering::SeqCst) >= 5);
    service.abort();
    broker.abort();
    let resolved = home.canonicalize().unwrap();
    let temp = std::env::temp_dir().canonicalize().unwrap();
    assert_eq!(resolved.parent(), Some(temp.as_path()));
    assert!(resolved
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("aos-explicit-tools-"));
    std::fs::remove_dir_all(resolved).unwrap();
}
