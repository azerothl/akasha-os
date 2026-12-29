//! Direct, context-free chat turns. Keep compound or ambiguous work on the supervisor.
use aos_ipc::BusClient;
use aos_proto::local_price::{price_reply, price_reply_with_discount, PriceReply};
use aos_proto::AuditAppendRequest;

pub(super) fn price(
    text: &str,
    history: &[(String, String)],
) -> Option<(PriceReply, &'static str)> {
    if let Some(reply) = price_reply(text) {
        let route = match reply {
            PriceReply::Computed(_) => "price",
            _ => "price_clarify",
        };
        return Some((reply, route));
    }
    // Only the adjacent question/clarification pair can consume a bare rate.
    let [.., (user, question), (assistant, prompt), (current, answer)] = history else {
        return None;
    };
    if user != "user"
        || assistant != "assistant"
        || current != "user"
        || answer != text
        || prompt != &PriceReply::MissingDiscount.into_text()
        || price_reply(question) != Some(PriceReply::MissingDiscount)
    {
        return None;
    }
    price_reply_with_discount(question, text).map(|r| (r, "price_resume"))
}

pub(super) fn question(text: &str) -> Option<(&'static str, &'static str)> {
    if aos_agent::assess::is_brief_definition(text) {
        return Some((
            "definition",
            aos_agent::assess::BRIEF_DEFINITION_INSTRUCTION,
        ));
    }
    let lower = text.trim().strip_suffix('?')?.trim_end().to_lowercase();
    let subject = [
        "quelle est la capitale de la ",
        "quelle est la capitale du ",
        "quelle est la capitale des ",
        "quelle est la capitale de ",
        "what is the capital of ",
        "combien de côtés a un ",
        "combien de côtés a une ",
        "how many sides does a ",
        "how many sides does an ",
    ]
    .iter()
    .find_map(|prefix| lower.strip_prefix(prefix))?;
    let noun = if lower.starts_with("how many") {
        subject.strip_suffix(" have")?
    } else {
        subject
    };
    if !(2..=48).contains(&noun.chars().count())
        || !noun
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(char::is_alphabetic))
        || matches!(
            noun,
            "pays" | "country" | "this" | "that" | "ça" | "cela" | "figure" | "shape"
        )
    {
        return None;
    }
    Some(("fact", "Réponds directement en une phrase dans la langue de la question. Si une précision manque, demande-la."))
}

// Count foreground answer calls only. Do not retain prompts, results or model reasoning.
pub(super) async fn trace(bus: &BusClient, session: &str, route: &str, calls: u8) {
    let entry = AuditAppendRequest {
        trace_id: session.into(),
        actor: "human:ui".into(),
        action: "chat.route".into(),
        target: "direct".into(),
        detail: serde_json::json!({"route":route,"turns":1,"model_calls":calls,"delegated":false}),
    };
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        bus.call::<_, bool>("audit.append", &entry, vec![]),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    const REQUEST: &str = "Un abonnement coûte 80 euros. Une remise s'applique, puis on ajoute 5 euros de frais. Quel est le total ?";

    #[test]
    fn clarification_can_resume_only_its_own_question() {
        let (reply, route) = price(REQUEST, &[]).unwrap();
        assert_eq!(route, "price_clarify");
        let mut history = vec![
            ("user".into(), REQUEST.into()),
            ("assistant".into(), reply.into_text()),
            ("user".into(), "25 %".into()),
        ];
        let (answer, route) = price("25 %", &history).unwrap();
        assert_eq!(route, "price_resume");
        assert!(answer.into_text().contains("65 €"));
        assert!(price("25 %", &[]).is_none());
        assert!(price("30 %", &history).is_none());
        history[1].1 = "Another question".into();
        assert!(price("25 %", &history).is_none());
    }

    #[test]
    fn direct_facts_leave_research_and_context_on_the_supervisor() {
        for q in [
            "Quelle est la capitale du Japon ?",
            "How many sides does an octagon have?",
            "What is the capital of Japan?",
            "Combien de côtés a un pentagone ?",
        ] {
            assert_eq!(question(q).unwrap().0, "fact");
        }
        for q in [
            "Quelle est la capitale de ce pays ?",
            "Quelle est la capitale du Japon ? Vérifie sur le web.",
            "What is the capital of France and Italy?",
            "Combien de côtés a une figure ?",
            "Liste les modules puis recherche sur le web.",
            "How many sides does this have?",
        ] {
            assert!(question(q).is_none(), "{q}");
        }
    }
    #[tokio::test]
    async fn direct_chat_records_routes_and_never_asks_for_modules() {
        use super::super::{handle_cmd, Cmd, Evt};
        use aos_ipc::{BusService, Status};
        use aos_proto::{InferRequest, TokenEvent};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let broker = tokio::spawn(aos_ipc::broker::serve(listener));
        let routes = Arc::new(Mutex::new(Vec::new()));
        let reports = routes.clone();
        let mut service = BusService::new("direct-chat-test");
        service.on("audit.append", move |ctx| {
            let reports = reports.clone();
            async move {
                let req: AuditAppendRequest = ctx.payload().unwrap();
                assert_eq!(req.action, "chat.route");
                assert_eq!(req.trace_id, "fixture");
                reports.lock().unwrap().push(req.detail);
                ctx.respond(Status::Ok, &true).await.unwrap();
            }
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        service.on("model.infer", move |ctx| {
            let seen = seen.clone();
            async move {
                let req: InferRequest = ctx.payload().unwrap();
                seen.lock().unwrap().push(req);
                let stream = ctx.open_stream();
                stream
                    .send(&TokenEvent::Delta {
                        text: "Tokyo".into(),
                    })
                    .await
                    .unwrap();
                stream
                    .send(&TokenEvent::Done {
                        prompt_tokens: 20,
                        generated_tokens: 1,
                        ttft_ms: 1.0,
                        tok_s: 1.0,
                    })
                    .await
                    .unwrap();
                stream.finish(Status::Ok).await.unwrap();
            }
        });
        let forbidden = Arc::new(std::sync::atomic::AtomicBool::new(false));
        for intent in ["module.list", "agent.spawn"] {
            let seen = forbidden.clone();
            service.on(intent, move |ctx| {
                let seen = seen.clone();
                async move {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    ctx.respond(Status::Ok, &serde_json::json!([]))
                        .await
                        .unwrap();
                }
            });
        }
        let address = addr.clone();
        let server = tokio::spawn(async move { service.serve(&address).await });
        let bus = BusClient::connect(&addr, "ui-egui").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            for intent in ["model.infer", "audit.append", "module.list", "agent.spawn"] {
                while !bus.lookup(intent).await.unwrap() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await
        .unwrap();
        let mut history = Vec::new();
        for (text, expected) in [
            (REQUEST, "pourcentage"),
            ("25 %", "65 €"),
            ("Quelle est la capitale du Japon ?", "Tokyo"),
        ] {
            history.push(("user".into(), text.to_owned()));
            let (tx, rx) = std::sync::mpsc::channel();
            let command = Cmd::Chat {
                session_id: "fixture".into(),
                history: history.clone(),
                user_text: text.into(),
                images: vec![],
                documents: vec![],
                model_id: None,
                auto_remember: false,
                instincts_in_session: false,
                max_steps: 10,
                routing: "auto".into(),
                language: "fr".into(),
                canvas_open: false,
                illustration_open: false,
                canvas_aspect: aos_proto::CanvasAspect::Square,
                deep_thinking: false,
                skip_session_append: false,
            };
            tokio::time::timeout(
                Duration::from_secs(5),
                Box::pin(handle_cmd(bus.clone(), tx, Default::default(), command)),
            )
            .await
            .unwrap();
            let answer = rx
                .try_iter()
                .find_map(|evt| match evt {
                    Evt::Done { text, .. } => Some(text),
                    _ => None,
                })
                .unwrap();
            assert!(answer.contains(expected), "{answer}");
            history.push(("assistant".into(), answer));
        }
        broker.abort();
        server.abort();
        assert!(!forbidden.load(std::sync::atomic::Ordering::SeqCst));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].tools.is_empty());
        assert_eq!(requests[0].messages.len(), 2);
        let routes = routes.lock().unwrap();
        assert_eq!(routes.len(), 3);
        for (row, (route, calls)) in
            routes
                .iter()
                .zip([("price_clarify", 0), ("price_resume", 0), ("fact", 1)])
        {
            assert_eq!(row["route"], route);
            assert_eq!(row["model_calls"], calls);
            assert_eq!(row["delegated"], false);
        }
    }
}
