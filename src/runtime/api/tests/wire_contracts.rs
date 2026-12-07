//! Wire contracts regressions.
use super::*;
#[test]
fn antigravity_legacy_hosted_reads_admit_new_codex_peers_and_refuse_gemini() {
    use crate::runtime::{core::preflight::Facts, hub::Caller};
    let root = crate::runtime::test_directory();
    let mut core = core(root.path());
    let mut old = agent("old");
    old.tool_catalog = crate::compatibility::AgentCatalog::V1;
    core.store().save(&old).unwrap();
    let current = agent("current");
    core.store().save(&current).unwrap();
    let caller = Caller::test_agent("old");
    for raw in [
        json!({"op":"agents"}),
        json!({"op":"status","target":"current"}),
    ] {
        let request = RequestEnvelope::new(raw);
        assert!(
            core.dispatch(&caller, "read", &request, &Facts::default())
                .is_ok()
        );
        let control = request.with_control_protocol(Some(1));
        assert_eq!(
            core.dispatch(&Caller::Human, "read", &control, &Facts::default())
                .map(crate::api::value)
                .unwrap_err()
                .code(),
            "incompatible_protocol"
        );
    }
    let mut gemini = agent("new");
    gemini.profile.provider = crate::config::Provider::Antigravity;
    core.store().save(&gemini).unwrap();
    let request = RequestEnvelope::new(json!({"op":"agents"}));
    assert_eq!(
        core.dispatch(&caller, "read", &request, &Facts::default())
            .map(crate::api::value)
            .unwrap_err()
            .code(),
        "incompatible_protocol"
    );
}

#[test]
fn antigravity_requires_v2_for_explicit_and_resolved_selections() {
    use crate::runtime::{core::preflight::Facts, hub::Caller};
    let root = crate::runtime::test_directory();
    let mut core = core(root.path());
    *core.config_mut() = crate::config::Config::parse("auth_profiles: {gemini: {provider: antigravity, method: subscription}}\ndefault_provider: antigravity\nproviders: {antigravity: {auth: gemini, model: gemini-4-hydrogen, effort: low}}\nroles: {reviewer: {auth: gemini}}").unwrap();
    for raw in [
        json!({"op":"options_catalog","provider":"antigravity"}),
        json!({"op":"spawn","role":"reviewer","body":"work"}),
        json!({"op":"spawn","body":"work"}),
        json!({"op":"auth_availability","auth":"gemini"}),
        json!({"op":"roles"}),
    ] {
        let request = RequestEnvelope::new(raw).with_control_protocol(Some(1));
        let answer = core
            .dispatch(&Caller::Human, "v1", &request, &Facts::default())
            .map(crate::api::value);
        assert_eq!(answer.unwrap_err().code(), "incompatible_protocol");
    }
    for (version, count) in [(1, 2), (2, 3)] {
        let request = RequestEnvelope::new(json!({"op":"options_catalog"}))
            .with_control_protocol(Some(version));
        let reply = core
            .dispatch(&Caller::Human, "catalog", &request, &Facts::default())
            .map(crate::api::value)
            .unwrap();
        assert_eq!(reply["catalogs"].as_array().unwrap().len(), count);
    }
    let mut legacy = agent("old");
    legacy.tool_catalog = crate::compatibility::AgentCatalog::V1;
    core.store().save(&legacy).unwrap();
    let request = RequestEnvelope::new(
        json!({"op":"batch","operations":[{"op":"spawn","body":"work","role":"reviewer","request_id":"child"}]}),
    );
    let result = core
        .dispatch(
            &Caller::test_agent("old"),
            "v1-batch",
            &request,
            &Facts::default(),
        )
        .map(crate::api::value);
    assert!(result.is_err());
    assert_eq!(core.store().active_count().unwrap(), 1);
}

#[test]
fn tool_schemas_match_current_contract() {
    let path = if cfg!(feature = "comb") {
        "v2/tool_schemas.json"
    } else {
        "v2/tool_schemas_core.json"
    };
    crate::compatibility::contract(path, tools());
}

#[test]
fn cli_request_serialization_preserves_nulls_omissions_and_batch_values() {
    let request = Request::Spawn(Box::new(SpawnArgs {
        role: "test".to_owned().into(),
        body: "body".to_owned().into(),
        cwd: PathBuf::from("/tmp").into(),
        auth: Input::nullable(None),
        model: Input::nullable(None),
        effort: Input::nullable(None),
        lifetime: Input::Missing,
        ..SpawnArgs::default()
    }));
    assert_eq!(
        serde_json::to_value(request).unwrap(),
        json!({
            "op": "spawn",
            "role": "test",
            "body": "body",
            "cwd": "/tmp",
            "auth": null,
            "model": null,
            "effort": null
        })
    );
    assert_eq!(
        serde_json::to_value(Request::Agents(AgentsArgs {
            after: 0.into(),
            limit: 200.into(),
            parent: Input::nullable(None),
            auth: Input::Missing,
            ..AgentsArgs::default()
        }))
        .unwrap(),
        json!({"op":"agents","after":0,"limit":200,"parent":null})
    );
    assert_eq!(
        serde_json::to_value(Request::Messages(MessagesArgs {
            target: "a".to_owned().into(),
            before: Input::nullable(None),
            limit: 100.into()
        }))
        .unwrap(),
        json!({"op":"messages","target":"a","before":null,"limit":100})
    );
    assert_eq!(
        serde_json::to_value(Request::Status(StatusArgs {
            target: "a".to_owned().into(),
            ..Default::default()
        }))
        .unwrap(),
        json!({"op":"status","target":"a"})
    );
    assert_eq!(
        serde_json::to_value(Request::Status(StatusArgs {
            target: "a".to_owned().into(),
            instructions: false.into()
        }))
        .unwrap(),
        json!({"op":"status","target":"a","instructions":false})
    );
    for operations in [
        json!(false),
        json!([{"op":"send","request_id":"x","extra":3.0}, null]),
    ] {
        let request = Request::Batch(BatchArgs {
            join: Input::Missing,
            operations: Input::from_value(operations.clone()),
        });
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"op":"batch","operations":operations})
        );
    }
}

#[test]
fn tool_validation_accepts_current_per_operation_inputs() {
    for (name, args) in [
        (
            "hive_spawn",
            json!({"body":"task","request_id":"empty-instructions","instructions":""}),
        ),
        ("hive_agents", json!({"limit":0})),
        ("hive_read", json!({"target":"a","limit":0})),
        ("hive_messages", json!({"target":"a","limit":0,"before":0})),
        (
            "hive_spawn",
            json!({"role":" ","body":"body","request_id":"x"}),
        ),
        (
            "hive_batch",
            json!({
                "request_id": "outer",
                "operations": [
                    {
                        "op": "terminate",
                        "target": "a",
                        "request_id": "inner"
                    }
                ]
            }),
        ),
    ] {
        validate_tool(name, &args).unwrap();
    }
}
