//! `aos-platformd` — daemon plateforme P2 : audit, storage, memory, modules.
//!
//! Usage : `aos-platformd [config.yaml]` (défaut `demo/platformd.dev.yaml`).

use aos_ipc::BusService;
use aos_platform::subsystem::{PlatformConfig, PlatformSubsystem};
use aos_proto::*;

#[tokio::main]
async fn main() {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "demo/platformd.dev.yaml".to_string());
    let config = PlatformConfig::load(&config_path).expect("config platformd");
    let sub = PlatformSubsystem::open(&config).expect("ouverture plateforme");
    eprintln!("[aos-platformd] bus {}", config.bus);

    // Client bus : forwarding de l'audit vers aos-auditd (P4.4).
    match aos_ipc::BusClient::connect(&config.bus, "platformd").await {
        Ok(bus) => sub.set_bus(bus),
        Err(e) => eprintln!("[aos-platformd] bus injoignable ({e}) — audit local uniquement"),
    }

    let mut svc = BusService::new("platformd");

    // Note P4.4 : `audit.append` is served by `aos-auditd`.
    aos_platform::intents::register_audit_and_fs(&mut svc, &sub);
    aos_platform::semantic_consolidation::register(&mut svc, sub.clone());

    // --- mem.* ---
    {
        let s = sub.clone();
        svc.on("mem.working_set", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemWorkingRequest>() {
                    Ok(req) => {
                        s.mem
                            .lock()
                            .unwrap()
                            .working_set(&req.agent_id, req.messages);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.working_get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemWorkingRequest>() {
                    Ok(req) => {
                        let msgs = s.mem.lock().unwrap().working_get(&req.agent_id);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &msgs).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.episodic_write", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemEpisodicWriteRequest>() {
                    Ok(req) => {
                        let s2 = s.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            let vector = s2.embed_text(&req.text).unwrap_or_default();
                            let kind = req
                                .kind
                                .as_deref()
                                .map(aos_platform::memory::MemoryKind::parse)
                                .unwrap_or_default();
                            let mut mem = s2.mem.lock().unwrap();
                            let (id, auto) = if req.auto_link {
                                mem.episodic_write_auto_link(
                                    &req.namespace,
                                    &req.text,
                                    req.metadata,
                                    vector,
                                    req.pinned,
                                    kind,
                                    req.auto_link_threshold,
                                )
                            } else {
                                let id = mem.episodic_write_kind(
                                    &req.namespace,
                                    &req.text,
                                    req.metadata,
                                    vector,
                                    req.pinned,
                                    kind,
                                );
                                (id, Vec::new())
                            };
                            Ok::<_, String>(MemRememberResponse {
                                id,
                                auto_relations: auto,
                            })
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        match r {
                            Ok(resp) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.episodic_query", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemEpisodicQueryRequest>() {
                    Ok(req) => {
                        let s2 = s.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            let vector = s2.embed_text(&req.query).unwrap_or_default();
                            let namespace = req.namespace.as_deref();
                            let mut hits = s2.mem.lock().unwrap().episodic_query(
                                &vector,
                                req.k,
                                namespace,
                            );
                            if hits.is_empty() && vector.is_empty() {
                                let terms: Vec<String> = req
                                    .query
                                    .split_whitespace()
                                    .map(|term| term.to_lowercase())
                                    .filter(|term| term.len() > 1)
                                    .collect();
                                hits = s2
                                    .mem
                                    .lock()
                                    .unwrap()
                                    .list(namespace.unwrap_or(""), false)
                                    .into_iter()
                                    .filter(|hit| {
                                        let haystack = hit.text.to_lowercase();
                                        terms.is_empty()
                                            || terms.iter().all(|term| haystack.contains(term))
                                    })
                                    .take(req.k.max(1))
                                    .collect();
                            }
                            Ok::<_, String>(hits)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        match r {
                            Ok(hits) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &hits).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.episodic_delete", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemEpisodicDeleteRequest>() {
                    Ok(req) => {
                        let result = {
                            let mut mem = s.mem.lock().unwrap();
                            if let Some(id) = req.id {
                                let ok = mem.episodic_delete(id);
                                serde_json::json!({"deleted": ok, "count": if ok { 1 } else { 0 }})
                            } else if let (Some(ns), Some(key), Some(val)) = (
                                req.namespace.as_deref(),
                                req.meta_key.as_deref(),
                                req.meta_value.as_deref(),
                            ) {
                                let n = mem.episodic_delete_by_meta(ns, key, val);
                                serde_json::json!({"deleted": n > 0, "count": n})
                            } else {
                                drop(mem);
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::BadRequest,
                                        "id ou (namespace + meta_key + meta_value) requis",
                                    )
                                    .await;
                                return;
                            }
                        };
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &result).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.export", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemWorkingRequest>() {
                    Ok(req) => {
                        let entries = s.mem.lock().unwrap().export(&req.agent_id);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &entries).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.wipe", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemWorkingRequest>() {
                    Ok(req) => {
                        let result = s.mem.lock().unwrap().wipe_checked(&req.agent_id);
                        match result {
                            Ok(n) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &n).await; }
                            Err(error) => { let _ = ctx.respond_error(aos_ipc::msg::Status::InternalError, &error).await; }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    {
        let s = sub.clone();
        svc.on("mem.stats", move |ctx| {
            let s = s.clone();
            async move {
                let (total, namespaces, working) = s.mem.lock().unwrap().stats();
                let _ = ctx
                    .respond(
                        aos_ipc::msg::Status::Ok,
                        &MemStats {
                            episodic_total: total,
                            namespaces,
                            working_agents: working,
                        },
                    )
                    .await;
            }
        });
    }

    // --- mem.shared_* / mem.user.* / mem.context (PC.7) ---
    {
        let s = sub.clone();
        svc.on("mem.shared_read", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemSharedReadRequest>() {
                    Ok(req) => {
                        let v = s.mem.lock().unwrap().shared_read(&req.name);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.shared_write", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemSharedWriteRequest>() {
                    Ok(req) => {
                        s.mem.lock().unwrap().shared_write(&req.name, req.value);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.user.remember", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemUserRememberRequest>() {
                    Ok(req) => {
                        let emb = s.embed_text(&req.text).unwrap_or_default();
                        let resp = {
                            let mut mem = s.mem.lock().unwrap();
                            let (id, auto) = if req.auto_link {
                                mem.episodic_write_auto_link(
                                    "user:default",
                                    &req.text,
                                    req.metadata,
                                    emb,
                                    req.pinned,
                                    aos_platform::memory::MemoryKind::Fact,
                                    req.auto_link_threshold,
                                )
                            } else {
                                let id = mem.episodic_write(
                                    "user:default",
                                    &req.text,
                                    req.metadata,
                                    emb,
                                    req.pinned,
                                );
                                (id, Vec::new())
                            };
                            MemRememberResponse {
                                id,
                                auto_relations: auto,
                            }
                        };
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.user.recall", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemUserRecallRequest>() {
                    Ok(req) => {
                        let emb = s.embed_text(&req.query).unwrap_or_default();
                        let hits =
                            s.mem
                                .lock()
                                .unwrap()
                                .episodic_query(&emb, req.k, Some("user:default"));
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &hits).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.context", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemContextRequest>() {
                    Ok(req) => {
                        let emb = s.embed_text(&req.query).unwrap_or_default();
                        let sess_ns = req.session_id.as_ref().map(|id| format!("session:{id}"));
                        let memory_ns = req.namespace.as_deref();
                        let product_k = if req.product_k == 0 { 4 } else { req.product_k };
                        let user_doc_k = if req.user_doc_k == 0 {
                            3
                        } else {
                            req.user_doc_k
                        };
                        let (session_hits, user_hits, product_hits, user_doc_hits, objects, object_relations, memory_warnings, shadow) = {
                            let mut mem = s.mem.lock().unwrap();
                            let session_hits = if let Some(ref ns) = sess_ns {
                                mem.episodic_query(&emb, req.k, Some(ns))
                            } else {
                                Vec::new()
                            };
                            let user_hits = match memory_ns {
                                Some(namespace) => mem.episodic_query(&emb, req.k, Some(namespace)),
                                None => mem.context_user_hits(&emb, req.k),
                            };
                            let product_hits =
                                aos_platform::product_rag::recall(&mem, &emb, product_k);
                            let user_doc_hits =
                                aos_platform::user_docs::recall(&mem, &emb, user_doc_k);
                            let shadow = if mem.memory_v2_shadow_enabled() {
                                Some(mem.shadow_compare(&emb, req.k, memory_ns))
                            } else {
                                None
                            };
                            let objects = if mem.memory_v2_enabled() {
                                mem.object_query(&emb, req.k, memory_ns)
                            } else {
                                Vec::new()
                            };
                            let ids = objects.iter().map(|object| object.id).collect::<std::collections::HashSet<_>>();
                            let object_relations = mem.object_relations_for(&ids);
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let memory_warnings = objects
                                .iter()
                                .filter(|object| object.temporal.valid_to.is_some_and(|to| to < now))
                                .map(|object| format!("objet mémoire {} expiré ou à revalider", object.id))
                                .collect();
                            (session_hits, user_hits, product_hits, user_doc_hits, objects, object_relations, memory_warnings, shadow)
                        };
                        let mut prompt_block = String::new();
                        let product_block =
                            aos_platform::product_rag::format_prompt_block(&product_hits);
                        if !product_block.is_empty() {
                            prompt_block.push_str(&product_block);
                        }
                        let user_doc_block =
                            aos_platform::user_docs::format_prompt_block(&user_doc_hits);
                        if !user_doc_block.is_empty() {
                            if !prompt_block.is_empty() {
                                prompt_block.push('\n');
                            }
                            prompt_block.push_str(&user_doc_block);
                        }
                        if !session_hits.is_empty() {
                            prompt_block.push_str("Mémoire session:\n");
                            for h in &session_hits {
                                prompt_block.push_str(&format!("- {}\n", h.text));
                            }
                        }
                        if !user_hits.is_empty() {
                            let structured = {
                                let mem = s.mem.lock().unwrap();
                                mem.bootstrap_block(&user_hits)
                            };
                            if structured.is_empty() {
                                prompt_block.push_str("Mémoire long terme utilisateur:\n");
                                for h in &user_hits {
                                    prompt_block.push_str(&format!("- {}\n", h.text));
                                }
                            } else {
                                prompt_block.push_str("Mémoire long terme utilisateur:\n");
                                prompt_block.push_str(&structured);
                            }
                        }
                        if !objects.is_empty() {
                            prompt_block.push_str(&aos_platform::memory::format_cognitive_objects_for_prompt(
                                &objects,
                            ));
                        }
                        if let Ok(semantic) = aos_platform::semantic_consolidation::context(
                            &s, req.namespace.as_deref().unwrap_or("user:default"), &req.query,
                            &ctx.intent.from, &ctx.intent.caps,
                        ).await { prompt_block.push_str(&semantic); }
                        let _ = ctx
                            .respond(
                                aos_ipc::msg::Status::Ok,
                                &MemContextResponse {
                                    session_hits,
                                    user_hits,
                                    product_hits,
                                    user_doc_hits,
                                    prompt_block,
                                    objects,
                                    object_relations,
                                    memory_warnings,
                                    shadow,
                                },
                            )
                            .await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- user.library.* (personal document library) ---
    {
        let memory_dir = config.memory_dir.clone();
        svc.on("user.library.list", move |ctx| {
            let memory_dir = memory_dir.clone();
            async move {
                let docs = aos_platform::user_docs::list_docs(std::path::Path::new(&memory_dir));
                let _ = ctx
                    .respond(aos_ipc::msg::Status::Ok, &UserLibraryListResponse { docs })
                    .await;
            }
        });
    }
    {
        let s = sub.clone();
        let memory_dir = config.memory_dir.clone();
        svc.on("user.library.add", move |ctx| {
            let s = s.clone();
            let memory_dir = memory_dir.clone();
            async move {
                match ctx.payload::<UserLibraryAddRequest>() {
                    Ok(req) => {
                        let path = req.path.clone();
                        let mem_dir = memory_dir.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            aos_platform::user_docs::add_document(
                                &s,
                                std::path::Path::new(&mem_dir),
                                &path,
                            )
                        })
                        .await;
                        match result {
                            Ok(Ok((doc, chunks))) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &UserLibraryAddResponse { doc, chunks },
                                    )
                                    .await;
                            }
                            Ok(Err(e)) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e)
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &format!("user.library.add: {e}"),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        let memory_dir = config.memory_dir.clone();
        svc.on("user.library.remove", move |ctx| {
            let s = s.clone();
            let memory_dir = memory_dir.clone();
            async move {
                match ctx.payload::<UserLibraryRemoveRequest>() {
                    Ok(req) => {
                        let id = req.id.clone();
                        let mem_dir = memory_dir.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            aos_platform::user_docs::remove_document(
                                &s,
                                std::path::Path::new(&mem_dir),
                                &id,
                            )
                        })
                        .await;
                        match result {
                            Ok(Ok(())) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &UserLibraryRemoveResponse { ok: true },
                                    )
                                    .await;
                            }
                            Ok(Err(e)) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e)
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &format!("user.library.remove: {e}"),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- mem.extract (E14 / Preview 0.5) — post-turn chat → LT memory ---
    {
        let s = sub.clone();
        svc.on("mem.extract", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemExtractRequest>() {
                    Ok(req) => match run_mem_extract(&s, req).await {
                        Ok(resp) => {
                            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                        }
                        Err(e) => {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                .await;
                        }
                    },
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- mem.sweep — daily replay of today's sessions (Preview) ---
    {
        let s = sub.clone();
        svc.on("mem.sweep", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemSweepRequest>() {
                    Ok(req) => match run_mem_sweep(&s, req).await {
                        Ok(resp) => {
                            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                        }
                        Err(e) => {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                .await;
                        }
                    },
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.sweep.status", move |ctx| {
            let s = s.clone();
            async move {
                let mem_dir = s.mem.lock().unwrap().dir().to_path_buf();
                let state = aos_platform::mem_sweep::SweepState::load(&mem_dir);
                let status = MemSweepStatus {
                    last_pass_ms: state.last_pass_ms,
                    last_local_day_key: state.last_local_day_key,
                    relations_created: state.relations_created,
                };
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &status).await;
            }
        });
    }

    // --- skill.pass — nightly pattern scan → morning skill card (Preview 0.15) ---
    {
        let s = sub.clone();
        svc.on("skill.pass", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillPassRequest>() {
                    Ok(req) => match run_skill_pass(&s, req).await {
                        Ok(resp) => {
                            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                        }
                        Err(e) => {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                .await;
                        }
                    },
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("skill.pass.pending", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillPassRequest>() {
                    Ok(req) => {
                        let offset = req
                            .tz_offset_minutes
                            .unwrap_or_else(aos_platform::mem_sweep::system_tz_offset_minutes);
                        let now = sweep_now_ms();
                        let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
                        let state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);
                        // The daemon's night ticker is deliberately best-effort: the
                        // desktop host may be closed overnight. Catch up on the first
                        // morning read so the feature does not depend on an external
                        // scheduler or a permanently running heartbeat.
                        let day_key = aos_platform::skill_pass::local_day_key(now, offset);
                        if aos_platform::maintenance::daily_job_due(
                            &state.last_pass_local_day_key,
                            &day_key,
                            now,
                            offset,
                            aos_platform::maintenance::DailyWindow {
                                start_hour: aos_platform::skill_pass::MORNING_SURFACE_HOUR,
                                end_hour_exclusive: None,
                            },
                        ) {
                            let catch_up = SkillPassRequest {
                                tz_offset_minutes: Some(offset),
                                force: false,
                            };
                            if let Err(e) = run_skill_pass(&s, catch_up).await {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                                return;
                            }
                        }
                        let state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);
                        let offer =
                            aos_platform::skill_pass::pending_surface_offer(&state, now, offset)
                                .map(aos_platform::skill_pass::candidate_to_pending_offer);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &offer).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("skill.pass.dismiss", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillPassDismissRequest>() {
                    Ok(req) => {
                        let offset = req
                            .tz_offset_minutes
                            .unwrap_or_else(aos_platform::mem_sweep::system_tz_offset_minutes);
                        let now = sweep_now_ms();
                        let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
                        let mut state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);
                        aos_platform::skill_pass::dismiss_for_today(
                            &mut state,
                            &req.pattern_id,
                            now,
                            offset,
                        );
                        let _ = state.save(&skills_dir);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &()).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("skill.pass.create", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillPassCreateRequest>() {
                    Ok(req) => {
                        let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
                        let mut state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);
                        let candidate = state
                            .pending
                            .as_ref()
                            .filter(|c| c.pattern_id == req.pattern_id)
                            .cloned();
                        let Some(candidate) = candidate else {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::BadRequest,
                                    "skill.pass: candidat introuvable",
                                )
                                .await;
                            return;
                        };
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let create_result = {
                            let skills = s.skills.lock().unwrap();
                            aos_platform::skill_pass::create_skill_from_candidate(
                                &skills, &candidate, &actor,
                            )
                        };
                        match create_result {
                            Ok(info) => {
                                let now = sweep_now_ms();
                                aos_platform::skill_pass::mark_created_and_promote(
                                    &mut state,
                                    &skills_dir,
                                    &req.pattern_id,
                                    now,
                                );
                                let _ = state.save(&skills_dir);
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor,
                                    action: "skill.pass.create".into(),
                                    target: info.name.clone(),
                                    detail: serde_json::json!({
                                        "pattern_id": req.pattern_id,
                                        "label_en": candidate.label_en,
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &info).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- skill.pass.consider — in-session pressure / steer (E22) ---
    {
        let s = sub.clone();
        svc.on("skill.pass.consider", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillPassConsiderRequest>() {
                    Ok(req) => match run_skill_pass_consider(&s, req).await {
                        Ok(resp) => {
                            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                        }
                        Err(e) => {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                .await;
                        }
                    },
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("instinct.active", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<InstinctActiveRequest>() {
                    Ok(req) => {
                        let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
                        let store = aos_platform::instincts::InstinctStore::load(&skills_dir);
                        let max = req.max.unwrap_or(3) as usize;
                        let min_c = req
                            .min_confidence
                            .unwrap_or(aos_platform::instincts::MIN_INJECT_CONFIDENCE);
                        let instincts =
                            aos_platform::instincts::active_for_inject(&store, max, min_c);
                        let _ = ctx
                            .respond(
                                aos_ipc::msg::Status::Ok,
                                &InstinctActiveResponse { instincts },
                            )
                            .await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("instinct.list", move |ctx| {
            let s = s.clone();
            async move {
                let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
                let store = aos_platform::instincts::InstinctStore::load(&skills_dir);
                let _ = ctx
                    .respond(
                        aos_ipc::msg::Status::Ok,
                        &InstinctListResponse {
                            instincts: store.instincts,
                        },
                    )
                    .await;
            }
        });
    }

    // --- mem.relate / neighbors / list / update (E6 / Preview 0.4) ---
    {
        let s = sub.clone();
        svc.on("mem.relate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemRelateRequest>() {
                    Ok(req) => {
                        let result = s.mem.lock().unwrap().relate(req.from, req.rel, req.to);
                        match result {
                            Ok(edge) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &edge).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.unrelate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemUnrelateRequest>() {
                    Ok(req) => {
                        let ok = s.mem.lock().unwrap().unrelate(req.from, req.rel, req.to);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &ok).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.neighbors", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemNeighborsRequest>() {
                    Ok(req) => {
                        let hits = s.mem.lock().unwrap().neighbors(req.id, req.rel);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &hits).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.list", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemListRequest>() {
                    Ok(req) => {
                        let hits = s
                            .mem
                            .lock()
                            .unwrap()
                            .list(&req.namespace, req.include_superseded);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &hits).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.update", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemUpdateRequest>() {
                    Ok(req) => {
                        let s2 = s.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            let vector = s2.embed_text(&req.text)?;
                            s2.mem.lock().unwrap().update(
                                req.id,
                                &req.text,
                                req.metadata,
                                req.pinned,
                                req.supersede,
                                vector,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        match r {
                            Ok((id, auto)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &MemRememberResponse {
                                            id,
                                            auto_relations: auto,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- Memory V2 semantic objects / graph (feature flag AOS_MEMORY_V2) ---
    {
        let s = sub.clone();
        svc.on("mem.object.create", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemObjectCreateRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let s2 = s.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            let embedding = s2.embed_text(&req.content).unwrap_or_default();
                            s2.mem.lock().unwrap().object_create(req, embedding)
                        }).await.unwrap_or_else(|e| Err(e.to_string()));
                        match r {
                            Ok(object) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &object).await; }
                            Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.object.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemObjectGetRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let result = { s.mem.lock().unwrap().object_get(req.id) };
                        match result {
                            Some(object) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &object).await; }
                            None => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "objet mémoire inconnu").await; }
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.object.list", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemObjectListRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let objects = s.mem.lock().unwrap().object_list(&req);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &objects).await;
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.object.update", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemObjectUpdateRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let new_embedding = req
                            .content
                            .as_deref()
                            .and_then(|content| s.embed_text(content).ok());
                        let result = {
                            let mut mem = s.mem.lock().unwrap();
                            let result = mem.object_update(req);
                            if result.is_ok() {
                                if let Some(embedding) = new_embedding {
                                    let id = result.as_ref().map(|object| object.id).unwrap_or(0);
                                    let _ = mem.object_set_embedding(id, embedding);
                                    mem.object_get(id).ok_or_else(|| "objet mémoire inconnu".to_string())
                                } else {
                                    result
                                }
                            } else {
                                result
                            }
                        };
                        match result {
                            Ok(object) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &object).await; }
                            Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.object.relate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemObjectRelateRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let exists = {
                            let mem = s.mem.lock().unwrap();
                            mem.object_get(req.from).is_some() && mem.object_get(req.to).is_some()
                        };
                        if exists {
                            let result = s.mem.lock().unwrap().relate_v2(req.from, req.kind, req.to, req.confidence, req.source_refs);
                            match result {
                                Ok(relation) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &relation).await; }
                                Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                            }
                        } else {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "objet mémoire inconnu pour relation").await;
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.graph.query", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemGraphQueryRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let response = s.mem.lock().unwrap().graph_query(&req);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &response).await;
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.timeline", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemTimelineRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let response = s.mem.lock().unwrap().timeline(&req);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &response).await;
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.explain", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemExplainRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let response = s.mem.lock().unwrap().explain(&req);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &response).await;
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.revalidate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemRevalidateRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let result = { s.mem.lock().unwrap().object_revalidate(req) };
                        match result {
                            Ok(object) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &object).await; }
                            Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.decision.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemObjectGetRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let result = { s.mem.lock().unwrap().object_get(req.id) };
                        match result {
                            Some(object) if object.kind == MemoryObjectKind::Decision => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &object).await; }
                            Some(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "l'objet n'est pas une décision").await; }
                            None => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "décision inconnue").await; }
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.narrative.generate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemNarrativeRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let result = { s.mem.lock().unwrap().narrative_generate(&req) };
                        match result {
                            Ok(object) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &object).await; }
                            Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                        }
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.shadow.metrics", move |ctx| {
            let s = s.clone();
            async move {
                let metrics = {
                    let mem = s.mem.lock().unwrap();
                    mem.memory_v2_shadow_enabled().then(|| mem.shadow_metrics())
                };
                let Some(metrics) = metrics else {
                    let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 shadow désactivé (AOS_MEMORY_V2_SHADOW=1)").await;
                    return;
                };
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &metrics).await;
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.migration.status", move |ctx| {
            let s = s.clone();
            async move {
                let report = {
                    let mem = s.mem.lock().unwrap();
                    (mem.memory_v2_enabled() || mem.memory_v2_shadow_enabled()).then(|| mem.migration_report())
                };
                let Some(report) = report else {
                    let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1 ou AOS_MEMORY_V2_SHADOW=1)").await;
                    return;
                };
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &report).await;
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("mem.mind_palace.query", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<MemMindPalaceRequest>() {
                    Ok(req) => {
                        if !s.mem.lock().unwrap().memory_v2_enabled() {
                            let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "Memory V2 désactivée (AOS_MEMORY_V2=1)").await;
                            return;
                        }
                        let response = s.mem.lock().unwrap().mind_palace_query(&req);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &response).await;
                    }
                    Err(_) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await; }
                }
            }
        });
    }

    // --- chat.session.* (PC.6) ---
    {
        let s = sub.clone();
        svc.on("chat.session.create", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionCreateRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().create(req.title, req.model_id);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.list", move |ctx| {
            let s = s.clone();
            async move {
                let result = s.sessions.lock().unwrap().list(false);
                match result {
                    Ok(list) => {
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &list).await;
                    }
                    Err(e) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::InternalError, &e.to_string())
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionIdRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().get(&req.session_id);
                        match result {
                            Ok((meta, messages)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &ChatSessionGetResponse { meta, messages },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.append", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionAppendRequest>() {
                    Ok(req) => {
                        let append_res = s.sessions.lock().unwrap().append(
                            &req.session_id,
                            &req.role,
                            &req.content,
                            req.attachments.clone(),
                            req.speaker_id.clone(),
                            req.speaker_name.clone(),
                            req.thinking.clone(),
                        );
                        match append_res {
                            Ok(msg) => {
                                let wm = {
                                    let sessions = s.sessions.lock().unwrap();
                                    sessions.get(&req.session_id).ok().map(|(_, messages)| {
                                        messages
                                            .iter()
                                            .rev()
                                            .take(24)
                                            .rev()
                                            .map(|m| (m.role.clone(), m.content.clone()))
                                            .collect::<Vec<_>>()
                                    })
                                };
                                if let Some(wm) = wm {
                                    s.mem
                                        .lock()
                                        .unwrap()
                                        .working_set(&format!("session:{}", req.session_id), wm);
                                }
                                // Faits épisodiques de session (assistant) pour recall.
                                if req.role == "assistant" && req.content.len() > 40 {
                                    let emb = s.embed_text(&req.content).unwrap_or_default();
                                    let excerpt: String = req.content.chars().take(400).collect();
                                    s.mem.lock().unwrap().episodic_write(
                                        &format!("session:{}", req.session_id),
                                        &excerpt,
                                        serde_json::json!({"role": "assistant"}),
                                        emb,
                                        false,
                                    );
                                }
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &msg).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.fork", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionForkRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().fork(
                            &req.session_id,
                            req.keep_messages,
                            req.title,
                        );
                        match result {
                            Ok(meta) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &meta).await;
                            }
                            Err(e) => {
                                let _ = ctx.respond_error(aos_ipc::msg::Status::InternalError, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.truncate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionTruncateRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().truncate(&req.session_id, req.keep_messages);
                        match result {
                            Ok(meta) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &meta).await;
                            }
                            Err(e) => {
                                let _ = ctx.respond_error(aos_ipc::msg::Status::InternalError, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide").await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.upsert_deep_plan", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<aos_proto::ChatSessionUpsertDeepPlanRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().upsert_deep_plan(
                            &req.session_id,
                            &req.agent_id,
                            req.plan,
                        );
                        match result {
                            Ok(msg) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &msg).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.rename", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionRenameRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .rename(&req.session_id, &req.title);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.set_model", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionSetModelRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .set_model(&req.session_id, req.model_id);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.set_mode", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionSetModeRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .set_mode(&req.session_id, req.mode);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.members.add", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionMembersAddRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .members_add(&req.session_id, req.member);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let status = if e.to_string().contains("inconnue") {
                                    aos_ipc::msg::Status::NotFound
                                } else {
                                    aos_ipc::msg::Status::BadRequest
                                };
                                let _ = ctx.respond_error(status, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.members.remove", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionMembersRemoveRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .members_remove(&req.session_id, &req.agent_id);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let status = if e.to_string().contains("inconnue") {
                                    aos_ipc::msg::Status::NotFound
                                } else {
                                    aos_ipc::msg::Status::BadRequest
                                };
                                let _ = ctx.respond_error(status, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.members.list", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionIdRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().members_list(&req.session_id);
                        match result {
                            Ok(members) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &ChatSessionMembersListResponse { members },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    // Tour de salon : validation platform, relay vers conducteur `aos-agentd`.
    {
        let s = sub.clone();
        svc.on("chat.session.room.turn", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionRoomTurnRequest>() {
                    Ok(req) => {
                        if req.content.trim().is_empty() {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::BadRequest, "contenu vide")
                                .await;
                            return;
                        }
                        let session = {
                            let store = s.sessions.lock().unwrap();
                            store.get(&req.session_id)
                        };
                        let Ok((meta, _)) = session else {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::NotFound, "session inconnue")
                                .await;
                            return;
                        };
                        if meta.mode != ChatSessionMode::Room {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::BadRequest,
                                    "session n'est pas en mode salon",
                                )
                                .await;
                            return;
                        }
                        if meta.members.is_empty() {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::BadRequest,
                                    "salon sans membres",
                                )
                                .await;
                            return;
                        }
                        let image_atts: Vec<ChatAttachment> = req
                            .images
                            .iter()
                            .map(|path| ChatAttachment::Image {
                                path: path.clone(),
                                prompt: String::new(),
                            })
                            .collect();
                        let append = s.sessions.lock().unwrap().append(
                            &req.session_id,
                            "user",
                            &req.content,
                            image_atts,
                            None,
                            None,
                            None,
                        );
                        if append.is_err() {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::NotFound, "session inconnue")
                                .await;
                            return;
                        }
                        let Some(bus) = s.bus() else {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::InternalError,
                                    "bus injoignable — agentd requis",
                                )
                                .await;
                            return;
                        };
                        match bus
                            .call::<AgentRoomConductRequest, AgentRoomConductResponse>(
                                "agent.room_conduct",
                                &AgentRoomConductRequest {
                                    session_id: req.session_id,
                                    content: req.content,
                                    images: req.images,
                                },
                                vec![],
                            )
                            .await
                        {
                            Ok(resp) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &ChatSessionRoomTurnResponse {
                                            agent_turns: resp.agent_turns,
                                            cancelled: resp.cancelled,
                                        },
                                    )
                                    .await;
                            }
                            Err(aos_ipc::CallError::Status { status, message }) => {
                                let _ = ctx.respond_error(status, &message).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.room.turn.cancel", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionRoomTurnCancelRequest>() {
                    Ok(req) => {
                        let Some(bus) = s.bus() else {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::InternalError,
                                    "bus injoignable — agentd requis",
                                )
                                .await;
                            return;
                        };
                        match bus
                            .call::<ChatSessionRoomTurnCancelRequest, bool>(
                                "agent.room_conduct.cancel",
                                &req,
                                vec![],
                            )
                            .await
                        {
                            Ok(_) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.room.ask.reply", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionRoomAskReplyRequest>() {
                    Ok(req) => {
                        let Some(bus) = s.bus() else {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::InternalError,
                                    "bus injoignable — agentd requis",
                                )
                                .await;
                            return;
                        };
                        match bus
                            .call::<ChatSessionRoomAskReplyRequest, bool>(
                                "agent.room_ask_reply",
                                &req,
                                vec![],
                            )
                            .await
                        {
                            Ok(_) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                            }
                            Err(aos_ipc::CallError::Status { status, message }) => {
                                let _ = ctx.respond_error(status, &message).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.archive", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionIdRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().archive(&req.session_id);
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.list_all", move |ctx| {
            let s = s.clone();
            async move {
                let result = { s.sessions.lock().unwrap().list(true) };
                match result {
                    Ok(list) => {
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &list).await;
                    }
                    Err(e) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::InternalError, &e.to_string())
                            .await;
                    }
                }
            }
        });
    }
    // New explicit, reversible session mutations. The legacy archive endpoint
    // above remains available for older clients.
    {
        let s = sub.clone();
        svc.on("chat.session.set_pinned", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionSetPinnedRequest>() {
                    Ok(req) => {
                        let result = {
                            s.sessions
                                .lock()
                                .unwrap()
                                .set_pinned(&req.session_id, req.pinned)
                        };
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.set_archived", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionSetArchivedRequest>() {
                    Ok(req) => {
                        let result = {
                            s.sessions
                                .lock()
                                .unwrap()
                                .set_archived(&req.session_id, req.archived)
                        };
                        match result {
                            Ok(m) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &m).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.delete", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionIdRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().delete(&req.session_id);
                        match result {
                            Ok(()) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("chat.session.export", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ChatSessionIdRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().export_markdown(&req.session_id);
                        match result {
                            Ok(md) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &md).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- canvas.* (chat drawing surface) ---
    {
        let s = sub.clone();
        svc.on("canvas.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasGetRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .canvas_get(&req.session_id, req.after_seq);
                        match result {
                            Ok((meta, doc, ops)) => {
                                let seeing = s.canvas_seeing_active(&meta.id);
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CanvasGetResponse {
                                            session_id: meta.id,
                                            canvas_open: meta.canvas_open,
                                            canvas_aspect: meta.canvas_aspect,
                                            next_seq: doc.next_seq,
                                            ops,
                                            pen: doc.pen.clone(),
                                            canvas_seeing: seeing,
                                            layers: doc.layers.clone(),
                                            active_layer_id: doc.active_layer_id.clone(),
                                            guides: doc.guides.clone(),
                                            scene: doc.scene.clone(),
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.seeing", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasSeeingRequest>() {
                    Ok(req) => {
                        s.canvas_seeing_set(&req.session_id, req.active);
                        let _ = ctx
                            .respond(
                                aos_ipc::msg::Status::Ok,
                                &serde_json::json!({
                                    "session_id": req.session_id,
                                    "canvas_seeing": s.canvas_seeing_active(&req.session_id),
                                }),
                            )
                            .await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.apply", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasApplyRequest>() {
                    Ok(req) => {
                        let result = {
                            let apply_lock = s.canvas_apply_lock(&req.session_id);
                            let _guard = apply_lock.lock().unwrap();
                            s.sessions.lock().unwrap().canvas_apply(
                                &req.session_id,
                                &req.author_id,
                                req.op,
                            )
                        };
                        match result {
                            Ok((meta, doc, applied)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CanvasApplyResponse {
                                            doc,
                                            canvas_open: meta.canvas_open,
                                            applied,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let status = if e.to_string().contains("inconnue") {
                                    aos_ipc::msg::Status::NotFound
                                } else {
                                    aos_ipc::msg::Status::BadRequest
                                };
                                let _ = ctx.respond_error(status, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.set_style", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasSetStyleRequest>() {
                    Ok(req) => {
                        let apply_lock = s.canvas_apply_lock(&req.session_id);
                        let result = {
                            let _guard = apply_lock.lock().unwrap();
                            s.sessions.lock().unwrap().canvas_set_style(
                                &req.session_id,
                                req.color.as_deref(),
                                req.width,
                                req.opacity,
                                req.dash.as_deref(),
                                req.brush,
                            )
                        };
                        match result {
                            Ok((meta, doc)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CanvasSetStyleResponse {
                                            doc: doc.clone(),
                                            canvas_open: meta.canvas_open,
                                            pen: doc.pen,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let status = if e.to_string().contains("inconnue") {
                                    aos_ipc::msg::Status::NotFound
                                } else {
                                    aos_ipc::msg::Status::BadRequest
                                };
                                let _ = ctx.respond_error(status, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.set_guides", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasSetGuidesRequest>() {
                    Ok(req) => {
                        let apply_lock = s.canvas_apply_lock(&req.session_id);
                        let result = {
                            let _guard = apply_lock.lock().unwrap();
                            s.sessions.lock().unwrap().canvas_set_guides(
                                &req.session_id,
                                req.show_grid,
                                req.snap,
                                req.grid_size,
                                req.snap_mode,
                            )
                        };
                        match result {
                            Ok((meta, doc)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CanvasSetGuidesResponse {
                                            doc: doc.clone(),
                                            canvas_open: meta.canvas_open,
                                            guides: doc.guides,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.compose", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasComposeRequest>() {
                    Ok(req) => {
                        let author = if req.author_id.trim().is_empty() {
                            "human"
                        } else {
                            req.author_id.as_str()
                        };
                        let apply_lock = s.canvas_apply_lock(&req.session_id);
                        let result = {
                            let _guard = apply_lock.lock().unwrap();
                            s.sessions.lock().unwrap().canvas_compose(
                                &req.session_id,
                                author,
                                req.scene.clone(),
                            )
                        };
                        match result {
                            Ok((meta, doc, applied_count)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CanvasComposeResponse {
                                            doc,
                                            canvas_open: meta.canvas_open,
                                            scene: req.scene,
                                            applied_count,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.edit", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasEditRequest>() {
                    Ok(req) => {
                        let apply_lock = s.canvas_apply_lock(&req.session_id);
                        let author = if req.author_id.trim().is_empty() {
                            "human".into()
                        } else {
                            req.author_id.clone()
                        };
                        let result = {
                            let _guard = apply_lock.lock().unwrap();
                            s.sessions.lock().unwrap().canvas_edit(
                                &req.session_id,
                                &author,
                                req.edit,
                            )
                        };
                        match result {
                            Ok((meta, doc)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &serde_json::json!({
                                            "canvas_open": meta.canvas_open,
                                            "next_seq": doc.next_seq,
                                            "ops": doc.ops,
                                            "layers": doc.layers,
                                            "active_layer_id": doc.active_layer_id,
                                            "pen": doc.pen,
                                            "guides": doc.guides,
                                            "scene": doc.scene,
                                        }),
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let status = if e.to_string().contains("inconnue") {
                                    aos_ipc::msg::Status::NotFound
                                } else {
                                    aos_ipc::msg::Status::BadRequest
                                };
                                let _ = ctx.respond_error(status, &e.to_string()).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.set_open", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasSetOpenRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .canvas_set_open(&req.session_id, req.open);
                        match result {
                            Ok(meta) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &meta).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.set_aspect", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasSetAspectRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .canvas_set_aspect(&req.session_id, req.aspect);
                        match result {
                            Ok(meta) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &meta).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("canvas.export", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasExportRequest>() {
                    Ok(req) => match export_canvas_png(&s, &req) {
                        Ok(v) => {
                            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                        }
                        Err(e) => {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                .await;
                        }
                    },
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    {
        let s = sub.clone();
        svc.on("canvas.import", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CanvasImportRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().canvas_import(
                            &req.session_id,
                            req.doc,
                            req.canvas_aspect,
                        );
                        match result {
                            Ok((meta, doc)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CanvasImportResponse {
                                            canvas_open: meta.canvas_open,
                                            next_seq: doc.next_seq,
                                            ops: doc.ops,
                                            pen: doc.pen,
                                            layers: doc.layers,
                                            active_layer_id: doc.active_layer_id,
                                            canvas_aspect: meta.canvas_aspect,
                                            guides: doc.guides,
                                            scene: doc.scene,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- illust.* (Illustration surface, skill-inspired) ---
    {
        let s = sub.clone();
        svc.on("illust.set_open", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustSetOpenRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .illustration_set_open(&req.session_id, req.open);
                        match result {
                            Ok(meta) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &meta).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustGetRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .illustration_get(&req.session_id);
                        match result {
                            Ok((meta, doc)) => {
                                let digest = illustration_digest(&doc);
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &IllustGetResponse {
                                            session_id: meta.id,
                                            illustration_open: meta.illustration_open,
                                            digest,
                                            doc,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.lock.acquire", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustLockAcquireRequest>() {
                    Ok(req) => {
                        let ttl = req.ttl_ms.unwrap_or(120_000);
                        let result = s.sessions.lock().unwrap().illustration_lock_acquire(
                            &req.session_id,
                            &req.holder,
                            &req.reason,
                            ttl,
                        );
                        match result {
                            Ok(doc) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.lock.release", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustLockReleaseRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .illustration_lock_release(&req.session_id, &req.holder);
                        match result {
                            Ok(doc) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.lock.takeover", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustLockAcquireRequest>() {
                    Ok(req) => {
                        let holder = if req.holder.trim().is_empty() {
                            "human:ui".to_string()
                        } else {
                            req.holder.clone()
                        };
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .illustration_lock_takeover(&req.session_id, &holder);
                        match result {
                            Ok(doc) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.lock.status", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustLockStatusRequest>() {
                    Ok(req) => {
                        let result = s
                            .sessions
                            .lock()
                            .unwrap()
                            .illustration_get(&req.session_id);
                        match result {
                            Ok((meta, doc)) => {
                                let locked = doc
                                    .lock
                                    .as_ref()
                                    .map(|l| {
                                        let now = std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0);
                                        l.expires_ms > now
                                    })
                                    .unwrap_or(false);
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &IllustLockStatusResponse {
                                            session_id: meta.id,
                                            lock: doc.lock,
                                            locked,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.set_brief", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustSetBriefRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().illustration_set_brief(
                            &req.session_id,
                            &req.holder,
                            req.brief,
                        );
                        match result {
                            Ok(doc) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = ctx
                            .respond_error(
                                aos_ipc::msg::Status::BadRequest,
                                &format!("payload invalide: {e}"),
                            )
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.resolve_image", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<aos_proto::IllustResolveImageRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().illustration_resolve_image(
                            &req.session_id, &req.holder, &req.run_id, req.keep_candidate,
                        );
                        match result {
                            Ok(doc) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await; }
                            Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string()).await; }
                        }
                    }
                    Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string()).await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.refine_image", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustRefineImageRequest>() {
                    Ok(req) => match aos_platform::illustration_image::refine(s, req) {
                        Ok(doc) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await; }
                        Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                    },
                    Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string()).await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.generate_image", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustGenerateImageRequest>() {
                    Ok(req) => match aos_platform::illustration_image::start(s, req) {
                        Ok(doc) => { let _ = ctx.respond(aos_ipc::msg::Status::Ok, &doc).await; }
                        Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e).await; }
                    },
                    Err(e) => { let _ = ctx.respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string()).await; }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.compose", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustComposeRequest>() {
                    Ok(req) => {
                        let result = s.sessions.lock().unwrap().illustration_compose(
                            &req.session_id,
                            &req.holder,
                            req.spec,
                        );
                        match result {
                            Ok((meta, mut doc)) => {
                                // Still preview so the Illustration panel updates immediately.
                                if let Ok(path) = aos_platform::illustration_service::export_preview(
                                    &s,
                                    &req.session_id,
                                    Some(720),
                                    Some(720),
                                ) {
                                    doc.last_png = Some(path);
                                }
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &IllustComposeResponse {
                                            illustration_open: meta.illustration_open,
                                            doc,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = ctx
                            .respond_error(
                                aos_ipc::msg::Status::BadRequest,
                                &format!("payload invalide: {e}"),
                            )
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.render_sheet", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustRenderSheetRequest>() {
                    Ok(req) => {
                        match aos_platform::illustration_service::render_sheet(
                            &s,
                            &req.session_id,
                            req.width,
                        ) {
                            Ok(v) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.export", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustExportRequest>() {
                    Ok(req) => {
                        let format = req.format.as_deref().unwrap_or("png");
                        match aos_platform::illustration_service::export_still(
                            &s,
                            &req.session_id,
                            &req.holder,
                            req.path,
                            req.width,
                            req.height,
                            format,
                        ) {
                            Ok(v) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.review", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustReviewRequest>() {
                    Ok(req) => match aos_platform::illustration_service::review(&s, &req.session_id)
                    {
                        Ok(v) => {
                            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                        }
                        Err(e) => {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                .await;
                        }
                    },
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("illust.animate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<IllustAnimateRequest>() {
                    Ok(req) => {
                            match aos_platform::illustration_service::animate(
                            &s,
                            &req.session_id,
                            &req.holder,
                            req.timeline,
                            req.duration_s,
                            req.width,
                            req.path,
                        ) {
                            Ok(v) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- web.search / net.fetch / files.generate / fs.*_bytes (PC.8–9) ---
    {
        let s = sub.clone();
        svc.on("web.search", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<WebSearchRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        // reqwest::blocking creates its own runtime. Keep it and
                        // both synchronous locks off the async bus executor.
                        let host = s.clone();
                        let caller = actor.clone();
                        let query = req.query.clone();
                        let search_res = tokio::task::spawn_blocking(move || {
                            let key = host
                                .secrets
                                .lock()
                                .unwrap()
                                .get("brave_search_api_key", "service:platformd")
                                .ok();
                            let mut net = host.net.lock().unwrap();
                            aos_platform::net_services::web_search(
                                &mut net,
                                &caller,
                                &req.caps,
                                &query,
                                req.max_results,
                                key.as_deref(),
                                &req.engine,
                            )
                        })
                        .await;
                        let Ok(search_res) = search_res else {
                            let _ = ctx
                                .respond_error(aos_ipc::msg::Status::InternalError, "web.search worker failed")
                                .await;
                            return;
                        };
                        match search_res {
                            Ok(resp) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: format!("web-search-{}", req.query.len()),
                                    actor,
                                    action: "web.search".into(),
                                    target: req.query,
                                    detail: serde_json::json!({ "n": resp.results.len() }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("net.fetch", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<NetFetchRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let mut caps = req.caps.clone();
                        if !caps.iter().any(|c| c.starts_with("fs.write:")) {
                            caps.push("fs.write:/downloads/**".into());
                        }
                        let fetch_res = {
                            let mut net = s.net.lock().unwrap();
                            aos_platform::net_services::http_fetch_bytes(
                                &mut net,
                                &actor,
                                &caps,
                                &req.url,
                                req.max_bytes,
                            )
                        };
                        match fetch_res {
                            Ok((bytes, ctype)) => {
                                let name = aos_platform::net_services::safe_download_name(&req.url);
                                let path = {
                                    let raw = req
                                        .dest_path
                                        .unwrap_or_else(|| {
                                            aos_proto::default_download_path(
                                                aos_proto::DownloadKind::Fetched,
                                                &name,
                                            )
                                        });
                                    aos_proto::normalize_download_path(
                                        &raw,
                                        aos_proto::DownloadKind::Fetched,
                                    )
                                };
                                let write_res =
                                    s.fs.lock()
                                        .unwrap()
                                        .write_bytes(&path, &bytes, &actor, &caps);
                                match write_res {
                                    Ok(_) => {
                                        s.audit(AuditAppendRequest {
                                            trace_id: "net-fetch".into(),
                                            actor,
                                            action: "net.fetch".into(),
                                            target: path.clone(),
                                            detail: serde_json::json!({
                                                "bytes": bytes.len(),
                                                "content_type": ctype,
                                            }),
                                        });
                                        let _ = ctx
                                            .respond(
                                                aos_ipc::msg::Status::Ok,
                                                &NetFetchResponse {
                                                    path,
                                                    bytes: bytes.len() as u64,
                                                    content_type: ctype,
                                                },
                                            )
                                            .await;
                                    }
                                    Err(e) => {
                                        let _ = ctx
                                            .respond_error(
                                                aos_ipc::msg::Status::PermissionDenied,
                                                &e.to_string(),
                                            )
                                            .await;
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("web.browse", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<WebBrowseRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let browse_res = {
                            let mut net = s.net.lock().unwrap();
                            aos_platform::net_services::web_browse(
                                &mut net,
                                &actor,
                                &req.caps,
                                &req.url,
                                req.max_chars,
                            )
                        };
                        match browse_res {
                            Ok(resp) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: format!("web-browse-{}", req.url.len()),
                                    actor,
                                    action: "web.browse".into(),
                                    target: req.url,
                                    detail: serde_json::json!({
                                        "title": resp.title,
                                        "chars": resp.text.len(),
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("files.generate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<FilesGenerateRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let mut caps = req.caps.clone();
                        if caps.is_empty() {
                            caps.push("fs.write:/downloads/**".into());
                            caps.push("fs.write:/documents/**".into());
                        }
                        let kind = aos_proto::kind_for_files_format(&req.format);
                        let path = aos_proto::normalize_download_path(&req.path, kind);
                        match aos_platform::files_gen::generate(
                            &req.format,
                            &req.content,
                            req.title.as_deref(),
                        ) {
                            Ok(bytes) => {
                                let write_res =
                                    s.fs.lock()
                                        .unwrap()
                                        .write_bytes(&path, &bytes, &actor, &caps);
                                match write_res {
                                    Ok(_) => {
                                        let library_added =
                                            aos_platform::user_docs::try_ingest_generated(
                                                &s,
                                                &s.memory_dir,
                                                &path,
                                                &req.format,
                                                None,
                                                req.session_id.as_deref(),
                                            );
                                        s.audit(AuditAppendRequest {
                                            trace_id: "files-gen".into(),
                                            actor,
                                            action: "files.generate".into(),
                                            target: path.clone(),
                                            detail: serde_json::json!({
                                                "format": req.format,
                                                "bytes": bytes.len(),
                                                "library_added": library_added,
                                            }),
                                        });
                                        let _ = ctx
                                            .respond(
                                                aos_ipc::msg::Status::Ok,
                                                &FilesGenerateResponse {
                                                    path,
                                                    bytes: bytes.len() as u64,
                                                    library_added,
                                                },
                                            )
                                            .await;
                                    }
                                    Err(e) => {
                                        let _ = ctx
                                            .respond_error(
                                                aos_ipc::msg::Status::PermissionDenied,
                                                &e.to_string(),
                                            )
                                            .await;
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("fs.write_bytes", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<FsWriteBytesRequest>() {
                    Ok(req) => {
                        use base64::Engine;
                        let bytes = match base64::engine::general_purpose::STANDARD
                            .decode(&req.content_b64)
                        {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                                return;
                            }
                        };
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor
                        };
                        let write_res =
                            s.fs.lock()
                                .unwrap()
                                .write_bytes(&req.path, &bytes, &actor, &req.caps);
                        match write_res {
                            Ok(v) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("fs.write_from_path", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<FsWriteFromPathRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor
                        };
                        let write_res = s.fs.lock().unwrap().write_bytes_from_path(
                            &req.path,
                            std::path::Path::new(&req.source_host_path),
                            &actor,
                            &req.caps,
                        );
                        match write_res {
                            Ok((version, bytes)) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &FsWriteFromPathResponse { version, bytes },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("fs.read_bytes", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<FsReadBytesRequest>() {
                    Ok(req) => {
                        let read_res = s.fs.lock().unwrap().read_bytes(&req.path, &req.caps);
                        match read_res {
                            Ok((bytes, class, version)) => {
                                use base64::Engine;
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &FsReadBytesResponse {
                                            path: req.path,
                                            content_b64: base64::engine::general_purpose::STANDARD
                                                .encode(&bytes),
                                            class,
                                            version,
                                            size_bytes: bytes.len() as u64,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- module.* ---
    {
        let s = sub.clone();
        svc.on("module.install", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleInstallRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        // Gate : humains OK ; agents doivent détenir `module.install`.
                        let allowed = actor.starts_with("human:")
                            || req.actor_caps.iter().any(|c| c == "module.install")
                            || s.granted_caps
                                .lock()
                                .unwrap()
                                .get(actor.strip_prefix("agent:").unwrap_or(&actor))
                                .map(|caps| caps.iter().any(|c| c == "module.install"))
                                .unwrap_or(false);
                        if !allowed {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::PermissionDenied,
                                    "module.install : capacité requise (cap.request)",
                                )
                                .await;
                            return;
                        }
                        let s2 = s.clone();
                        let source = req.source_dir.clone();
                        let approved = req.approved_caps.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            s2.modules
                                .lock()
                                .unwrap()
                                .install(std::path::Path::new(&source), approved)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(aos_platform::module_rt::ModuleError::Io(e.to_string()))
                        });
                        let r = match r {
                            Err(aos_platform::module_rt::ModuleError::CapReviewRequired(caps_csv)) => {
                                let required: Vec<String> = caps_csv
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                let reason = format!(
                                    "Revue des caps requise pour installer ce module.\nCaps demandées:\n- {}",
                                    required.join("\n- ")
                                );
                                let (_id, rx) = s
                                    .confirm
                                    .ask(
                                        actor.clone(),
                                        "module.install".into(),
                                        req.source_dir.clone(),
                                        reason,
                                        Some(120),
                                    )
                                    .await;
                                let approved = rx.await.map(|result| result.approved).unwrap_or(false);
                                let caps = if approved {
                                    Some(required)
                                } else {
                                    // Refus → install quarantined (aucune cap).
                                    Some(Vec::new())
                                };
                                let s3 = s.clone();
                                let source = req.source_dir.clone();
                                tokio::task::spawn_blocking(move || {
                                    s3.modules
                                        .lock()
                                        .unwrap()
                                        .install(std::path::Path::new(&source), caps)
                                })
                                .await
                                .unwrap_or_else(|e| {
                                    Err(aos_platform::module_rt::ModuleError::Io(e.to_string()))
                                })
                            }
                            other => other,
                        };
                        match r {
                            Ok(info) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor,
                                    action: "module.install".into(),
                                    target: info.name.clone(),
                                    detail: serde_json::json!({
                                        "caps": info.granted_caps,
                                        "quarantined": info.quarantined,
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &info).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.list", move |ctx| {
            let s = s.clone();
            async move {
                let list = s.modules.lock().unwrap().list();
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &list).await;
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.reload", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleIdRequest>() {
                    Ok(req) => {
                        let result = {
                            let mut modules = s.modules.lock().unwrap();
                            modules.reload_installed(&req.module)
                        };
                        match result {
                            Ok(info) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &info).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.catalogue", move |ctx| {
            let s = s.clone();
            async move {
                let payload = s.merged_catalogue();
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &payload).await;
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.catalogue.source", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CatalogueSourceRequest>() {
                    Ok(req) => {
                        let r = {
                            let mut extra = s.extra_catalogue.lock().unwrap();
                            if let Err(e) = extra.set_url(req.url) {
                                Err(e.to_string())
                            } else if let Err(e) = extra.set_enabled(req.enabled) {
                                Err(e.to_string())
                            } else {
                                Ok(())
                            }
                        };
                        match r {
                            Ok(()) => {
                                s.sync_extra_into_runtime();
                                let _ = ctx
                                    .respond(aos_ipc::msg::Status::Ok, &s.merged_catalogue())
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.catalogue.refresh", move |ctx| {
            let s = s.clone();
            async move {
                let r = tokio::task::spawn_blocking({
                    let s = s.clone();
                    move || {
                        let mut extra = s.extra_catalogue.lock().unwrap();
                        extra.refresh()
                    }
                })
                .await
                .unwrap_or_else(|e| {
                    Err(aos_platform::catalogue::CatalogueError::Fetch(
                        e.to_string(),
                    ))
                });
                match r {
                    Ok(()) => {
                        s.sync_extra_into_runtime();
                        let _ = ctx
                            .respond(aos_ipc::msg::Status::Ok, &s.merged_catalogue())
                            .await;
                    }
                    Err(e) => {
                        s.sync_extra_into_runtime();
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::InternalError, &e.to_string())
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.catalogue.install", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CatalogueInstallRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let allowed = actor.starts_with("human:")
                            || req.actor_caps.iter().any(|c| c == "module.install")
                            || s.granted_caps
                                .lock()
                                .unwrap()
                                .get(actor.strip_prefix("agent:").unwrap_or(&actor))
                                .map(|caps| caps.iter().any(|c| c == "module.install"))
                                .unwrap_or(false);
                        if !allowed {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::PermissionDenied,
                                    "module.catalogue.install : capacité requise (cap.request)",
                                )
                                .await;
                            return;
                        }
                        let first = tokio::task::spawn_blocking({
                            let s = s.clone();
                            let name = req.name.clone();
                            let approved = req.approved_caps.clone();
                            move || install_catalogue_entry(&s, &name, approved)
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("join: {e}")));
                        let result = match first {
                            Err(msg) if msg.starts_with("CAP_REVIEW:") => {
                                let caps_csv = msg.trim_start_matches("CAP_REVIEW:");
                                let required: Vec<String> = caps_csv
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                let reason = format!(
                                    "Revue des caps requise pour installer ce paquet.\nCaps demandées:\n- {}",
                                    required.join("\n- ")
                                );
                                let (_id, rx) = s
                                    .confirm
                                    .ask(
                                        actor.clone(),
                                        "module.catalogue.install".into(),
                                        req.name.clone(),
                                        reason,
                                        Some(120),
                                    )
                                    .await;
                                let approved = rx.await.map(|result| result.approved).unwrap_or(false);
                                let caps = if approved {
                                    Some(required)
                                } else {
                                    Some(Vec::new())
                                };
                                tokio::task::spawn_blocking({
                                    let s = s.clone();
                                    let name = req.name.clone();
                                    move || install_catalogue_entry(&s, &name, caps)
                                })
                                .await
                                .unwrap_or_else(|e| Err(format!("join: {e}")))
                            }
                            other => other,
                        };
                        match result {
                            Ok(info) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor,
                                    action: "module.catalogue.install".into(),
                                    target: info.name.clone(),
                                    detail: serde_json::json!({
                                        "kind": info.kind,
                                        "quarantined": info.quarantined,
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &info).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.describe", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleIdRequest>() {
                    Ok(req) => {
                        let payload = {
                            let mods = s.modules.lock().unwrap();
                            match mods.describe(&req.module) {
                                Ok((manifest, caps)) => Ok(serde_json::json!({
                                    "manifest": manifest,
                                    "granted_caps": caps,
                                })),
                                Err(e) => Err(e.to_string()),
                            }
                        };
                        match payload {
                            Ok(v) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                            }
                            Err(e) => {
                                let _ = ctx.respond_error(aos_ipc::msg::Status::NotFound, &e).await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.ui", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleIdRequest>() {
                    Ok(req) => {
                        let payload = {
                            let mods = s.modules.lock().unwrap();
                            mods.load_ui(&req.module)
                        };
                        match payload {
                            Ok(resp) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: format!("module-ui-{}", req.module),
                                    actor: "human:ui".into(),
                                    action: "module.ui".into(),
                                    target: req.module.clone(),
                                    detail: serde_json::json!({
                                        "title": resp.document.title,
                                        "tools": resp.document.referenced_tools(),
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: format!("module-ui-{}", req.module),
                                    actor: "human:ui".into(),
                                    action: "module.ui".into(),
                                    target: req.module.clone(),
                                    detail: serde_json::json!({ "ok": false, "error": e.to_string() }),
                                });
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.invoke", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleInvokeRequest>() {
                    Ok(req) => {
                        let s2 = s.clone();
                        let req2 = req.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            s2.modules.lock().unwrap().invoke(
                                &req2.module,
                                &req2.tool,
                                &req2.args,
                                &req2.actor,
                                &req2.actor_caps,
                                &req2.trace_id,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(aos_platform::module_rt::ModuleError::Io(e.to_string()))
                        });
                        // Audit de l'appel d'outil (succès ou refus).
                        s.audit(AuditAppendRequest {
                            trace_id: req.trace_id.clone(),
                            actor: req.actor.clone(),
                            action: "tool.invoke".into(),
                            target: format!("{}.{}", req.module, req.tool),
                            detail: serde_json::json!({
                                "ok": r.is_ok(),
                                "error": r.as_ref().err().map(|e| e.to_string()),
                            }),
                        });
                        match r {
                            Ok(result) => {
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &ModuleInvokeResponse {
                                            ok: true,
                                            result,
                                            error: None,
                                        },
                                    )
                                    .await;
                            }
                            Err(e) => {
                                let status = if e.to_string().contains("permission refusée")
                                    || e.to_string().contains("ActorDenied")
                                {
                                    aos_ipc::msg::Status::PermissionDenied
                                } else {
                                    aos_ipc::msg::Status::InternalError
                                };
                                let _ = ctx
                                    .respond(
                                        status,
                                        &ModuleInvokeResponse {
                                            ok: false,
                                            result: serde_json::Value::Null,
                                            error: Some(e.to_string()),
                                        },
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.uninstall", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleUninstallRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let allowed = actor.starts_with("human:")
                            || req
                                .actor_caps
                                .iter()
                                .any(|c| c == "module.uninstall")
                            || s.granted_caps
                                .lock()
                                .unwrap()
                                .get(actor.strip_prefix("agent:").unwrap_or(&actor))
                                .map(|caps| caps.iter().any(|c| c == "module.uninstall"))
                                .unwrap_or(false);
                        if !allowed {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::PermissionDenied,
                                    "module.uninstall : capacité requise",
                                )
                                .await;
                            return;
                        }
                        if aos_proto::decl_ui::is_protected_by_host(&req.module) {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::PermissionDenied,
                                    &format!(
                                        "module protégé par l'hôte {} : désinstallation refusée",
                                        req.module
                                    ),
                                )
                                .await;
                            return;
                        }
                        let (_id, rx) = s
                            .confirm
                            .ask(
                                actor.clone(),
                                "module.uninstall".into(),
                                req.module.clone(),
                                format!(
                                    "Désinstaller le module {} ? Les caps tool.invoke seront révoquées. Les documents utilisateur sont conservés.",
                                    req.module
                                ),
                                Some(120),
                            )
                            .await;
                        if !rx.await.map(|result| result.approved).unwrap_or(false) {
                            let _ = ctx
                                .respond_error(
                                    aos_ipc::msg::Status::PermissionDenied,
                                    "désinstallation refusée (confirmation)",
                                )
                                .await;
                            return;
                        }
                        let name = req.module.clone();
                        let r = s.modules.lock().unwrap().uninstall(&name);
                        match r {
                            Ok(()) => {
                                let needle = format!("tool.invoke:{name}");
                                {
                                    let mut g = s.granted_caps.lock().unwrap();
                                    for caps in g.values_mut() {
                                        caps.retain(|c| c != &needle && !c.starts_with(&format!("{needle}:")));
                                    }
                                }
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor,
                                    action: "module.uninstall".into(),
                                    target: name.clone(),
                                    detail: serde_json::json!({ "revoked": needle }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &Ok::<(), String>(())).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- module.scaffold / package / compile (F-EXT) ---
    {
        let s = sub.clone();
        svc.on("module.scaffold", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleScaffoldRequest>() {
                    Ok(req) => {
                        let r = s.author.lock().unwrap().scaffold(&req);
                        match r {
                            Ok(resp) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor: if req.actor.is_empty() {
                                        "human:ui".into()
                                    } else {
                                        req.actor
                                    },
                                    action: "module.scaffold".into(),
                                    target: resp.path.clone(),
                                    detail: serde_json::json!({"kind": resp.kind}),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.package", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModulePackageRequest>() {
                    Ok(req) => {
                        let r = s.author.lock().unwrap().package_script(&req.name);
                        match r {
                            Ok(resp) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor: if req.actor.is_empty() {
                                        "human:ui".into()
                                    } else {
                                        req.actor
                                    },
                                    action: "module.package".into(),
                                    target: req.name,
                                    detail: serde_json::json!({"hash": resp.hash}),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("module.compile", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ModuleCompileRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let agent_id = actor.strip_prefix("agent:").unwrap_or("human:ui");
                        // Cap critique : High → confirm, Medium → confirm, Low → deny
                        if !actor.starts_with("human:") {
                            let decision = s.decide_cap_request(agent_id, "module.compile");
                            match decision {
                                aos_platform::subsystem::CapDecision::Deny => {
                                    let _ = ctx
                                        .respond_error(
                                            aos_ipc::msg::Status::PermissionDenied,
                                            "module.compile refusé (trust insuffisant)",
                                        )
                                        .await;
                                    return;
                                }
                                aos_platform::subsystem::CapDecision::Confirm => {
                                    let ok = s
                                        .policy_gate(
                                            std::collections::HashMap::from([(
                                                "action.kind".to_string(),
                                                "module.compile".to_string(),
                                            )]),
                                            agent_id,
                                            "module.compile",
                                            &req.name,
                                            &format!("compile-{}", req.name),
                                        )
                                        .await
                                        .approved;
                                    if !ok {
                                        let _ = ctx
                                            .respond_error(
                                                aos_ipc::msg::Status::PermissionDenied,
                                                "module.compile : confirmation refusée",
                                            )
                                            .await;
                                        return;
                                    }
                                    s.grant_cap(agent_id, "module.compile");
                                }
                                aos_platform::subsystem::CapDecision::Grant => {
                                    s.grant_cap(agent_id, "module.compile");
                                }
                            }
                            if !req.actor_caps.iter().any(|c| c == "module.compile")
                                && !s
                                    .granted_caps
                                    .lock()
                                    .unwrap()
                                    .get(agent_id)
                                    .map(|c| c.iter().any(|x| x == "module.compile"))
                                    .unwrap_or(false)
                            {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        "module.compile : capacité manquante",
                                    )
                                    .await;
                                return;
                            }
                        }
                        let name = req.name.clone();
                        let s2 = s.clone();
                        let r = tokio::task::spawn_blocking(move || {
                            s2.author.lock().unwrap().compile_rust(&name)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(aos_platform::module_compile::CompileError::Other(
                                e.to_string(),
                            ))
                        });
                        match r {
                            Ok(resp) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor,
                                    action: "module.compile".into(),
                                    target: req.name,
                                    detail: serde_json::json!({"hash": resp.hash}),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::InternalError,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- skill.* (F-EXT) ---
    {
        let s = sub.clone();
        svc.on("skill.create", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillCreateRequest>() {
                    Ok(req) => {
                        let actor = if req.actor.is_empty() {
                            "human:ui".into()
                        } else {
                            req.actor.clone()
                        };
                        let agent_id = actor.strip_prefix("agent:").unwrap_or("human:ui");
                        if !actor.starts_with("human:") {
                            let decision = s.decide_cap_request(agent_id, "skill.create");
                            match decision {
                                aos_platform::subsystem::CapDecision::Deny => {
                                    let _ = ctx
                                        .respond_error(
                                            aos_ipc::msg::Status::PermissionDenied,
                                            "skill.create refusé (trust low)",
                                        )
                                        .await;
                                    return;
                                }
                                aos_platform::subsystem::CapDecision::Confirm => {
                                    let ok = s
                                        .policy_gate(
                                            std::collections::HashMap::from([(
                                                "action.kind".to_string(),
                                                "skill.create".to_string(),
                                            )]),
                                            agent_id,
                                            "skill.create",
                                            &req.name,
                                            &format!("skill-create-{}", req.name),
                                        )
                                        .await
                                        .approved;
                                    if !ok {
                                        let _ = ctx
                                            .respond_error(
                                                aos_ipc::msg::Status::PermissionDenied,
                                                "skill.create : confirmation refusée",
                                            )
                                            .await;
                                        return;
                                    }
                                }
                                aos_platform::subsystem::CapDecision::Grant => {}
                            }
                        }
                        let r = s.skills.lock().unwrap().create(&req);
                        match r {
                            Ok(info) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor,
                                    action: "skill.create".into(),
                                    target: info.name.clone(),
                                    detail: serde_json::json!({
                                        "tools": info.tools,
                                        "required_caps": info.required_caps,
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &info).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::BadRequest, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("skill.activate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillNameRequest>() {
                    Ok(req) => {
                        let info = s
                            .skills
                            .lock()
                            .unwrap()
                            .describe(&req.name)
                            .ok()
                            .or_else(|| aos_agent::skills::get_skill(&req.name));
                        match info {
                            Some(info) => {
                                // Activation = retourner le corps + caps à demander
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor: if req.actor.is_empty() {
                                        "human:ui".into()
                                    } else {
                                        req.actor
                                    },
                                    action: "skill.activate".into(),
                                    target: info.name.clone(),
                                    detail: serde_json::json!({"required_caps": info.required_caps}),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &info).await;
                            }
                            None => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::NotFound,
                                        "skill inconnue",
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("skill.uninstall", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SkillNameRequest>() {
                    Ok(req) => {
                        let result = s.skills.lock().unwrap().uninstall(&req.name);
                        match result {
                            Ok(()) => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor: if req.actor.is_empty() {
                                        "human:ui".into()
                                    } else {
                                        req.actor
                                    },
                                    action: "skill.uninstall".into(),
                                    target: req.name,
                                    detail: serde_json::json!({}),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::NotFound, &e.to_string())
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- policy.evaluate / policy.reload ---
    {
        let s = sub.clone();
        svc.on("policy.evaluate", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<PolicyEvalRequest>() {
                    Ok(req) => {
                        let (effect, rule, timeout) = {
                            let p = s.policy.lock().unwrap();
                            let (e, r) = p.evaluate(&req.context);
                            (e, r.map(|r| r.name.clone()), p.timeout_of(r))
                        };
                        let _ = ctx
                            .respond(
                                aos_ipc::msg::Status::Ok,
                                &PolicyEvalResponse {
                                    effect,
                                    rule,
                                    timeout_sec: Some(timeout),
                                },
                            )
                            .await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("policy.reload", move |ctx| {
            let s = s.clone();
            async move {
                let r = s.policy.lock().unwrap().reload();
                let _ = ctx
                    .respond(aos_ipc::msg::Status::Ok, &r.map_err(|e| e.to_string()))
                    .await;
            }
        });
    }

    // --- confirm.subscribe (flux) / confirm.respond / confirm.list ---
    {
        let s = sub.clone();
        svc.on("confirm.subscribe", move |ctx| {
            let s = s.clone();
            async move {
                let mut rx = s.confirm.subscribe().await;
                let stream = ctx.open_stream();
                tokio::spawn(async move {
                    while let Some(p) = rx.recv().await {
                        if stream.send(&p).await.is_err() {
                            return;
                        }
                    }
                    let _ = stream.finish(aos_ipc::msg::Status::Ok).await;
                });
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("confirm.respond", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<ConfirmResponseRequest>() {
                    Ok(req) => {
                        let found = s
                            .confirm
                            .respond(&req.id, req.approved, req.persistent)
                            .await;
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &found).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("confirm.list", move |ctx| {
            let s = s.clone();
            async move {
                let list = s.confirm.pending_list().await;
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &list).await;
            }
        });
    }

    // --- trust.get / trust.set / trust.reset ---
    {
        let s = sub.clone();
        svc.on("trust.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<TrustGetRequest>() {
                    Ok(req) => {
                        let p = s.trust.lock().unwrap().profile(&req.agent_id);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &p).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("trust.set", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<TrustSetRequest>() {
                    Ok(req) => {
                        s.trust.lock().unwrap().set(&req.agent_id, req.score);
                        s.audit(AuditAppendRequest {
                            trace_id: String::new(),
                            actor: "human:ui".into(),
                            action: "trust.set".into(),
                            target: req.agent_id.clone(),
                            detail: serde_json::json!({"score": req.score}),
                        });
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("trust.reset", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<TrustGetRequest>() {
                    Ok(req) => {
                        s.trust.lock().unwrap().reset(&req.agent_id);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- cap.request (paliers de confiance, §4.7) ---
    {
        let s = sub.clone();
        svc.on("cap.request", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<CapRequestRequest>() {
                    Ok(req) => {
                        let decision = s.decide_cap_request(&req.agent_id, &req.cap);
                        match decision {
                            aos_platform::subsystem::CapDecision::Grant => {
                                s.grant_cap(&req.agent_id, &req.cap);
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor: req.agent_id.clone(),
                                    action: "cap.grant".into(),
                                    target: req.cap.clone(),
                                    detail: serde_json::json!({"via": "trust_tier", "confirmed": false}),
                                });
                                if let Some(bus) = s.bus() {
                                    let _ = bus
                                        .call::<AgentGrantRequest, bool>(
                                            "agent.grant",
                                            &AgentGrantRequest {
                                                agent_id: req.agent_id.clone(),
                                                cap: req.cap.clone(),
                                            },
                                            vec![],
                                        )
                                        .await;
                                }
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CapRequestOutcome::Granted,
                                    )
                                    .await;
                            }
                            aos_platform::subsystem::CapDecision::Confirm => {
                                let trace = format!("cap-request-{}", std::process::id());
                                let allowed = s
                                    .policy_gate(
                                        std::collections::HashMap::from([(
                                            "action.kind".to_string(),
                                            "cap.request".to_string(),
                                        )]),
                                        &req.agent_id,
                                        "cap.request",
                                        &req.cap,
                                        &trace,
                                    )
                                    .await
                                    .approved;
                                if allowed {
                                    s.grant_cap(&req.agent_id, &req.cap);
                                    if let Some(bus) = s.bus() {
                                        let _ = bus
                                            .call::<AgentGrantRequest, bool>(
                                                "agent.grant",
                                                &AgentGrantRequest {
                                                    agent_id: req.agent_id.clone(),
                                                    cap: req.cap.clone(),
                                                },
                                                vec![],
                                            )
                                            .await;
                                    }
                                    let _ = ctx
                                        .respond(
                                            aos_ipc::msg::Status::Ok,
                                            &CapRequestOutcome::Granted,
                                        )
                                        .await;
                                } else {
                                    let _ = ctx
                                        .respond(
                                            aos_ipc::msg::Status::Ok,
                                            &CapRequestOutcome::Denied {
                                                reason: "confirmation refusée/timeout".into(),
                                            },
                                        )
                                        .await;
                                }
                            }
                            aos_platform::subsystem::CapDecision::Deny => {
                                s.audit(AuditAppendRequest {
                                    trace_id: String::new(),
                                    actor: req.agent_id.clone(),
                                    action: "cap.deny".into(),
                                    target: req.cap.clone(),
                                    detail: serde_json::json!({"reason": "trust tier insuffisant"}),
                                });
                                let _ = ctx
                                    .respond(
                                        aos_ipc::msg::Status::Ok,
                                        &CapRequestOutcome::Denied {
                                            reason: "score de confiance insuffisant".into(),
                                        },
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- net.check / net.set_mode / net.egress_log ---
    {
        let s = sub.clone();
        svc.on("net.check", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<NetCheckRequest>() {
                    Ok(req) => {
                        let allowed = s
                            .net
                            .lock()
                            .unwrap()
                            .check(&req.actor, &req.host, req.port, &req.caps);
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &allowed).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("net.set_mode", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<NetModeRequest>() {
                    Ok(req) => {
                        let mode = if req.mode == "offline_strict" {
                            aos_platform::net::NetMode::OfflineStrict
                        } else {
                            aos_platform::net::NetMode::Online
                        };
                        {
                            let mut net = s.net.lock().unwrap();
                            net.set_mode(mode);
                            // Preview : en online, autoriser fetch/search génériques
                            // (toujours journalisé + confirm policy pour agents).
                            if matches!(mode, aos_platform::net::NetMode::Online) {
                                net.grant("net.connect:*:*".into());
                            }
                        }
                        if mode == aos_platform::net::NetMode::OfflineStrict {
                            s.debug.lock().await.stop_all().await;
                        }
                        s.audit(AuditAppendRequest {
                            trace_id: String::new(),
                            actor: "human:ui".into(),
                            action: "net.set_mode".into(),
                            target: req.mode.clone(),
                            detail: serde_json::json!({}),
                        });
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("net.egress_log", move |ctx| {
            let s = s.clone();
            async move {
                let log: Vec<EgressEntry> = s.net.lock().unwrap().log().to_vec();
                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &log).await;
            }
        });
    }

    // --- secrets.get / set / list (E7 / Preview 0.4) ---
    {
        let s = sub.clone();
        svc.on("secrets.get", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SecretGetRequest>() {
                    Ok(req) => {
                        let actor = ctx.intent.from.clone();
                        let r = {
                            let store = s.secrets.lock().unwrap();
                            store.get(&req.name, &actor)
                        };
                        match r {
                            Ok(v) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &v).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("secrets.set", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<SecretSetRequest>() {
                    Ok(req) => {
                        let actor = ctx.intent.from.clone();
                        let r = {
                            let mut store = s.secrets.lock().unwrap();
                            store.set(&req.name, &req.value, &actor)
                        };
                        match r {
                            Ok(()) => {
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &true).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(
                                        aos_ipc::msg::Status::PermissionDenied,
                                        &e.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }
    {
        let s = sub.clone();
        svc.on("secrets.list", move |ctx| {
            let s = s.clone();
            async move {
                let actor = ctx.intent.from.clone();
                let r = {
                    let store = s.secrets.lock().unwrap();
                    store.list_names(&actor).map(|names| SecretListResponse {
                        names,
                        encrypted: store.is_encrypted(),
                    })
                };
                match r {
                    Ok(resp) => {
                        let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                    }
                    Err(e) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::PermissionDenied, &e.to_string())
                            .await;
                    }
                }
            }
        });
    }

    // --- fs.class (routage privacy, §3.7/§6.4) ---
    {
        let s = sub.clone();
        svc.on("fs.class", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<FsClassRequest>() {
                    Ok(req) => {
                        let class = s.fs.lock().unwrap().class_of(&req.path);
                        let Some(class) = class else {
                            let _ = ctx.respond_error(
                                aos_ipc::msg::Status::NotFound,
                                "classification inconnue : chemin absent de l'index",
                            ).await;
                            return;
                        };
                        let _ = ctx
                            .respond(
                                aos_ipc::msg::Status::Ok,
                                &FsClassResponse {
                                    path: req.path,
                                    class,
                                },
                            )
                            .await;
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    // --- supervisor.notifications (flux, §4.6) ---
    {
        let s = sub.clone();
        svc.on("supervisor.notifications", move |ctx| {
            let s = s.clone();
            async move {
                let mut rx = s.supervisor.subscribe().await;
                let stream = ctx.open_stream();
                tokio::spawn(async move {
                    while let Some(n) = rx.recv().await {
                        if stream.send(&n).await.is_err() {
                            return;
                        }
                    }
                    let _ = stream.finish(aos_ipc::msg::Status::Ok).await;
                });
            }
        });
    }

    // --- feedback.submit (local + issue GitHub optionnelle) ---
    {
        let s = sub.clone();
        svc.on("feedback.submit", move |ctx| {
            let s = s.clone();
            async move {
                match ctx.payload::<FeedbackSubmitRequest>() {
                    Ok(req) => {
                        let publish = req.publish_github;
                        let req_gh = req.clone();
                        match aos_platform::feedback::submit(
                            aos_platform::feedback::default_dir(),
                            req,
                        ) {
                            Ok(mut resp) => {
                                if aos_platform::feedback::is_security_category(&req_gh.category) {
                                    resp.github_status = "skipped_security".into();
                                } else if publish {
                                    let token = s
                                        .secrets
                                        .lock()
                                        .unwrap()
                                        .get("github_token", "service:platformd")
                                        .ok()
                                        .or_else(|| std::env::var("AOS_GITHUB_TOKEN").ok())
                                        .or_else(|| std::env::var("GITHUB_TOKEN").ok());
                                    let gh = {
                                        let mut net = s.net.lock().unwrap();
                                        aos_platform::feedback::publish_to_github(
                                            &mut net,
                                            token.as_deref(),
                                            &req_gh,
                                            &resp.id,
                                        )
                                    };
                                    match gh {
                                        Ok(p) => {
                                            resp.github_issue_url = Some(p.issue_url.clone());
                                            resp.github_issue_number = p.issue_number;
                                            resp.github_status = p.via.into();
                                        }
                                        Err(e) => {
                                            resp.github_issue_url =
                                                Some(aos_platform::feedback::new_issue_form_url(
                                                    &req_gh, &resp.id,
                                                ));
                                            resp.github_status = format!("form ({e})");
                                        }
                                    }
                                }
                                s.audit(AuditAppendRequest {
                                    trace_id: format!("feedback-{}", resp.id),
                                    actor: "human:ui".into(),
                                    action: "feedback.submit".into(),
                                    target: resp.id.clone(),
                                    detail: serde_json::json!({
                                        "path": resp.path,
                                        "github_status": resp.github_status,
                                        "github_issue": resp.github_issue_number,
                                    }),
                                });
                                let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .respond_error(aos_ipc::msg::Status::InternalError, &e)
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = ctx
                            .respond_error(aos_ipc::msg::Status::BadRequest, "payload invalide")
                            .await;
                    }
                }
            }
        });
    }

    eprintln!("[aos-platformd] prêt");
    // E23 health plane — SLO + canary; must not block serve.
    {
        let home = std::env::var("AOS_HOME").unwrap_or_else(|_| ".".into());
        let version = std::env::var("AOS_PREVIEW_VERSION")
            .or_else(|_| std::fs::read_to_string(std::path::Path::new(&home).join("VERSION")))
            .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into())
            .trim()
            .to_string();
        let rt = aos_platform::health::spawn_health_loop(sub.clone(), home.into(), version);
        sub.set_health(rt);
    }
    // One maintenance heartbeat dispatches persistent, once-per-local-day jobs.
    // Each job may be caught up on the next heartbeat after downtime.
    {
        let s = sub.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            interval.tick().await; // skip immediate fire on boot
            loop {
                interval.tick().await;
                let offset = aos_platform::mem_sweep::system_tz_offset_minutes();
                let now = sweep_now_ms();
                let day_key = aos_platform::mem_sweep::local_day_key(now, offset);
                let mem_dir = s.mem.lock().unwrap().dir().to_path_buf();
                let state = aos_platform::mem_sweep::SweepState::load(&mem_dir);
                if aos_platform::maintenance::daily_job_due(
                    &state.last_local_day_key,
                    &day_key,
                    now,
                    offset,
                    aos_platform::maintenance::ANY_TIME,
                ) {
                    eprintln!("[aos-platformd] mem sweep : démarrage jour {day_key}");
                    let req = MemSweepRequest {
                        tz_offset_minutes: Some(offset),
                        model_id: None,
                        persist: true,
                        force: false,
                    };
                    match run_mem_sweep(&s, req).await {
                        Ok(resp) => eprintln!(
                            "[aos-platformd] mem sweep : {} sessions, {} stockés, {} relations",
                            resp.sessions_scanned, resp.stored, resp.relations_created
                        ),
                        Err(e) => eprintln!("[aos-platformd] mem sweep erreur : {e}"),
                    }
                }
                let semantic_namespaces = s.mem.lock().unwrap().semantic_enabled_namespaces();
                match semantic_namespaces {
                    Ok(namespaces) => for namespace in namespaces {
                        let req = aos_proto::semantic_memory::MemSemanticRequest { namespace: namespace.clone(), model_id: None };
                        let result = aos_platform::semantic_consolidation::run_background(&s, req).await;
                        s.audit(AuditAppendRequest {
                            trace_id: format!("semantic-maintenance-{now}"), actor: "service:platformd".into(),
                            action: "mem.semantic.consolidate".into(), target: namespace,
                            detail: serde_json::json!({"background":true,"ok":result.is_ok()}),
                        });
                        if let Err(error) = result { eprintln!("[aos-platformd] semantic memory: {error}"); }
                    },
                    Err(error) => eprintln!("[aos-platformd] semantic memory state: {error}"),
                }
                let scheduled_narratives = {
                    let mut mem = s.mem.lock().unwrap();
                    if mem.memory_v2_enabled() {
                        mem.generate_scheduled_narratives(now, offset)
                    } else {
                        Ok(Vec::new())
                    }
                };
                match scheduled_narratives {
                    Ok(objects) if !objects.is_empty() => eprintln!(
                        "[aos-platformd] narrations mémoire : {} période(s) générée(s)",
                        objects.len()
                    ),
                    Ok(_) => {}
                    Err(e) => eprintln!("[aos-platformd] narrations mémoire erreur : {e}"),
                }
                let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
                let state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);
                let skill_day_key = aos_platform::skill_pass::local_day_key(now, offset);
                if aos_platform::maintenance::daily_job_due(
                    &state.last_pass_local_day_key,
                    &skill_day_key,
                    now,
                    offset,
                    aos_platform::maintenance::DailyWindow {
                        start_hour: aos_platform::skill_pass::NIGHT_PASS_HOUR_START,
                        end_hour_exclusive: Some(aos_platform::skill_pass::NIGHT_PASS_HOUR_END),
                    },
                ) {
                    eprintln!("[aos-platformd] skill pass : rattrapage nuit {skill_day_key}");
                    let req = SkillPassRequest {
                        tz_offset_minutes: Some(offset),
                        force: false,
                    };
                    match run_skill_pass(&s, req).await {
                        Ok(resp) => eprintln!(
                            "[aos-platformd] skill pass : {} candidats, pending={:?}",
                            resp.candidates_found, resp.pending_pattern_id
                        ),
                        Err(e) => eprintln!("[aos-platformd] skill pass erreur : {e}"),
                    }
                }
            }
        });
    }

    // Product-doc RAG + user library — background; must not block `serve` / healthcheck.
    {
        let version = std::env::var("AOS_PREVIEW_VERSION")
            .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
        aos_platform::boot_index::spawn_background_indexing(
            sub.clone(),
            config.memory_dir.clone(),
            version,
        );
    }

    let _ = svc.serve(&config.bus).await;
}

fn export_canvas_png(
    s: &PlatformSubsystem,
    req: &CanvasExportRequest,
) -> Result<serde_json::Value, String> {
    let (meta, doc, _) = s
        .sessions
        .lock()
        .unwrap()
        .canvas_get(&req.session_id, None)
        .map_err(|e| e.to_string())?;
    let w = req
        .width
        .unwrap_or_else(|| meta.canvas_aspect.export_dimensions(1024).0);
    let h = req
        .height
        .unwrap_or_else(|| meta.canvas_aspect.export_dimensions(1024).1);
    let format = req.format.as_deref().unwrap_or("png").to_ascii_lowercase();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let (bytes, path, write_sidecar) = if format == "svg" {
        let bytes = aos_platform::canvas_raster::export_svg(&doc, w, h)?;
        let path = req.path.clone().unwrap_or_else(|| {
            aos_proto::default_download_path(
                aos_proto::DownloadKind::Canvas,
                &format!("canvas-{}-{}.svg", meta.id, stamp),
            )
        });
        let path = aos_proto::normalize_download_path(&path, aos_proto::DownloadKind::Canvas);
        (bytes, path, true)
    } else if format == "json" {
        let bytes = aos_platform::canvas_raster::export_sidecar_json(&doc, meta.canvas_aspect)?;
        let path = req.path.clone().unwrap_or_else(|| {
            aos_proto::default_download_path(
                aos_proto::DownloadKind::Canvas,
                &format!("canvas-{}-{}.json", meta.id, stamp),
            )
        });
        let path = aos_proto::normalize_download_path(&path, aos_proto::DownloadKind::Canvas);
        (bytes, path, false)
    } else {
        let bytes = aos_platform::canvas_raster::export_png(&doc, w, h)?;
        let path = req.path.clone().unwrap_or_else(|| {
            aos_proto::default_download_path(
                aos_proto::DownloadKind::Canvas,
                &format!("canvas-{}-{}.png", meta.id, stamp),
            )
        });
        let path = aos_proto::normalize_download_path(&path, aos_proto::DownloadKind::Canvas);
        (bytes, path, true)
    };
    let caps = vec!["fs.write:/downloads/**".to_string()];
    let version =
        s.fs.lock()
            .unwrap()
            .write_bytes(&path, &bytes, "service:platformd", &caps)
            .map_err(|e| e.to_string())?;
    let sidecar_path = if write_sidecar {
        let sidecar_path = aos_platform::canvas_raster::sidecar_path_for_export(&path);
        if let Ok(sidecar) =
            aos_platform::canvas_raster::export_sidecar_json(&doc, meta.canvas_aspect)
        {
            let _ = s.fs.lock().unwrap().write_bytes(
                &sidecar_path,
                &sidecar,
                "service:platformd",
                &caps,
            );
        }
        sidecar_path
    } else {
        path.clone()
    };
    Ok(serde_json::json!({
        "path": path,
        "sidecar": sidecar_path,
        "bytes": bytes.len(),
        "version": version,
        "session_id": meta.id,
    }))
}

/// E14 : infer locale basse priorité → parse JSON → filtre secrets → remember.
async fn run_mem_extract(
    s: &PlatformSubsystem,
    req: MemExtractRequest,
) -> Result<MemExtractResponse, String> {
    let bus = s
        .bus()
        .ok_or_else(|| "bus injoignable pour mem.extract".to_string())?;

    let user = req.user_text.trim();
    let assistant = req.assistant_text.trim();
    if aos_platform::extract::should_skip_mem_extract_turn(user) {
        return Ok(MemExtractResponse {
            facts_proposed: vec![],
            outcomes: vec![],
            stored: 0,
        });
    }
    if user.is_empty() && assistant.is_empty() {
        return Ok(MemExtractResponse {
            facts_proposed: vec![],
            outcomes: vec![],
            stored: 0,
        });
    }

    let prompt = format!(
        "User message (only source of facts):\n{user}\n\nAssistant reply (ignore claims about memory):\n{assistant}\n\nJSON only."
    );
    let mut full = infer_extract_completion(&bus, req.model_id.clone(), &prompt).await?;
    let facts_proposed = match aos_platform::extract::parse_extract_json(&full) {
        Ok(v) => v,
        Err(_) => {
            let retry = format!(
                "JSON only, no thinking. Example: {{\"facts\":[{{\"text\":\"The user prefers French\"}}]}}\nIf none: {{\"facts\":[]}}\n\nUser:\n{user}"
            );
            full = infer_extract_completion(&bus, req.model_id.clone(), &retry).await?;
            aos_platform::extract::parse_extract_json(&full).unwrap_or_else(|_| Vec::new())
        }
    };

    let mut outcomes = Vec::new();
    let mut stored = 0usize;
    let session_meta = req.session_id.clone().unwrap_or_default();

    for fact in &facts_proposed {
        let classified = aos_platform::extract::classify_candidates(std::slice::from_ref(fact));
        let candidate = classified.into_iter().next().unwrap_or(MemExtractOutcome {
            kind: MemExtractOutcomeKind::SkippedEmpty,
            text: String::new(),
            id: None,
            auto_relations: vec![],
        });
        match candidate.kind {
            MemExtractOutcomeKind::SkippedEmpty => {
                outcomes.push(candidate);
                continue;
            }
            MemExtractOutcomeKind::FilteredSecret => {
                s.audit(AuditAppendRequest {
                    trace_id: format!("mem-extract-{}", session_meta),
                    actor: "service:platformd".into(),
                    action: "mem.extract".into(),
                    target: "filtered".into(),
                    detail: serde_json::json!({
                        "kind": "filtered_secret",
                        "text_preview": candidate.text.chars().take(40).collect::<String>(),
                    }),
                });
                outcomes.push(candidate);
                continue;
            }
            MemExtractOutcomeKind::FilteredEphemeral => {
                s.audit(AuditAppendRequest {
                    trace_id: format!("mem-extract-{}", session_meta),
                    actor: "service:platformd".into(),
                    action: "mem.extract".into(),
                    target: "filtered".into(),
                    detail: serde_json::json!({
                        "kind": "filtered_ephemeral",
                        "text_preview": candidate.text.chars().take(40).collect::<String>(),
                    }),
                });
                outcomes.push(candidate);
                continue;
            }
            MemExtractOutcomeKind::FilteredTrace => {
                s.audit(AuditAppendRequest {
                    trace_id: format!("mem-extract-{}", session_meta),
                    actor: "service:platformd".into(),
                    action: "mem.extract".into(),
                    target: "filtered".into(),
                    detail: serde_json::json!({
                        "kind": "filtered_trace",
                        "text_preview": candidate.text.chars().take(40).collect::<String>(),
                    }),
                });
                outcomes.push(candidate);
                continue;
            }
            MemExtractOutcomeKind::Stored | MemExtractOutcomeKind::SkippedDuplicate => {}
        }

        let text = candidate.text.trim().to_string();
        if !req.persist {
            outcomes.push(MemExtractOutcome {
                kind: MemExtractOutcomeKind::Stored,
                text,
                id: None,
                auto_relations: vec![],
            });
            continue;
        }

        let emb = s.embed_text(&text).unwrap_or_default();
        let metadata = serde_json::json!({
            "source": "chat",
            "session_id": req.session_id,
            "extracted": true,
            "supersedes_hint": fact.supersedes_hint,
        });
        let persisted = {
            let mut mem = s.mem.lock().unwrap();
            aos_platform::mem_sweep::persist_classified_fact(&mut mem, &text, metadata, emb)
        };
        // V2 keeps the legacy episodic write above for compatibility, then
        // adds a typed object when the extractor supplied semantic data.
        if s.mem.lock().unwrap().memory_v2_enabled()
            && (fact.kind.is_some() || fact.decision.is_some())
        {
            let kind = fact
                .kind
                .clone()
                .unwrap_or(MemoryObjectKind::Decision);
            let status = match kind {
                MemoryObjectKind::Decision
                | MemoryObjectKind::Goal
                | MemoryObjectKind::Problem
                | MemoryObjectKind::Preference => MemoryObjectStatus::Candidate,
                _ => MemoryObjectStatus::Accepted,
            };
            let source = MemorySourceRef {
                source_type: "chat".into(),
                source_id: session_meta.clone(),
                excerpt: Some(text.clone()),
                uri: None,
            };
            let semantic_req = MemObjectCreateRequest {
                namespace: "user:default".into(),
                kind,
                title: String::new(),
                content: text.clone(),
                status,
                confidence: 0.75,
                importance: 0.6,
                temporal: MemoryTemporal {
                    observed_at: Some(std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)),
                    ..Default::default()
                },
                source_refs: vec![source],
                visibility: "private".into(),
                metadata: serde_json::json!({"source":"chat", "session_id": session_meta}),
                decision: fact.decision.clone(),
                idempotency_key: Some(format!("chat:{}:{}", session_meta, text)),
            };
            let semantic_embedding = s.embed_text(&text).unwrap_or_default();
            let _ = s
                .mem
                .lock()
                .unwrap()
                .object_create(semantic_req, semantic_embedding);
        }
        let (outcome_kind, id, auto) = match persisted.kind {
            aos_platform::mem_sweep::PersistFactKind::Stored => {
                stored += 1;
                (
                    MemExtractOutcomeKind::Stored,
                    persisted.id,
                    persisted.relations,
                )
            }
            aos_platform::mem_sweep::PersistFactKind::SkippedDuplicate => {
                s.audit(AuditAppendRequest {
                    trace_id: format!("mem-extract-{}", session_meta),
                    actor: "service:platformd".into(),
                    action: "mem.extract".into(),
                    target: "skipped".into(),
                    detail: serde_json::json!({
                        "kind": "skipped_duplicate",
                        "existing_id": persisted.id,
                    }),
                });
                (
                    MemExtractOutcomeKind::SkippedDuplicate,
                    persisted.id,
                    persisted.relations,
                )
            }
        };
        if outcome_kind == MemExtractOutcomeKind::Stored {
            s.audit(AuditAppendRequest {
                trace_id: format!("mem-extract-{}", session_meta),
                actor: "service:platformd".into(),
                action: "mem.extract".into(),
                target: format!("stored:{}", id.unwrap_or(0)),
                detail: serde_json::json!({
                    "kind": "stored",
                    "id": id,
                    "text": text,
                    "auto_relations": auto.len(),
                }),
            });
        }
        outcomes.push(MemExtractOutcome {
            kind: outcome_kind,
            text,
            id,
            auto_relations: auto,
        });
    }

    s.audit(AuditAppendRequest {
        trace_id: format!("mem-extract-{}", session_meta),
        actor: "service:platformd".into(),
        action: "mem.extract".into(),
        target: "summary".into(),
        detail: serde_json::json!({
            "proposed": facts_proposed.len(),
            "stored": stored,
            "session_id": req.session_id,
        }),
    });

    Ok(MemExtractResponse {
        facts_proposed,
        outcomes,
        stored,
    })
}

async fn infer_extract_completion(
    bus: &aos_ipc::BusClient,
    model_id: Option<String>,
    user_prompt: &str,
) -> Result<String, String> {
    let infer_req = InferRequest {
        model_id,
        messages: vec![
            ChatMessage {
                role: "system".into(),
                content: MEM_EXTRACT_SYSTEM_PROMPT.into(),
            },
            ChatMessage {
                role: "user".into(),
                content: user_prompt.into(),
            },
        ],
        tools: vec![],
        params: InferParams {
            max_tokens: 512,
            temperature: 0.1,
            top_p: 0.9,
            seed: Some(42),
        },
        priority: 1,
        data_refs: vec![],
        images: vec![],
        routing: Some("local_only".into()),
    };
    let mut rx = bus
        .call_stream::<InferRequest, TokenEvent>("model.infer", &infer_req, vec![])
        .await
        .map_err(|e| e.to_string())?;
    let mut full = String::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            Ok(TokenEvent::Delta { text }) => full.push_str(&text),
            Ok(TokenEvent::Done { .. }) => break,
            Ok(TokenEvent::Error { message }) => {
                return Err(format!("mem.extract infer: {message}"));
            }
            Ok(_) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(full)
}

fn sweep_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Repasse quotidienne : sessions du jour local → mem.extract par tour.
async fn run_mem_sweep(
    s: &PlatformSubsystem,
    req: MemSweepRequest,
) -> Result<MemSweepResponse, String> {
    let offset = req
        .tz_offset_minutes
        .unwrap_or_else(aos_platform::mem_sweep::system_tz_offset_minutes);
    let now = sweep_now_ms();
    let day_key = aos_platform::mem_sweep::local_day_key(now, offset);
    let mem_dir = s.mem.lock().unwrap().dir().to_path_buf();
    let state = aos_platform::mem_sweep::SweepState::load(&mem_dir);
    if !req.force && state.last_local_day_key == day_key {
        return Ok(MemSweepResponse {
            local_day_key: day_key,
            sessions_scanned: 0,
            turns_replayed: 0,
            facts_proposed: 0,
            stored: 0,
            skipped_duplicate: 0,
            filtered: 0,
            relations_created: 0,
            last_pass_ms: state.last_pass_ms,
        });
    }

    let (day_start, day_end) = aos_platform::mem_sweep::local_day_bounds_ms(now, offset);
    let sessions = s
        .sessions
        .lock()
        .unwrap()
        .list(true)
        .map_err(|e| e.to_string())?;

    let mut sessions_scanned = 0usize;
    let mut turns_replayed = 0usize;
    let mut facts_proposed = 0usize;
    let mut stored = 0usize;
    let mut skipped_duplicate = 0usize;
    let mut filtered = 0usize;
    let mut relations_created = 0usize;

    for meta in sessions {
        let (_, messages) = match s.sessions.lock().unwrap().get(&meta.id) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !aos_platform::mem_sweep::session_active_on_day(&meta, &messages, day_start, day_end) {
            continue;
        }
        sessions_scanned += 1;
        let pairs = aos_platform::mem_sweep::pair_turns(&messages);
        for (user_text, assistant_text) in pairs {
            if aos_platform::mem_sweep::should_skip_sweep_turn(&user_text, &assistant_text) {
                continue;
            }
            turns_replayed += 1;
            if !req.persist {
                continue;
            }
            let extract_req = MemExtractRequest {
                user_text,
                assistant_text,
                session_id: Some(meta.id.clone()),
                model_id: req.model_id.clone(),
                persist: true,
            };
            let resp = run_mem_extract(s, extract_req).await?;
            facts_proposed += resp.facts_proposed.len();
            stored += resp.stored;
            for outcome in &resp.outcomes {
                match outcome.kind {
                    MemExtractOutcomeKind::SkippedDuplicate => skipped_duplicate += 1,
                    MemExtractOutcomeKind::FilteredSecret
                    | MemExtractOutcomeKind::FilteredEphemeral
                    | MemExtractOutcomeKind::FilteredTrace
                    | MemExtractOutcomeKind::SkippedEmpty => filtered += 1,
                    MemExtractOutcomeKind::Stored => {}
                }
                relations_created += outcome.auto_relations.len();
            }
        }
    }

    let last_pass_ms = sweep_now_ms();
    let new_state = aos_platform::mem_sweep::SweepState {
        last_pass_ms,
        last_local_day_key: day_key.clone(),
        relations_created: state.relations_created + relations_created as u64,
    };
    new_state.save(&mem_dir)?;

    s.audit(AuditAppendRequest {
        trace_id: format!("mem-sweep-{day_key}"),
        actor: "service:platformd".into(),
        action: "mem.sweep".into(),
        target: "summary".into(),
        detail: serde_json::json!({
            "local_day_key": day_key,
            "sessions_scanned": sessions_scanned,
            "turns_replayed": turns_replayed,
            "stored": stored,
            "skipped_duplicate": skipped_duplicate,
            "filtered": filtered,
            "relations_created": relations_created,
        }),
    });

    Ok(MemSweepResponse {
        local_day_key: day_key,
        sessions_scanned,
        turns_replayed,
        facts_proposed,
        stored,
        skipped_duplicate,
        filtered,
        relations_created,
        last_pass_ms,
    })
}

/// Nightly scan of recent chats for repeatable skill patterns (heuristic; no chat output).
/// Catch-up only after E22 — primary surfacing is `skill.pass.consider` under context pressure.
async fn run_skill_pass(
    s: &PlatformSubsystem,
    req: SkillPassRequest,
) -> Result<SkillPassResponse, String> {
    let offset = req
        .tz_offset_minutes
        .unwrap_or_else(aos_platform::mem_sweep::system_tz_offset_minutes);
    let now = sweep_now_ms();
    let day_key = aos_platform::skill_pass::local_day_key(now, offset);
    let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
    let mut state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);
    if !req.force && state.last_pass_local_day_key == day_key {
        return Ok(SkillPassResponse {
            local_day_key: day_key,
            candidates_found: 0,
            pending_pattern_id: state.pending.as_ref().map(|c| c.pattern_id.clone()),
            last_pass_ms: state.last_pass_ms,
        });
    }

    let lookback_ms = 14u64 * 86_400_000;
    let since_ms = now.saturating_sub(lookback_ms);
    let sessions = s
        .sessions
        .lock()
        .unwrap()
        .list(true)
        .map_err(|e| e.to_string())?;
    let mut loaded = Vec::new();
    for meta in sessions {
        if let Ok(pair) = s.sessions.lock().unwrap().get(&meta.id) {
            loaded.push(pair);
        }
    }
    let messages = aos_platform::skill_pass::collect_user_messages(&loaded, since_ms, now);
    let candidates = aos_platform::skill_pass::find_pattern_candidates(
        &messages,
        aos_platform::skill_pass::MIN_PATTERN_HITS,
    );
    let existing = aos_platform::skill_pass::existing_skill_names(&s.skills.lock().unwrap());
    let created: std::collections::HashSet<String> =
        state.created_pattern_ids.iter().cloned().collect();
    let mut best = aos_platform::skill_pass::pick_best_candidate(&candidates, &existing, &created);
    if let Some(ref mut cand) = best {
        // Nightly catch-up: morning gate still applies.
        cand.surface_now = false;
        cand.source_session_id = None;
    }

    // Internal only — never posted to chat.
    let _analysis = aos_platform::skill_pass::analysis_summary(&candidates);

    state.pending = best.clone();
    state.last_pass_ms = now;
    state.last_pass_local_day_key = day_key.clone();
    state.save(&skills_dir)?;

    s.audit(AuditAppendRequest {
        trace_id: format!("skill-pass-{day_key}"),
        actor: "service:platformd".into(),
        action: "skill.pass".into(),
        target: "summary".into(),
        detail: serde_json::json!({
            "local_day_key": day_key,
            "candidates_found": candidates.len(),
            "pending_pattern_id": best.as_ref().map(|c| &c.pattern_id),
            "messages_scanned": messages.len(),
            "catch_up": true,
        }),
    });

    Ok(SkillPassResponse {
        local_day_key: day_key,
        candidates_found: candidates.len(),
        pending_pattern_id: best.map(|c| c.pattern_id),
        last_pass_ms: now,
    })
}

async fn run_skill_pass_consider(
    s: &PlatformSubsystem,
    req: SkillPassConsiderRequest,
) -> Result<SkillPassConsiderResponse, String> {
    if req.session_id.trim().is_empty() {
        return Err("skill.pass.consider: session_id requis".into());
    }
    let offset = req
        .tz_offset_minutes
        .unwrap_or_else(aos_platform::mem_sweep::system_tz_offset_minutes);
    let now = sweep_now_ms();
    let skills_dir = s.skills.lock().unwrap().dir().to_path_buf();
    let mut state = aos_platform::skill_pass::SkillPassState::load(&skills_dir);

    let session_pair = s.sessions.lock().unwrap().get(&req.session_id).ok();
    let session_messages = session_pair.as_ref().map(|(_, msgs)| msgs.as_slice());

    let sessions = s
        .sessions
        .lock()
        .unwrap()
        .list(true)
        .map_err(|e| e.to_string())?;
    let mut loaded = Vec::new();
    for meta in sessions {
        if let Ok(pair) = s.sessions.lock().unwrap().get(&meta.id) {
            loaded.push(pair);
        }
    }

    let result = {
        let skills = s.skills.lock().unwrap();
        aos_platform::skill_pass::run_consider_pass(
            &mut state,
            &skills_dir,
            &skills,
            &req.session_id,
            session_messages,
            &loaded,
            &req.steer_texts,
            now,
            offset,
        )?
    };

    s.audit(AuditAppendRequest {
        trace_id: format!("skill-consider-{}", req.session_id),
        actor: "service:platformd".into(),
        action: "skill.pass.consider".into(),
        target: req.session_id.clone(),
        detail: serde_json::json!({
            "reason": req.reason,
            "estimated_tokens": req.estimated_tokens,
            "candidates_found": result.candidates_found,
            "pending_pattern_id": result.pending_pattern_id,
            "skipped_already_offered": result.skipped_already_offered,
            "instincts_upserted": result.instincts_upserted,
        }),
    });

    Ok(SkillPassConsiderResponse {
        local_day_key: result.local_day_key,
        candidates_found: result.candidates_found,
        pending_pattern_id: result.pending_pattern_id,
        skipped_already_offered: result.skipped_already_offered,
        offer: result.offer,
        instincts_upserted: result.instincts_upserted,
    })
}

fn install_catalogue_entry(
    s: &aos_platform::PlatformSubsystem,
    name: &str,
    approved: Option<Vec<String>>,
) -> Result<CatalogueInstallResponse, String> {
    let extra = s.extra_catalogue.lock().unwrap().clone();
    let bundled_cat = s.modules.lock().unwrap().catalogue().cloned();
    let entry = aos_platform::catalogue::find_entry(bundled_cat.as_ref(), &extra, name)
        .map_err(|e| e.to_string())?
        .clone();
    if entry.source == "community"
        && (!extra.enabled
            || extra
                .loaded
                .as_ref()
                .map(|c| !c.inner.signature_ok)
                .unwrap_or(true))
    {
        return Err("signature catalogue invalide".into());
    }
    if entry.kind == "module" && !entry.dependencies.is_empty() {
        let installed_names: std::collections::HashSet<String> = s
            .modules
            .lock()
            .unwrap()
            .list()
            .into_iter()
            .filter(|module| !module.quarantined)
            .map(|module| module.name)
            .collect();
        let missing: Vec<&str> = entry
            .dependencies
            .iter()
            .filter(|dependency| !installed_names.contains(dependency.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "dépendances de modules manquantes pour {}: {}",
                entry.name,
                missing.join(", ")
            ));
        }
    }
    let home = extra.home.clone();
    let approved = if entry.kind == "module" && entry.package.is_some() {
        // A signed pack hash authenticates its contents but never grants its
        // requested permissions. Keep the existing interactive cap review.
        approved
    } else {
        aos_platform::catalogue::bundled_install_approved_caps(
            bundled_cat.as_ref(),
            &entry,
            approved,
        )
    };
    let bundled_index = bundled_cat.as_ref().map(|c| c.path());
    let resolved = aos_platform::catalogue::resolve_package(
        &entry,
        &extra,
        &home,
        bundled_index,
        aos_platform::catalogue::fetch_bytes,
    )
    .map_err(|e| e.to_string())?;
    match resolved {
        aos_platform::catalogue::ResolvedPackage::Skill { bytes } => {
            match s
                .skills
                .lock()
                .unwrap()
                .install_from_markdown(&entry.name, &bytes, approved)
            {
                Ok(info) => Ok(CatalogueInstallResponse {
                    name: info.name,
                    kind: "skill".into(),
                    version: entry.version,
                    quarantined: false,
                }),
                Err(aos_platform::skill::SkillError::CapReviewRequired(caps)) => {
                    Err(format!("CAP_REVIEW:{caps}"))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        aos_platform::catalogue::ResolvedPackage::ModuleDir { path } => {
            match s.modules.lock().unwrap().install(&path, approved) {
                Ok(info) => Ok(CatalogueInstallResponse {
                    name: info.name,
                    kind: "module".into(),
                    version: info.version,
                    quarantined: info.quarantined,
                }),
                Err(aos_platform::module_rt::ModuleError::CapReviewRequired(caps)) => {
                    Err(format!("CAP_REVIEW:{caps}"))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        aos_platform::catalogue::ResolvedPackage::File { .. } => {
            Err("kind mcp : pas d'install depuis le catalogue extra".into())
        }
    }
}
