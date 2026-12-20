use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sms_core::*;

fn at(value: &str) -> DateTime<Utc> {
    value
        .parse::<DateTime<Utc>>()
        .expect("test timestamp must be valid RFC3339")
}

#[test]
fn direction_and_status_wire_values_match_storage_and_ui() {
    assert_eq!(serde_json::to_value(Direction::In).unwrap(), json!("in"));
    assert_eq!(serde_json::to_value(Direction::Out).unwrap(), json!("out"));

    let statuses = [
        (MessageStatus::Received, "received"),
        (MessageStatus::Queued, "queued"),
        (MessageStatus::InFlight, "in_flight"),
        (MessageStatus::DeviceAccepted, "device_accepted"),
        (MessageStatus::Submitted, "submitted"),
        (MessageStatus::Delivered, "delivered"),
        (MessageStatus::PartialFailed, "partial_failed"),
        (MessageStatus::Failed, "failed"),
        (MessageStatus::Unknown, "unknown"),
    ];
    for (status, expected) in statuses {
        assert_eq!(serde_json::to_value(status).unwrap(), json!(expected));
        assert_eq!(status.as_str(), expected);
    }

    assert_eq!(
        serde_json::to_value(JobStatus::DeviceAccepted).unwrap(),
        json!("device_accepted")
    );
    assert_eq!(
        JobStatus::PartialFailed.message_status(),
        MessageStatus::PartialFailed
    );
    assert_eq!(
        serde_json::to_value(PartStatus::SentToDevice).unwrap(),
        json!("sent_to_device")
    );
}

#[test]
fn smspc_known_events_roundtrip_with_firmware_json_names() {
    let ready = SmspcEvent::parse_json(r#"{"type":"ready","ver":"4.2.0"}"#).unwrap();
    assert_eq!(
        ready,
        SmspcEvent::Ready(ReadyEvent {
            ver: "4.2.0".to_owned()
        })
    );
    assert_eq!(
        serde_json::to_value(&ready).unwrap(),
        json!({"type":"ready","ver":"4.2.0"})
    );

    let alive_without_n = SmspcEvent::parse_json(r#"{"type":"alive"}"#).unwrap();
    assert_eq!(alive_without_n, SmspcEvent::Alive(AliveEvent { n: None }));
    let alive = SmspcEvent::parse_json(r#"{"type":"alive","n":7}"#).unwrap();
    assert_eq!(
        serde_json::to_value(&alive).unwrap(),
        json!({"type":"alive","n":7})
    );

    let raw_cached_sms = r#"{"type":"sms","from":"+10000000000","text":"hello\n世界 😀","id":"dev-1","cached":1,"meta_time":1700000000}"#;
    let event = SmspcEvent::parse_json(raw_cached_sms).unwrap();
    match &event {
        SmspcEvent::Sms(sms) => {
            assert_eq!(sms.from, "+10000000000");
            assert_eq!(sms.text, "hello\n世界 😀");
            assert_eq!(sms.id.as_deref(), Some("dev-1"));
            assert!(sms.cached);
            assert_eq!(
                sms.meta_time,
                Some(DeviceMetaTime::UnixSeconds(1_700_000_000))
            );
        }
        other => panic!("expected sms event, got {other:?}"),
    }
    let wire = serde_json::to_value(&event).unwrap();
    assert_eq!(
        wire,
        json!({
            "type": "sms",
            "from": "+10000000000",
            "text": "hello\n世界 😀",
            "id": "dev-1",
            "cached": 1,
            "meta_time": 1700000000
        })
    );
    assert_eq!(serde_json::from_value::<SmspcEvent>(wire).unwrap(), event);

    let live = SmspcEvent::parse_json(
        r#"{"type":"sms","from":"+10000000000","text":"live","id":"dev-2"}"#,
    )
    .unwrap();
    let live_wire = serde_json::to_value(&live).unwrap();
    assert!(live_wire.get("cached").is_none());
    assert!(live_wire.get("meta_time").is_none());
    assert_eq!(
        live,
        SmspcEvent::Sms(SmsEvent {
            from: "+10000000000".to_owned(),
            text: "live".to_owned(),
            id: Some("dev-2".to_owned()),
            cached: false,
            meta_time: None,
        })
    );

    let cache = SmspcEvent::parse_json(r#"{"type":"cache","flushed":3,"pending":1}"#).unwrap();
    assert_eq!(
        cache,
        SmspcEvent::Cache(CacheEvent {
            flushed: 3,
            pending: 1
        })
    );
    assert_eq!(
        serde_json::to_value(&cache).unwrap(),
        json!({"type":"cache","flushed":3,"pending":1})
    );
    assert_eq!(
        serde_json::from_value::<SmspcEvent>(json!({"type":"cache","flushed":3,"pending":1}))
            .unwrap(),
        cache
    );

    let error = SmspcEvent::parse_json(r#"{"type":"error","msg":"modem busy"}"#).unwrap();
    assert_eq!(
        error,
        SmspcEvent::Error(FirmwareErrorEvent {
            msg: Some("modem busy".to_owned())
        })
    );
    assert_eq!(
        serde_json::to_value(&error).unwrap(),
        json!({"type":"error","msg":"modem busy"})
    );
    let error_alias = SmspcEvent::parse_json(r#"{"type":"error","message":"alias"}"#).unwrap();
    assert_eq!(
        error_alias,
        SmspcEvent::Error(FirmwareErrorEvent {
            msg: Some("alias".to_owned())
        })
    );
}

#[test]
fn smspc_cached_flag_accepts_firmware_encodings_and_unknown_is_marked() {
    let as_bool = SmspcEvent::parse_json(
        r#"{"type":"sms","from":"+10000000000","text":"a","id":"1","cached":true}"#,
    )
    .unwrap();
    match as_bool {
        SmspcEvent::Sms(sms) => assert!(sms.cached),
        other => panic!("expected sms, got {other:?}"),
    }

    let as_zero = SmspcEvent::parse_json(
        r#"{"type":"sms","from":"+10000000000","text":"a","id":"1","cached":0}"#,
    )
    .unwrap();
    let zero_wire = serde_json::to_value(&as_zero).unwrap();
    assert_eq!(zero_wire.get("cached"), None);

    let invalid = SmspcEvent::parse_json(
        r#"{"type":"sms","from":"+10000000000","text":"a","id":"1","cached":2}"#,
    );
    assert!(invalid.is_err());

    let unknown =
        SmspcEvent::parse_json(r#"{"type":"diag","payload":{"secret":"ignored"}}"#).unwrap();
    assert_eq!(unknown, SmspcEvent::Unknown);
}

#[test]
fn smspc_raw_envelope_preserves_unknown_diagnostic_payload() {
    let raw = r#"{"type":"diag","seq":7,"detail":{"nested":[1,2,3]},"flag":true}"#;
    let envelope = SmspcEnvelope::parse_json(raw).unwrap();
    assert_eq!(envelope.kind, "diag");
    assert_eq!(envelope.fields.get("seq"), Some(&json!(7)));
    assert_eq!(
        envelope.fields.get("detail"),
        Some(&json!({"nested":[1,2,3]}))
    );

    let expected: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(serde_json::to_value(&envelope).unwrap(), expected);
    let encoded = serde_json::to_string(&envelope).unwrap();
    assert_eq!(SmspcEnvelope::parse_json(&encoded).unwrap(), envelope);
}

#[test]
fn capabilities_default_to_receive_only_and_provider_refuses_planning() {
    let capabilities = Capabilities::default();
    assert_eq!(capabilities, Capabilities::receive_only());
    assert!(capabilities.sms_receive);
    assert!(!capabilities.sms_tx);
    assert!(!capabilities.delivery_report);
    assert_eq!(
        capabilities.sms_tx_reason.as_deref(),
        Some("FIRMWARE_LOCAL_BRIDGE_REQUIRED")
    );

    let expected = json!({
        "smsReceive": true,
        "smsTx": false,
        "smsTxReason": "FIRMWARE_LOCAL_BRIDGE_REQUIRED",
        "deliveryReport": false
    });
    assert_eq!(serde_json::to_value(&capabilities).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<Capabilities>(expected).unwrap(),
        capabilities
    );

    let provider = ReceiveOnlySendProvider;
    assert_eq!(provider.capabilities(), capabilities);
    let request = SendQuoteParams {
        peer: Peer::new("+10000000000"),
        body: Body::new("synthetic body"),
    };
    assert_eq!(provider.plan(&request), Err(SendError::UnavailableFirmware));

    assert_eq!(
        serde_json::to_value(SendChannel::UsbLocal).unwrap(),
        json!("usb_local")
    );
    assert_eq!(
        serde_json::to_value(SendState::default()).unwrap(),
        json!({
            "maxUnicodeScalars": 1080,
            "noticeVersion": 1,
            "pendingJobIds": []
        })
    );
    assert!(send_notice_text(2).contains("预计 2 条"));
    assert_eq!(
        serde_json::to_value(RpcError::send_unavailable_firmware()).unwrap()["code"],
        json!("SEND_UNAVAILABLE_FIRMWARE")
    );
}

#[test]
fn preferences_defaults_and_partial_patch_wire_shape() {
    let defaults = Preferences::default();
    assert_eq!(
        serde_json::to_value(&defaults).unwrap(),
        json!({
            "background": "",
            "dim": "none",
            "closeAction": "",
            "window": null
        })
    );

    let parsed: Preferences = serde_json::from_value(json!({
        "dim": "weak",
        "closeAction": "minimize",
        "window": {"w": 1120, "h": 740, "l": -10, "t": 20}
    }))
    .unwrap();
    assert_eq!(parsed.background, "");
    assert_eq!(parsed.dim, DimLevel::Weak);
    assert_eq!(parsed.close_action, CloseAction::Minimize);
    assert_eq!(
        parsed.window,
        Some(WindowBounds {
            w: 1120,
            h: 740,
            l: -10,
            t: 20
        })
    );

    let patch = PreferencesPatch {
        dim: Some(DimLevel::Strong),
        ..PreferencesPatch::default()
    };
    assert_eq!(
        serde_json::to_value(&patch).unwrap(),
        json!({"dim":"strong"})
    );
}

#[test]
fn app_snapshot_roundtrip_matches_documented_camel_case_shape() {
    let now = at("2026-12-19T09:30:00Z");
    let snapshot = AppSnapshot {
        schema_version: 1,
        protocol: 1,
        revision: 37,
        instance_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        daemon_version: "0.1.0".to_owned(),
        server_time: now,
        connection: ConnectionSnapshot {
            state: ConnectionState::Online,
            reason: None,
            port: Some("COM3".to_owned()),
            firmware_version: Some("4.2.0".to_owned()),
            since: Some(now),
            last_valid_at: Some(now),
            last_error: None,
        },
        capabilities: Capabilities::default(),
        send: SendState {
            pending_job_ids: vec![RequestId::new("req-1")],
            ..SendState::default()
        },
        stats: SnapshotStats {
            conversations: 1,
            messages: 1,
            unread: 1,
        },
        preferences: Preferences::default(),
        conversations: vec![ConversationDto {
            peer: Peer::new("+10000000000"),
            preview: "hello".to_owned(),
            last_message_at: now,
            last_message_id: MessageId::new("msg-1"),
            unread_count: UnreadCount(1),
        }],
    };

    let expected = json!({
        "schemaVersion": 1,
        "protocol": 1,
        "revision": 37,
        "instanceId": "00000000-0000-4000-8000-000000000001",
        "daemonVersion": "0.1.0",
        "serverTime": "2026-12-19T09:30:00Z",
        "connection": {
            "state": "online",
            "port": "COM3",
            "firmwareVersion": "4.2.0",
            "since": "2026-12-19T09:30:00Z",
            "lastValidAt": "2026-12-19T09:30:00Z",
            "lastError": null
        },
        "capabilities": {
            "smsReceive": true,
            "smsTx": false,
            "smsTxReason": "FIRMWARE_LOCAL_BRIDGE_REQUIRED",
            "deliveryReport": false
        },
        "send": {
            "maxUnicodeScalars": 1080,
            "noticeVersion": 1,
            "pendingJobIds": ["req-1"]
        },
        "stats": {"conversations": 1, "messages": 1, "unread": 1},
        "preferences": {
            "background": "",
            "dim": "none",
            "closeAction": "",
            "window": null
        },
        "conversations": [{
            "peer": "+10000000000",
            "preview": "hello",
            "lastMessageAt": "2026-12-19T09:30:00Z",
            "lastMessageId": "msg-1",
            "unreadCount": 1
        }]
    });

    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value, expected);
    let decoded: AppSnapshot = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, snapshot);
}

#[test]
fn connection_reasons_and_optional_fields_roundtrip() {
    assert_eq!(ConnectionState::Degraded.as_str(), "degraded");
    assert_eq!(
        ConnectionReason::HeartbeatTimeout.as_str(),
        "HEARTBEAT_TIMEOUT"
    );
    assert_eq!(ConnectionReason::CliIntegrity.as_str(), "CLI_INTEGRITY");
    assert_eq!(ConnectionReason::DbCorrupt.as_str(), "DB_CORRUPT");

    let snapshot = ConnectionSnapshot {
        state: ConnectionState::Fault,
        reason: Some(ConnectionReason::DbCorrupt),
        port: None,
        firmware_version: None,
        since: None,
        last_valid_at: None,
        last_error: Some("database quick_check failed".to_owned()),
    };
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["state"], json!("fault"));
    assert_eq!(value["reason"], json!("DB_CORRUPT"));
    assert_eq!(value["port"], Value::Null);
    assert_eq!(value["lastError"], json!("database quick_check failed"));
    assert_eq!(
        serde_json::from_value::<ConnectionSnapshot>(value).unwrap(),
        snapshot
    );
    assert_eq!(ConnectionSnapshot::default(), ConnectionSnapshot::stopped());
}

#[test]
fn message_dto_uses_string_seq_and_omits_absent_optionals() {
    let now = at("2026-12-19T09:30:00Z");
    let message = Message {
        id: MessageId::new("msg-42"),
        seq: 42,
        peer: Peer::new("+10000000000"),
        direction: Direction::In,
        body: Body::new("line 1\n\"quoted\" 😀"),
        occurred_at: now,
        received_at: now,
        status: MessageStatus::Received,
        job_request_id: None,
        read_at: None,
        device_msg_id: Some("dev-1".to_owned()),
        device_cached: false,
        repaired: Some(true),
    };
    let dto = MessageDto::from(&message);
    assert_eq!(dto.seq, "42");
    assert_eq!(dto.repaired, Some(true));
    assert_eq!(dto.job_request_id, None);
    let value = serde_json::to_value(&dto).unwrap();
    assert_eq!(
        value,
        json!({
            "id": "msg-42",
            "seq": "42",
            "peer": "+10000000000",
            "direction": "in",
            "body": "line 1\n\"quoted\" 😀",
            "occurredAt": "2026-12-19T09:30:00Z",
            "receivedAt": "2026-12-19T09:30:00Z",
            "status": "received",
            "repaired": true
        })
    );
    assert_eq!(serde_json::from_value::<MessageDto>(value).unwrap(), dto);
}

#[test]
fn rpc_request_response_envelopes_match_documented_json() {
    let request = RpcRequest::new(RequestId::new("rpc-1"), methods::SNAPSHOT_GET, json!({}));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"v":1,"id":"rpc-1","method":"snapshot.get","params":{}})
    );
    assert_eq!(
        RpcRequest::parse_json(r#"{"v":1,"id":"rpc-1","method":"snapshot.get"}"#)
            .unwrap()
            .params,
        json!({})
    );

    let success = RpcResponse::success(RequestId::new("rpc-1"), json!({"items":[]}));
    let success_wire = serde_json::to_value(&success).unwrap();
    assert_eq!(
        success_wire,
        json!({"v":1,"id":"rpc-1","ok":true,"result":{"items":[]}})
    );
    assert_eq!(
        serde_json::from_value::<RpcResponse>(success_wire).unwrap(),
        success
    );

    let failure = RpcResponse::failure(
        RequestId::new("rpc-2"),
        RpcError::send_unavailable_firmware(),
    );
    let failure_wire = serde_json::to_value(&failure).unwrap();
    assert_eq!(
        failure_wire,
        json!({
            "v": 1,
            "id": "rpc-2",
            "ok": false,
            "error": {
                "code": "SEND_UNAVAILABLE_FIRMWARE",
                "message": "当前固件未启用本地发送桥",
                "retryable": false
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<RpcResponse>(failure_wire).unwrap(),
        failure
    );
    assert!(serde_json::from_value::<RpcResponse>(json!({"v":1,"id":"rpc-3","ok":true})).is_err());

    let future_code: RpcError = serde_json::from_value(
        json!({"code":"FUTURE_CODE","message":"ignore me","retryable":true}),
    )
    .unwrap();
    assert_eq!(future_code.code, RpcErrorCode::Unknown);
    assert!(future_code.retryable);
}

#[test]
fn rpc_method_payloads_follow_camel_case_contract() {
    let hello = HelloParams {
        protocol_min: 1,
        protocol_max: 1,
        client_kind: "tauri".to_owned(),
        client_version: "0.1.0".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(&hello).unwrap(),
        json!({
            "protocolMin": 1,
            "protocolMax": 1,
            "clientKind": "tauri",
            "clientVersion": "0.1.0"
        })
    );
    let list = MessagesListParams {
        peer: Peer::new("+10000000000"),
        before_id: None,
        limit: Some(100),
    };
    assert_eq!(
        serde_json::to_value(&list).unwrap(),
        json!({"peer":"+10000000000","limit":100})
    );
    let list_result = MessagesListResult {
        items: Vec::new(),
        next_before_id: None,
    };
    assert_eq!(
        serde_json::to_value(&list_result).unwrap(),
        json!({"items":[],"nextBeforeId":null})
    );
    let mark_read = MarkReadResult {
        peer: Peer::new("+10000000000"),
        unread_count: UnreadCount::ZERO,
        changed: true,
    };
    assert_eq!(
        serde_json::to_value(&mark_read).unwrap(),
        json!({"peer":"+10000000000","unreadCount":0,"changed":true})
    );
    assert_eq!(
        serde_json::to_value(SettingsUpdateParams {
            patch: PreferencesPatch::default()
        })
        .unwrap(),
        json!({"patch":{}})
    );
}

#[test]
fn notifications_roundtrip_typed_events_and_preserve_unknown_events() {
    let now = at("2026-12-19T09:30:00Z");
    let message = MessageDto {
        id: MessageId::new("msg-1"),
        seq: "42".to_owned(),
        peer: Peer::new("+10000000000"),
        direction: Direction::In,
        body: Body::new("hello"),
        occurred_at: now,
        received_at: now,
        status: MessageStatus::Received,
        status_label: None,
        job_request_id: None,
        read_at: None,
        repaired: None,
    };
    let conversation = ConversationDto {
        peer: Peer::new("+10000000000"),
        preview: "hello".to_owned(),
        last_message_at: now,
        last_message_id: MessageId::new("msg-1"),
        unread_count: UnreadCount(1),
    };
    let notification = ServerNotification::new(
        38,
        DaemonEvent::MessageReceived(MessageReceivedData {
            message,
            conversation,
        }),
    );
    let expected = json!({
        "v": 1,
        "event": "message.received",
        "revision": 38,
        "data": {
            "message": {
                "id": "msg-1",
                "seq": "42",
                "peer": "+10000000000",
                "direction": "in",
                "body": "hello",
                "occurredAt": "2026-12-19T09:30:00Z",
                "receivedAt": "2026-12-19T09:30:00Z",
                "status": "received"
            },
            "conversation": {
                "peer": "+10000000000",
                "preview": "hello",
                "lastMessageAt": "2026-12-19T09:30:00Z",
                "lastMessageId": "msg-1",
                "unreadCount": 1
            }
        }
    });
    assert_eq!(serde_json::to_value(&notification).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<ServerNotification>(expected).unwrap(),
        notification
    );
    assert_eq!(notification.event.name(), "message.received");

    let resync = ServerNotification::new(
        39,
        DaemonEvent::ResyncRequired(ResyncRequiredData {
            reason: ResyncReason::Lagged,
        }),
    );
    assert_eq!(
        serde_json::to_value(&resync).unwrap(),
        json!({
            "v": 1,
            "event": "resync_required",
            "revision": 39,
            "data": {"reason": "LAGGED"}
        })
    );
    assert_eq!(
        serde_json::from_value::<ServerNotification>(serde_json::to_value(&resync).unwrap())
            .unwrap(),
        resync
    );

    let raw_future = json!({
        "v": 1,
        "event": "future.event",
        "revision": 40,
        "data": {"x": 1, "nested": {"ok": true}}
    });
    let future: ServerNotification = serde_json::from_value(raw_future.clone()).unwrap();
    assert_eq!(future.event.name(), "future.event");
    assert!(matches!(
        future.event,
        DaemonEvent::Unknown { ref name, .. } if name == "future.event"
    ));
    assert_eq!(serde_json::to_value(&future).unwrap(), raw_future);

    let connection_event = ServerNotification::new(
        41,
        DaemonEvent::ConnectionChanged(ConnectionSnapshot {
            state: ConnectionState::Degraded,
            reason: Some(ConnectionReason::HeartbeatTimeout),
            port: Some("COM3".to_owned()),
            firmware_version: Some("4.2.0".to_owned()),
            since: Some(now),
            last_valid_at: Some(now),
            last_error: Some("heartbeat delayed".to_owned()),
        }),
    );
    let wire = serde_json::to_value(&connection_event).unwrap();
    assert_eq!(wire["event"], json!("connection.changed"));
    assert_eq!(wire["revision"], json!(41));
    assert_eq!(wire["data"]["state"], json!("degraded"));
    assert_eq!(
        serde_json::from_value::<ServerNotification>(wire).unwrap(),
        connection_event
    );
}

#[test]
fn protocol_constants_and_negotiation_are_v1_only() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(SCHEMA_VERSION, 1);
    assert_eq!(MAX_IPC_FRAME_BYTES, 1024 * 1024);
    assert_eq!(negotiate_protocol(1, 1), Some(1));
    assert_eq!(negotiate_protocol(0, 5), Some(1));
    assert_eq!(negotiate_protocol(2, 3), None);
    assert_eq!(negotiate_protocol(5, 2), None);
}
