use super::*;

const ID: &str = "ce402991-c3fa-4a80-8d64-ddeb3e7ae4eb";

fn root() -> std::path::PathBuf {
    std::env::current_dir().unwrap().canonicalize().unwrap()
}

fn review() -> Value {
    json!({
        "proposal_id": ID, "project_path": root(), "status": "awaiting_approval",
        "application_status": "awaiting_approval", "proposal_path": root().join("proposal"),
        "approval_expires_at": "2030-01-01T10:00:00+00:00", "file": "value.py", "test": "check.py",
        "validation": {"status":"passed","guest_exit_code":0x4700},
        "verified_diff": "é\r\n+VALUE = 2\r\n",
        "diff_sha256": "4639d7de5f62fb4936f73753332092d5e4b8ade608011da085dc1fbd7b6e2c0b"
    })
}

fn status(record: Value) -> Result<Value, String> {
    decode(
        &json!({"structuredContent":record}).to_string(),
        Some(ID),
        &root(),
    )
}

#[test]
fn prepare_and_poll_have_distinct_contracts() {
    let queued = json!({"proposal_id":ID, "status":"waiting"});
    let raw = json!({"structuredContent":queued}).to_string();
    assert_eq!(decode(&raw, None, &root()).unwrap(), queued);
    assert!(status(queued).is_err());
    assert!(decode("{}", None, &root()).is_err());
    assert_eq!(
        decode(
            r#"{"isError":true,"content":[{"text":"unavailable"}]}"#,
            Some(ID),
            &root()
        )
        .unwrap_err(),
        "unavailable"
    );
    for state in ["waiting", "running", "failed"] {
        let mut row = json!({"status":state,"proposal_id":ID,"project_path":root()});
        assert_eq!(status(row.clone()).unwrap()["current_status"], state);
        row["verified_diff"] = json!("misleading");
        assert!(status(row).is_err());
    }
}

#[test]
fn refresh_uses_application_state_not_original_verdict() {
    for state in [
        "awaiting_approval",
        "expired",
        "stale_target",
        "applied",
        "application_in_doubt",
    ] {
        let mut row = review();
        row["application_status"] = json!(state);
        let result = status(row.clone()).unwrap();
        assert_eq!(result["current_status"], state);
        assert_eq!(result["status"], "awaiting_approval");
        assert_eq!(result["verified_diff"], row["verified_diff"]);
    }
}

#[test]
fn reject_mismatched_review() {
    for (field, invalid) in [
        ("proposal_id", json!("different")),
        ("project_path", json!(root().parent().unwrap())),
        ("status", json!("unknown")),
        ("application_status", json!("unknown")),
        ("application_status", Value::Null),
        ("approval_expires_at", Value::Null),
        ("validation", json!({"status":"passed","guest_exit_code":0})),
        (
            "validation",
            json!({"status":"failed","guest_exit_code":0x4700}),
        ),
        ("verified_diff", json!("é\n+VALUE = 2\n")),
        ("diff_sha256", json!("not a digest")),
    ] {
        let mut row = review();
        row[field] = invalid;
        assert!(status(row).is_err(), "{field}");
    }
}

#[test]
fn pilot_requires_both_exact_capabilities_and_bound_profile() {
    let read = "fs.read:/host/demo/**".to_owned();
    assert!(check_caps("demo", &[CAPABILITY.into(), read.clone()]).is_ok());
    assert!(check_caps("demo", &[read]).is_err());
    assert!(check_caps("demo", &[CAPABILITY.into()]).is_err());
    assert!(check_caps(
        "other",
        &[CAPABILITY.into(), "fs.read:/host/demo/**".into()]
    )
    .is_err());
    let base = root();
    let mut profile: McpServerConfig=serde_json::from_value(json!({
        "command":base.join("python.exe"),
        "args":[base.join("pilot.py"),"--host-pilot","--project",base,"--runs",base.join("runs"),"--python-runtime",base.join("python")]
    })).unwrap();
    assert!(check_profile(&profile, &base).is_ok());
    assert!(check_profile(&profile, base.parent().unwrap()).is_err());
    profile.args[1] = "--other".into();
    assert!(check_profile(&profile, &base).is_err());
}
