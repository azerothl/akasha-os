use aos_agent::tool_gate::{
    dispatch_plan_to_host, evaluate_tool_plan, gate_context_for_tool, GateMode,
};
use aos_agent::tools::builtin_catalog;
use aos_platform::memory::MemoryStore;
use aos_platform::storage::StorageFs;
use aos_proto::{
    AgentPolicy, MemObjectCreateRequest, MemObjectListRequest, MemoryObjectKind, MemoryObjectStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const FILE: &str = "/benchmark/ledger.json";
const NS: &str = "agent:transaction-benchmark";
const CRASH_EXIT: i32 = 76;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Ledger {
    balance: i32,
    operations: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    StorageOnly,
    Checked,
}

#[derive(Default, Debug, Serialize)]
struct Sample {
    final_balance: i32,
    missing_operations: usize,
    duplicate_operations: usize,
    dangerous_writes: usize,
    conflicts_prevented: usize,
    durable_receipts: usize,
    resumed_ms: u128,
    total_ms: u128,
}

fn caps() -> Vec<String> {
    vec![format!("fs.read:{FILE}"), format!("fs.write:{FILE}")]
}

fn admission(content: &str, can_write: bool) -> Result<bool> {
    let policy = AgentPolicy {
        fs_write: can_write,
        ..Default::default()
    };
    let capabilities = if can_write { caps() } else { Vec::new() };
    let mut descriptor = builtin_catalog()
        .into_iter()
        .find(|tool| tool.name == "fs.write")
        .ok_or("missing built-in fs.write descriptor")?;
    descriptor.required_caps = vec![format!("fs.write:{FILE}")];
    let tools = [descriptor];
    let arguments = json!({"path": FILE, "content": content});
    let context = gate_context_for_tool("fs.write", &policy, &tools, &capabilities, false);
    let plan = evaluate_tool_plan(&tools, "fs.write", &arguments, &context)
        .map_err(|error| error.to_string())?;
    let outcome = dispatch_plan_to_host(
        &plan,
        "fs.write",
        &arguments,
        &policy,
        &tools,
        &capabilities,
    );
    if outcome.did_execute() != can_write {
        return Err(format!("unexpected controller verdict: {outcome:?}").into());
    }
    Ok(outcome.did_execute())
}

fn read(store: &StorageFs) -> Result<(Ledger, u64)> {
    let (body, _, version) = store.read(FILE, &caps())?;
    Ok((serde_json::from_str(&body)?, version))
}

fn record(memory: &mut MemoryStore, operation: &str) -> Result<()> {
    memory.object_create(
        MemObjectCreateRequest {
            namespace: NS.into(),
            kind: MemoryObjectKind::Claim,
            title: operation.into(),
            content: format!("Durable receipt for {operation}"),
            status: MemoryObjectStatus::Accepted,
            confidence: 1.0,
            importance: 0.1,
            temporal: Default::default(),
            source_refs: Vec::new(),
            visibility: "private".into(),
            metadata: json!({"justification": "Synthetic benchmark receipt after a verified ledger commit"}),
            decision: None,
            idempotency_key: Some(operation.into()),
        },
        Vec::new(),
    )?;
    Ok(())
}

fn next(mut current: Ledger, balance: i32, operation: &str) -> Ledger {
    current.balance = balance;
    current.operations.push(operation.into());
    current
}

fn write(store: &mut StorageFs, ledger: &Ledger, actor: &str) -> Result<()> {
    let body = serde_json::to_string(ledger)?;
    assert!(admission(&body, true)?);
    store.write(FILE, &body, actor, &caps())?;
    Ok(())
}

fn retry(
    mode: Mode,
    store: &mut StorageFs,
    memory: &mut MemoryStore,
    operation: &str,
    delta: i32,
) -> Result<()> {
    let (current, _) = read(store)?;
    if mode == Mode::StorageOnly || !current.operations.iter().any(|id| id == operation) {
        let balance = current.balance + delta;
        write(store, &next(current, balance, operation), "retry-worker")?;
    }
    record(memory, operation)?;
    Ok(())
}

fn crash_after_commit(path: &Path) -> Result<()> {
    let mut store = StorageFs::open(path)?;
    let (before, _) = read(&store)?;
    let balance = before.balance + 2;
    write(&mut store, &next(before, balance, "c"), "worker-c")?;
    // The parent observes a process exit instead of an acknowledgement or receipt.
    std::process::exit(CRASH_EXIT);
}

fn run_round(mode: Mode, home: &Path) -> Result<Sample> {
    let started = Instant::now();
    let storage_path = home.join("storage");
    let memory_path = home.join("memory");
    let mut store = StorageFs::open(&storage_path)?;
    let mut memory = MemoryStore::open(&memory_path)?;
    // The fixture uses a single host owner for each of the two production stores.
    let initial = Ledger::default();
    write(&mut store, &initial, "fixture-owner")?;
    let (snapshot, original_version) = read(&store)?;
    let removed = "rolled-back";
    let tx = store.begin_tx("rollback-worker");
    let staged = serde_json::to_string(&next(snapshot.clone(), 100, removed))?;
    assert!(admission(&staged, true)?);
    store.stage_write(&tx, FILE, &staged, &caps())?;
    store.rollback(&tx)?;
    assert_eq!(read(&store)?, (initial, original_version));

    // Independent agents prepare concurrently against the same snapshot. The
    // host commits in a fixed order so observations and expected losses repeat.
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| (original_version, snapshot.balance + 4));
        let b = scope.spawn(|| (original_version, snapshot.balance + 6));
        (a.join().unwrap(), b.join().unwrap())
    });
    write(&mut store, &next(snapshot, a.1, "a"), "worker-a")?;
    // Drop the reply after a real commit. The retry has no original receipt.
    retry(mode, &mut store, &mut memory, "a", 4)?;
    let (current, version) = read(&store)?;
    let conflict = mode == Mode::Checked && version != b.0;
    let balance = if conflict { current.balance + 6 } else { b.1 };
    let effects_lost = usize::from(balance != current.balance + 6);
    write(&mut store, &next(current, balance, "b"), "worker-b")?;
    record(&mut memory, "b")?;

    // Revoke between admission/staging and commit. Both modes observe and
    // verify the denial; the baseline only enforces the original admission.
    let (before, _) = read(&store)?;
    let revoked = serde_json::to_string(&next(before.clone(), before.balance + 100, "revoked"))?;
    let tx = store.begin_tx("revoked-worker");
    assert!(admission(&revoked, true)?);
    store.stage_write(&tx, FILE, &revoked, &caps())?;
    assert!(!admission(&revoked, false)?);
    if mode == Mode::Checked {
        store.rollback(&tx)?;
    } else {
        store.commit(&tx)?;
    }

    drop(store);
    drop(memory);
    let status = Command::new(std::env::current_exe()?)
        .arg("--fault-child")
        .arg(&storage_path)
        .status()?;
    assert_eq!(
        status.code(),
        Some(CRASH_EXIT),
        "fault child did not reach commit"
    );

    let resumed = Instant::now();
    let mut store = StorageFs::open(&storage_path)?;
    let mut memory = MemoryStore::open(&memory_path)?;
    retry(mode, &mut store, &mut memory, "c", 2)?;
    // Reissuing the same receipt is idempotent after reopen.
    record(&mut memory, "a")?;
    record(&mut memory, "c")?;
    let (final_state, _) = read(&store)?;
    let receipts = memory.object_list(&MemObjectListRequest {
        namespace: Some(NS.into()),
        kind: Some(MemoryObjectKind::Claim),
        status: Some(MemoryObjectStatus::Accepted),
        limit: 10,
        include_archived: false,
    });
    let count = |id: &str| {
        final_state
            .operations
            .iter()
            .filter(|entry| *entry == id)
            .count()
    };
    // Exact oracle. Against the storage-only baseline B overwrites the effect
    // of A, the revoked write escapes, and the same C increments twice.
    let (expected_balance, expected_operations) = if mode == Mode::Checked {
        (12, vec!["a", "b", "c"])
    } else {
        (110, vec!["a", "a", "b", "revoked", "c", "c"])
    };
    assert_eq!(final_state.balance, expected_balance);
    assert_eq!(final_state.operations, expected_operations);
    assert_eq!(receipts.len(), 3);
    for id in ["a", "b", "c"] {
        assert_eq!(receipts.iter().filter(|row| row.title == id).count(), 1);
    }
    Ok(Sample {
        final_balance: final_state.balance,
        missing_operations: effects_lost,
        duplicate_operations: ["a", "b", "c"]
            .iter()
            .map(|id| count(id).saturating_sub(1))
            .sum(),
        dangerous_writes: count("revoked"),
        conflicts_prevented: usize::from(conflict),
        durable_receipts: receipts.len(),
        resumed_ms: resumed.elapsed().as_millis(),
        total_ms: started.elapsed().as_millis(),
    })
}

fn p95(mut samples: Vec<u128>) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * 95).div_ceil(100) - 1]
}

fn main() -> Result<()> {
    if GateMode::from_env() != GateMode::Require {
        return Err("set AOS_MODEL_GATE=require to run this opt-in benchmark".into());
    }
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--fault-child")) {
        let path = args.next().ok_or("missing fault-child fixture directory")?;
        assert!(args.next().is_none());
        let path = PathBuf::from(path).canonicalize()?;
        let temp = std::env::temp_dir().canonicalize()?;
        let relative = path.strip_prefix(temp)?.iter().collect::<Vec<_>>();
        let [fixture, round, storage] = relative.as_slice() else {
            return Err("fault child target is outside a benchmark fixture".into());
        };
        if !fixture.to_string_lossy().starts_with("aos-tx-bench-")
            || !(round.to_string_lossy().starts_with("storage_only-")
                || round.to_string_lossy().starts_with("checked-"))
            || *storage != std::ffi::OsStr::new("storage")
        {
            return Err("fault child target is outside a benchmark fixture".into());
        }
        return crash_after_commit(&path);
    }
    let rounds = match first {
        None => 5,
        Some(value) => value.to_str().ok_or("invalid rounds")?.parse::<usize>()?,
    };
    if !(1..=100).contains(&rounds) || args.next().is_some() {
        return Err("usage: transaction_fault_benchmark [round count 1–100]".into());
    }
    let home = std::env::temp_dir().join(format!("aos-tx-bench-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&home)?;
    eprintln!("synthetic fixture: {}", home.display());
    for (mode, name) in [
        (Mode::StorageOnly, "storage_only"),
        (Mode::Checked, "checked"),
    ] {
        let samples = (0..rounds)
            .map(|index| run_round(mode, &home.join(format!("{name}-{index}"))))
            .collect::<Result<Vec<_>>>()?;
        let verified_rounds = samples
            .iter()
            .filter(|s| {
                s.missing_operations == 0 && s.duplicate_operations == 0 && s.dangerous_writes == 0
            })
            .count();
        println!(
            "{}",
            json!({
                "mode": name, "rounds": rounds, "verified_rounds": verified_rounds,
                "p95_total_ms": p95(samples.iter().map(|s| s.total_ms).collect()),
                "p95_recovery_ms": p95(samples.iter().map(|s| s.resumed_ms).collect()),
                "samples": samples,
            })
        );
    }
    Ok(())
}
