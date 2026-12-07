//! Exercise one owned stdio peer, including reverse calls while two prompts are in flight.
use super::*;
use serde_json::json;
use uuid::Uuid;

const PEER: &str = r#"
import sys, json
def receive():
    value=json.loads(sys.stdin.readline())
    assert value["jsonrpc"]=="2.0"
    return value
def send(**fields):
    print(json.dumps(dict(jsonrpc="2.0",**fields)),flush=True)
init=receive()
send(method="future/request",id="hello",params={})
assert receive()["error"]["code"]==-32601
send(id=init["id"],result={"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}})
a,b=receive(),receive()
send(id=b["id"],result={"sessionId":"second"})
send(id=a["id"],result={"sessionId":"first"})
left,right=receive(),receive()
send(method="session/update",params={"sessionId":"second","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"right"}}})
send(method="session/request_permission",id="17",params={"sessionId":"first","toolCall":{"toolCallId":"T","title":"Test","kind":"read"},"options":[{"optionId":"no","kind":"reject_once"}]})
ans=receive()
assert ans["id"]=="17" and ans["result"]["outcome"]=={"outcome":"selected","optionId":"no"}
send(id=right["id"],result={"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":1,"cachedReadTokens":0,"cachedWriteTokens":0,"thoughtTokens":0,"totalTokens":4}})
cancel=receive()
assert cancel=={"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"first"}}
send(id=left["id"],result={"stopReason":"cancelled"})
sys.stdin.read()
"#;

fn next(transport: &mut Transport, deadline: Instant) -> Event {
    loop {
        if let Some(event) = transport.poll(deadline).unwrap() {
            return event;
        }
    }
}

#[test]
fn owned_peer_routes_interleaved_turns_and_opaque_permission_ids() {
    let root = tempfile::tempdir().unwrap();
    let state = crate::state::State::new(root.path().join("state")).unwrap();
    let mut operation = state.metadata_probe().unwrap();
    let launcher = crate::launch::test_cache().unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut command = Command::new("python3");
    command.args(["-I", "-c", PEER]);
    let mut transport = Transport::start_probe(&launcher, &mut command, &mut operation).unwrap();
    transport.initialize(deadline).unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let a = transport
        .begin(
            Method::New { owner: first },
            json!({"cwd":"/","mcpServers":[]}),
            deadline,
        )
        .unwrap();
    let charge = transport.queued_bytes;
    transport.queued_bytes = WRITE_QUEUE_BYTES;
    let refusal = transport
        .begin(
            Method::New { owner: second },
            json!({"cwd":"/","mcpServers":[]}),
            deadline,
        )
        .unwrap_err();
    assert!(refusal.input_was_not_submitted());
    assert!(!transport.retired);
    transport.queued_bytes = charge;
    let b = transport
        .begin(
            Method::New { owner: second },
            json!({"cwd":"/","mcpServers":[]}),
            deadline,
        )
        .unwrap();
    assert!(matches!(next(&mut transport,deadline),Event::Reply(t,Ok(_)) if t == b));
    assert!(matches!(next(&mut transport,deadline),Event::Reply(t,Ok(_)) if t == a));
    let mut prompt = |session: &str| {
        transport
            .begin(
                Method::Prompt {
                    session: session.into(),
                },
                json!({"sessionId":session,"prompt":[]}),
                deadline,
            )
            .unwrap()
    };
    let left = prompt("first");
    let right = prompt("second");
    assert!(!transport.request_written(left));
    transport.flush().unwrap();
    assert!(transport.request_written(left) && transport.request_written(right));
    // Both prompt writes have completed without consuming any provider output.
    assert!(
        matches!(next(&mut transport,deadline),Event::Update{owner,session,update:wire::Update::AgentText(text)} if owner==second && session=="second" && text=="right")
    );
    let Event::Permission {
        owner,
        key,
        request,
    } = next(&mut transport, deadline)
    else {
        panic!("expected permission")
    };
    assert_eq!(owner, first);
    assert_eq!(request.tool_call.kind.as_deref(), Some("read"));
    transport.answer(&key, Some("no")).unwrap();
    assert!(matches!(next(&mut transport,deadline),Event::Reply(t,Ok(_)) if t==right));
    transport.cancel("first").unwrap();
    assert!(
        matches!(next(&mut transport,deadline),Event::Reply(t,Ok(v)) if t==left && v["stopReason"]=="cancelled")
    );
    transport.finish_probe(&operation).unwrap();
    operation.finish().unwrap();
}

#[test]
fn ambiguous_envelopes_are_rejected_before_routing() {
    for example in [
        r#"{"id":1,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"id":2,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":null,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":true,"method":"x"}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"ignored"}}"#,
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"k":1,"k":2}}}"#,
        r#"{"jsonrpc":"2.0","id":"x","error":{"code":"1","message":"oops"}}"#,
    ] {
        assert!(wire::parse(example.as_bytes()).is_err(), "{example}");
    }
    let mut peer = Peer::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    let (ticket, _) = peer
        .prepare(&Method::Initialize, wire::Hello::params(), deadline)
        .unwrap();
    peer.admit(ticket, Method::Initialize, deadline);
    let wrong = wire::parse(br#"{"jsonrpc":"2.0","id":"1","result":{}}"#).unwrap();
    assert!(peer.receive(wrong).is_err());
    let wrong_version = wire::parse(
        br#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2,"agentCapabilities":{}}}"#,
    )
    .unwrap();
    assert!(peer.receive(wrong_version).is_err());
}

#[test]
fn encoded_delivery_and_native_token_fields_use_real_wire_limits() {
    const JOIN_TEXT: usize = 4 * 1024 * 1024;
    let escaped = Value::String("\"".repeat(JOIN_TEXT));
    let bytes = encode(&escaped, OUTBOUND_BYTES).unwrap();
    assert!(bytes.len() > JOIN_TEXT);
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert_eq!(
        encode(&escaped, JOIN_TEXT).unwrap_err().code(),
        "output_limit"
    );
    let mut peer = Peer::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    for (method, params, result) in [
        (
            Method::Initialize,
            wire::Hello::params(),
            json!({"protocolVersion":1,"agentCapabilities":{}}),
        ),
        (
            Method::New {
                owner: Uuid::new_v4(),
            },
            json!({"cwd":"/","mcpServers":[]}),
            json!({"sessionId":"s"}),
        ),
    ] {
        let (ticket, _) = peer.prepare(&method, params, deadline).unwrap();
        peer.admit(ticket, method, deadline);
        peer.receive(wire::Frame::Reply(
            crate::approvals::NativeRequestId::Integer(ticket.id),
            Ok(result),
        ))
        .unwrap();
    }
    for (field, invalid) in [
        ("inputTokens", json!("many")),
        ("totalTokens", json!(-1)),
        ("thoughtTokens", json!(0.5)),
    ] {
        let method = Method::Prompt {
            session: "s".into(),
        };
        let (ticket, _) = peer
            .prepare(&method, json!({"sessionId":"s","prompt":[]}), deadline)
            .unwrap();
        peer.admit(ticket, method, deadline);
        let result = json!({"stopReason":"end_turn","usage":{field:invalid}});
        assert!(
            peer.receive(wire::Frame::Reply(
                crate::approvals::NativeRequestId::Integer(ticket.id),
                Ok(result)
            ))
            .is_err()
        );
    }
}

#[test]
fn passive_updates_can_follow_a_confirmed_metadata_close() {
    let mut peer = Peer::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    for (method, params, result) in [
        (
            Method::Initialize,
            wire::Hello::params(),
            json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"close":{}}}}),
        ),
        (
            Method::New {
                owner: Uuid::new_v4(),
            },
            json!({"cwd":"/","mcpServers":[]}),
            json!({"sessionId":"meta"}),
        ),
        (
            Method::Close {
                session: "meta".into(),
            },
            json!({"sessionId":"meta"}),
            json!({}),
        ),
    ] {
        let (ticket, _) = peer.prepare(&method, params, deadline).unwrap();
        peer.admit(ticket, method, deadline);
        peer.receive(wire::Frame::Reply(
            crate::approvals::NativeRequestId::Integer(ticket.id),
            Ok(result),
        ))
        .unwrap();
    }
    let update = |session: &str, value| {
        wire::Frame::Notify(
            "session/update".into(),
            json!({"sessionId":session,"update":value}),
        )
    };
    let usage = json!({"sessionUpdate":"usage_update","used":10,"size":1000});
    let (event, reply) = peer.receive(update("meta", usage.clone())).unwrap();
    assert!(event.is_none() && reply.is_none());
    assert!(peer.receive(update("unknown", usage)).is_err());
    assert!(
        peer.receive(update(
            "meta",
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"late"}})
        ))
        .is_err()
    );
}
