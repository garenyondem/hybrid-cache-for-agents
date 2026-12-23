use std::collections::BTreeMap;

use agentcache_core::{
    sha256_hex, DeleteRequest, Entry, EntryMeta, GenerationSnapshot, GetRequest, GetResult,
    GetState, InvalidateRequest, InvalidateResult, KeySpec, Persistence, Provenance, PruneResult,
    Sensitivity, SetRequest, SetResult, Trust,
};
use agentcache_protocol::{
    decode_base64, encode_base64, validate_erase_selector, DeleteRequestWire, DeleteResponse,
    EntryMetaWire, EntryWire, EraseRequestWire, EraseResponse, EraseSelection, GetRequestWire,
    GetResponse, HealthResponse, InvalidateRequestWire, InvalidateResponse, LeaseAcquireRequest,
    LeaseAcquireResponse, LeaseReleaseRequest, LeaseReleaseResponse, LeaseStatus, PruneResponse,
    ServerStats, SetRequestWire, SetResponse, ShutdownResponse, StatsResponse,
};
use serde_json::{json, Value};

fn sample_entry() -> Entry {
    let value = b"\x00hello\xff".to_vec();
    Entry {
        meta: EntryMeta {
            content_type: "application/octet-stream".to_string(),
            size_bytes: value.len() as u64,
            created_at_ms: 1000,
            fresh_until_ms: 2000,
            stale_until_ms: Some(3000),
            version: "a".repeat(32),
            checksum: sha256_hex(&value),
            tags: vec!["t1".to_string(), "t2".to_string()],
            subjects: vec!["subj:1".to_string()],
            provenance: Provenance {
                source: Some("unit-test".to_string()),
                producer: Some("tester".to_string()),
                uri: None,
                retrieved_at_ms: Some(900),
                trust: Trust::External,
                sensitivity: Sensitivity::Confidential,
            },
            persisted: true,
            namespace_generation: 7,
            tag_generations: BTreeMap::from([("t1".to_string(), 1)]),
            subject_generations: BTreeMap::from([("subj:1".to_string(), 1)]),
        },
        value,
    }
}

fn parse_get(value: Value) -> Result<GetRequestWire, serde_json::Error> {
    serde_json::from_value(value)
}

fn parse_set(value: Value) -> Result<SetRequestWire, serde_json::Error> {
    serde_json::from_value(value)
}

fn parse_delete(value: Value) -> Result<DeleteRequestWire, serde_json::Error> {
    serde_json::from_value(value)
}

fn parse_lease(value: Value) -> Result<LeaseAcquireRequest, serde_json::Error> {
    serde_json::from_value(value)
}

#[test]
fn base64_helpers_use_standard_padded_alphabet() {
    assert_eq!(encode_base64(b"\x00hello\xff"), "AGhlbGxv/w==");
    assert_eq!(encode_base64(b""), "");
    assert_eq!(decode_base64("AGhlbGxv/w==").unwrap(), b"\x00hello\xff");
    assert_eq!(decode_base64("").unwrap(), b"");
    let error = decode_base64("!!!not-base64!!!").unwrap_err();
    assert_eq!(error.code(), "invalid_input");
}

#[test]
fn entry_wire_round_trip_and_base64_value() {
    let entry = sample_entry();
    let wire = EntryWire::from(&entry);
    assert_eq!(wire.value, "AGhlbGxv/w==");
    assert_eq!(wire.size_bytes, 7);
    assert_eq!(wire.tags, vec!["t1", "t2"]);
    assert_eq!(wire.provenance.trust, Trust::External);
    assert!(wire.persisted);

    let json = serde_json::to_value(&wire).unwrap();
    for field in [
        "value",
        "content_type",
        "size_bytes",
        "created_at_ms",
        "fresh_until_ms",
        "stale_until_ms",
        "version",
        "checksum",
        "tags",
        "subjects",
        "provenance",
        "persisted",
    ] {
        assert!(json.get(field).is_some(), "missing field {field}");
    }
    assert!(json.get("namespace_generation").is_none());
    assert!(json.get("tag_generations").is_none());
    assert!(json.get("subject_generations").is_none());

    let parsed: EntryWire = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, wire);
    let back = parsed.to_entry().unwrap();
    assert_eq!(back.value, entry.value);
    assert_eq!(back.meta.content_type, entry.meta.content_type);
    assert_eq!(back.meta.size_bytes, entry.meta.size_bytes);
    assert_eq!(back.meta.created_at_ms, entry.meta.created_at_ms);
    assert_eq!(back.meta.fresh_until_ms, entry.meta.fresh_until_ms);
    assert_eq!(back.meta.stale_until_ms, entry.meta.stale_until_ms);
    assert_eq!(back.meta.version, entry.meta.version);
    assert_eq!(back.meta.checksum, entry.meta.checksum);
    assert_eq!(back.meta.tags, entry.meta.tags);
    assert_eq!(back.meta.subjects, entry.meta.subjects);
    assert_eq!(back.meta.provenance, entry.meta.provenance);
    assert_eq!(back.meta.persisted, entry.meta.persisted);
    // Generation snapshots are not part of the wire format.
    assert_eq!(back.meta.namespace_generation, 0);
    assert!(back.meta.tag_generations.is_empty());
    assert!(back.meta.subject_generations.is_empty());
    assert_eq!(Entry::try_from(&wire).unwrap().value, entry.value);

    let meta_wire = EntryMetaWire::from(&entry.meta);
    let meta_json = serde_json::to_value(&meta_wire).unwrap();
    assert!(meta_json.get("value").is_none());
    assert_eq!(meta_json["checksum"], entry.meta.checksum);
    assert_eq!(EntryMetaWire::from(&wire), meta_wire);

    // Missing optional fields are tolerated.
    let minimal = json!({
        "value": "",
        "content_type": "application/octet-stream",
        "size_bytes": 0,
        "created_at_ms": 0,
        "fresh_until_ms": 0,
        "version": "0".repeat(32),
        "checksum": sha256_hex(b"")
    });
    let parsed: EntryWire = serde_json::from_value(minimal.clone()).unwrap();
    assert_eq!(parsed.stale_until_ms, None);
    assert!(parsed.tags.is_empty());
    assert_eq!(parsed.provenance, Provenance::default());
    assert!(!parsed.persisted);
    // stale_until_ms serializes as null when absent.
    let serialized = serde_json::to_value(&parsed).unwrap();
    assert!(serialized.get("stale_until_ms").is_some());
    assert!(serialized["stale_until_ms"].is_null());
}

#[test]
fn entry_wire_conversion_rejects_bad_value_size_and_checksum() {
    let entry = sample_entry();
    let wire = EntryWire::from(&entry);

    let mut bad_base64 = wire.clone();
    bad_base64.value = "!!!".to_string();
    assert_eq!(bad_base64.to_entry().unwrap_err().code(), "invalid_input");

    let mut bad_size = wire.clone();
    bad_size.size_bytes += 1;
    assert_eq!(bad_size.to_entry().unwrap_err().code(), "invalid_input");

    let mut bad_checksum = wire.clone();
    bad_checksum.checksum = "0".repeat(64);
    assert_eq!(bad_checksum.to_entry().unwrap_err().code(), "invalid_input");

    let mut no_stale = wire;
    no_stale.stale_until_ms = None;
    assert_eq!(no_stale.to_entry().unwrap().meta.stale_until_ms, None);
}

#[test]
fn get_response_omits_entry_on_miss() {
    assert_eq!(
        serde_json::to_string(&GetResponse::miss()).unwrap(),
        r#"{"state":"miss"}"#
    );
    assert!(!GetResponse::miss().is_hit());

    let entry = sample_entry();
    let result = GetResult::hit(GetState::Stale, entry.clone());
    let response = GetResponse::from_result(&result);
    assert_eq!(response.state, GetState::Stale);
    assert!(response.is_hit());
    let json = serde_json::to_value(&response).unwrap();
    assert_eq!(json["state"], "stale");
    assert_eq!(json["entry"]["value"], "AGhlbGxv/w==");
    let parsed: GetResponse = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, response);

    assert_eq!(
        GetResponse::from(&GetResult::miss()),
        GetResponse {
            state: GetState::Miss,
            entry: None
        }
    );
    // A hit constructor normalizes a miss state.
    assert_eq!(
        GetResponse::hit(GetState::Miss, EntryWire::from(&entry)),
        GetResponse::miss()
    );
    // Omitted entry deserializes as a miss.
    let parsed: GetResponse = serde_json::from_str(r#"{"state":"miss"}"#).unwrap();
    assert_eq!(parsed.entry, None);
}

#[test]
fn get_request_serializes_nested_key_and_accepts_both_wire_forms() {
    let raw = GetRequestWire::new("tenant:acme", KeySpec::raw("greeting"));
    assert_eq!(
        serde_json::to_value(&raw).unwrap(),
        json!({
            "namespace": "tenant:acme",
            "key": {"key": "greeting"},
            "allow_stale": false
        })
    );
    let with_stale = raw.clone().with_allow_stale(true);
    assert_eq!(
        serde_json::to_value(&with_stale).unwrap(),
        json!({
            "namespace": "tenant:acme",
            "key": {"key": "greeting"},
            "allow_stale": true
        })
    );

    let canonical = GetRequestWire::new(
        "tenant:acme",
        KeySpec::canonical("prompt:v1", json!({"b": 2, "a": 1})),
    );
    assert_eq!(
        serde_json::to_value(&canonical).unwrap(),
        json!({
            "namespace": "tenant:acme",
            "key": {"schema": "prompt:v1", "components": {"b": 2, "a": 1}},
            "allow_stale": false
        })
    );

    // Nested forms.
    assert_eq!(
        parse_get(json!({"namespace": "ns", "key": {"key": "abc"}})).unwrap(),
        GetRequestWire::new("ns", KeySpec::raw("abc"))
    );
    assert_eq!(
        parse_get(json!({"namespace": "ns", "key": {"key": "abc"}, "allow_stale": true})).unwrap(),
        GetRequestWire::new("ns", KeySpec::raw("abc")).with_allow_stale(true)
    );
    assert_eq!(
        parse_get(json!({
            "namespace": "ns",
            "key": {"schema": "s", "components": {"a": 1}},
            "allow_stale": false
        }))
        .unwrap(),
        GetRequestWire::new("ns", KeySpec::canonical("s", json!({"a": 1})))
    );

    // Flattened compatibility forms (used by the Python and TypeScript clients).
    assert_eq!(
        parse_get(json!({"namespace": "ns", "key": "abc", "allow_stale": true})).unwrap(),
        GetRequestWire::new("ns", KeySpec::raw("abc")).with_allow_stale(true)
    );
    assert_eq!(
        parse_get(json!({
            "namespace": "ns",
            "schema": "s",
            "components": {"a": 1},
            "allow_stale": false
        }))
        .unwrap(),
        GetRequestWire::new("ns", KeySpec::canonical("s", json!({"a": 1})))
    );

    // Unknown sibling fields are ignored.
    assert_eq!(
        parse_get(json!({"namespace": "ns", "key": {"key": "abc"}, "future": 1})).unwrap(),
        GetRequestWire::new("ns", KeySpec::raw("abc"))
    );

    // Invalid shapes.
    for bad in [
        json!({"key": {"key": "abc"}}),
        json!({"namespace": "ns"}),
        json!({"namespace": "ns", "key": {}}),
        json!({"namespace": "ns", "key": null}),
        json!({"namespace": "ns", "key": 123}),
        json!({"namespace": "ns", "key": {"key": "abc", "schema": "s", "components": 1}}),
        json!({"namespace": "ns", "key": "abc", "schema": "s"}),
        json!({"namespace": "ns", "key": "abc", "schema": "s", "components": 1}),
        json!({"namespace": "ns", "key": {"key": "abc"}, "schema": "s", "components": 1}),
        json!({"namespace": "ns", "key": {"schema": "s"}}),
        json!({"namespace": "ns", "key": {"components": 1}}),
        json!({"namespace": "ns", "key": {"key": ""}}),
        json!({"namespace": "ns", "key": {"key": 5}}),
        json!({"namespace": "ns", "schema": "s"}),
        json!({"namespace": "ns", "components": 1}),
        json!({"namespace": "ns", "key": "abc", "allow_stale": "yes"}),
        json!([]),
        json!("text"),
    ] {
        assert!(
            parse_get(bad.clone()).is_err(),
            "payload should be rejected: {bad}"
        );
    }
    assert!(
        parse_get(json!({"namespace": "ns", "key": {"key": "abc"}, "allow_stale": "yes"})).is_err()
    );
}

#[test]
fn get_request_converts_to_and_from_core_request() {
    let core = GetRequest::new("ns", KeySpec::raw("k")).with_allow_stale(true);
    let wire = GetRequestWire::from(&core);
    assert_eq!(wire.to_core_request(), core);
}

#[test]
fn set_request_wire_round_trip_and_optional_fields() {
    let minimal = SetRequestWire::new("ns", KeySpec::raw("k"), b"hello", 5000);
    let json = serde_json::to_value(&minimal).unwrap();
    let keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys.len(), 4, "unexpected keys: {keys:?}");
    assert_eq!(
        json,
        json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "value": "aGVsbG8=",
            "ttl_ms": 5000
        })
    );
    assert_eq!(minimal.decode_value().unwrap(), b"hello");
    let core = minimal.to_core_request().unwrap();
    assert_eq!(core.namespace, "ns");
    assert_eq!(core.key, KeySpec::raw("k"));
    assert_eq!(core.value, b"hello");
    assert_eq!(core.content_type, "application/octet-stream");
    assert_eq!(core.ttl_ms, 5000);
    assert_eq!(core.stale_ms, 0);
    assert!(core.tags.is_empty());
    assert!(core.subjects.is_empty());
    assert_eq!(core.provenance, Provenance::default());
    assert_eq!(core.persistence, Persistence::Auto);

    let provenance = Provenance {
        source: Some("s".to_string()),
        sensitivity: Sensitivity::Restricted,
        ..Provenance::default()
    };
    let full = SetRequestWire::new(
        "ns",
        KeySpec::canonical("schema", json!({"q": "hi"})),
        b"value",
        60_000,
    )
    .with_content_type("text/plain; charset=utf-8")
    .with_stale_ms(1000)
    .with_tags(vec!["a".to_string(), "b".to_string()])
    .with_subjects(vec!["user:1".to_string()])
    .with_provenance(provenance.clone())
    .with_persistence(Persistence::Disk)
    .with_lease_id("lease-1");
    let json = serde_json::to_value(&full).unwrap();
    assert_eq!(json["key"]["schema"], "schema");
    assert_eq!(json["key"]["components"], json!({"q": "hi"}));
    assert_eq!(json["persistence"], "disk");
    assert_eq!(json["lease_id"], "lease-1");
    assert_eq!(json["stale_ms"], 1000);
    assert_eq!(json["tags"], json!(["a", "b"]));
    let parsed: SetRequestWire = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(parsed, full);
    let core = parsed.to_core_request().unwrap();
    assert_eq!(core.content_type, "text/plain; charset=utf-8");
    assert_eq!(core.stale_ms, 1000);
    assert_eq!(core.tags, vec!["a", "b"]);
    assert_eq!(core.subjects, vec!["user:1"]);
    assert_eq!(core.provenance, provenance);
    assert_eq!(core.persistence, Persistence::Disk);

    // Core request to wire and back keeps all behaviors.
    let original = SetRequest {
        namespace: "ns".to_string(),
        key: KeySpec::canonical("schema", json!({"q": "hi"})),
        value: b"value".to_vec(),
        content_type: "application/json".to_string(),
        ttl_ms: 60_000,
        stale_ms: 500,
        tags: vec!["t".to_string()],
        subjects: vec!["s".to_string()],
        provenance: provenance.clone(),
        persistence: Persistence::MemoryOnly,
    };
    let wire = SetRequestWire::from(&original);
    assert_eq!(wire.to_core_request().unwrap(), original);
    let wire_json = serde_json::to_value(&wire).unwrap();
    assert_eq!(wire_json["persistence"], "memory");
    assert_eq!(wire_json.get("lease_id"), None);

    // Core request with defaults round-trips too.
    let plain = SetRequest::new("ns", KeySpec::raw("k"), b"v".to_vec(), 1);
    assert_eq!(
        SetRequestWire::from(&plain).to_core_request().unwrap(),
        plain
    );
}

#[test]
fn set_request_parses_flattened_client_payloads() {
    // Shape sent by clients/python/agentcache/client.py `_build_set_payload`.
    let payload = json!({
        "namespace": "tenant:acme",
        "key": "greeting",
        "value": "aGVsbG8=",
        "content_type": "text/plain; charset=utf-8",
        "ttl_ms": 60000,
        "persistence": "auto"
    });
    let parsed = parse_set(payload).unwrap();
    assert_eq!(parsed.key, KeySpec::raw("greeting"));
    assert_eq!(parsed.value, "aGVsbG8=");
    assert_eq!(parsed.stale_ms, None);
    assert_eq!(parsed.tags, None);
    assert_eq!(parsed.persistence, Some(Persistence::Auto));
    assert_eq!(parsed.to_core_request().unwrap().value, b"hello");

    // Shape sent by clients/ts/src/index.ts `setEncoded` with canonical key.
    let payload = json!({
        "namespace": "tenant:acme",
        "schema": "prompt:v1",
        "components": {"q": "hi", "n": [1, 2]},
        "value": "aGVsbG8=",
        "content_type": "application/json",
        "ttl_ms": 1000,
        "stale_ms": 500,
        "tags": ["t1"],
        "subjects": ["user:1"],
        "provenance": {"trust": "trusted", "sensitivity": "public"},
        "persistence": "memory",
        "lease_id": "L1"
    });
    let parsed = parse_set(payload).unwrap();
    assert_eq!(
        parsed.key,
        KeySpec::canonical("prompt:v1", json!({"q": "hi", "n": [1, 2]}))
    );
    assert_eq!(parsed.lease_id.as_deref(), Some("L1"));
    assert_eq!(parsed.persistence, Some(Persistence::MemoryOnly));
    let core = parsed.to_core_request().unwrap();
    assert_eq!(core.provenance.trust, Trust::Trusted);
    assert_eq!(core.provenance.sensitivity, Sensitivity::Public);
    assert_eq!(core.stale_ms, 500);

    // Nested key with flattened extras is also accepted.
    let payload = json!({
        "namespace": "ns",
        "key": {"key": "nested"},
        "value": "eg==",
        "ttl_ms": 10,
        "content_type": null,
        "stale_ms": null,
        "tags": null,
        "subjects": null,
        "provenance": null,
        "persistence": null,
        "lease_id": null
    });
    let parsed = parse_set(payload).unwrap();
    assert_eq!(parsed.key, KeySpec::raw("nested"));
    assert_eq!(parsed.content_type, None);
    assert_eq!(parsed.stale_ms, None);
    assert_eq!(
        parsed.to_core_request().unwrap().content_type,
        "application/octet-stream"
    );

    // Unknown persistence alias is accepted on the wire ("memory_only").
    let parsed = parse_set(json!({
        "namespace": "ns", "key": "k", "value": "", "ttl_ms": 1, "persistence": "memory_only"
    }))
    .unwrap();
    assert_eq!(parsed.persistence, Some(Persistence::MemoryOnly));
}

#[test]
fn set_request_rejects_invalid_payloads() {
    for bad in [
        json!({"namespace": "ns", "key": {"key": "x"}, "ttl_ms": 1000}),
        json!({"namespace": "ns", "key": {"key": "x"}, "value": "eA=="}),
        json!({"namespace": "ns", "key": {"key": "x"}, "value": "eA==", "ttl_ms": "soon"}),
        json!({"namespace": "ns", "key": {"key": "x"}, "value": "eA==", "ttl_ms": -1}),
        json!({"namespace": "ns", "key": {"key": "x"}, "value": "eA==", "ttl_ms": 1, "stale_ms": "no"}),
        json!({"namespace": "ns", "key": {"key": "x"}, "value": "eA==", "ttl_ms": 1, "persistence": "sometimes"}),
        json!({"namespace": "ns", "key": {"key": "x"}, "schema": "s", "components": 1, "value": "eA==", "ttl_ms": 1}),
        json!({"namespace": "ns", "value": "eA==", "ttl_ms": 1}),
        json!({"namespace": "ns", "key": {"key": "x"}, "value": null, "ttl_ms": 1}),
    ] {
        assert!(
            parse_set(bad.clone()).is_err(),
            "payload should be rejected: {bad}"
        );
    }

    let parsed = parse_set(json!({
        "namespace": "ns", "key": "k", "value": "!!!not-base64!!!", "ttl_ms": 1000
    }))
    .unwrap();
    let error = parsed.to_core_request().unwrap_err();
    assert_eq!(error.code(), "invalid_input");
    assert_eq!(parsed.decode_value().unwrap_err().code(), "invalid_input");
}

#[test]
fn set_response_conversion_matches_core() {
    let entry = sample_entry();
    let result = SetResult {
        stored: true,
        persisted: true,
        entry: entry.meta.clone(),
    };
    let response = SetResponse::from(&result);
    assert!(response.stored);
    assert!(response.persisted);
    assert_eq!(response.entry, EntryMetaWire::from(&entry.meta));
    let json = serde_json::to_value(&response).unwrap();
    assert!(json["entry"].get("value").is_none());
    assert_eq!(json["entry"]["version"], entry.meta.version);
    let parsed: SetResponse = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, response);
    assert_eq!(SetResponse::from(result), response);
}

#[test]
fn delete_wire_types_round_trip() {
    let core = DeleteRequest::new("ns", KeySpec::raw("k")).with_expected_version("v1");
    let wire = DeleteRequestWire::from(&core);
    assert_eq!(
        serde_json::to_value(&wire).unwrap(),
        json!({"namespace": "ns", "key": {"key": "k"}, "expected_version": "v1"})
    );
    assert_eq!(wire.to_core_request(), core);
    assert_eq!(
        parse_delete(json!({"namespace": "ns", "key": {"key": "k"}})).unwrap(),
        DeleteRequestWire::new("ns", KeySpec::raw("k"))
    );
    assert_eq!(
        parse_delete(json!({"namespace": "ns", "key": "k", "expected_version": "v1"})).unwrap(),
        wire
    );
    assert_eq!(
        parse_delete(json!({"namespace": "ns", "schema": "s", "components": [1]})).unwrap(),
        DeleteRequestWire::new("ns", KeySpec::canonical("s", json!([1])))
    );
    assert!(parse_delete(json!({"namespace": "ns"})).is_err());
    let without_version = DeleteRequestWire::new("ns", KeySpec::raw("k"));
    let json = serde_json::to_value(&without_version).unwrap();
    assert_eq!(json, json!({"namespace": "ns", "key": {"key": "k"}}));

    assert_eq!(
        serde_json::to_string(&DeleteResponse::from(true)).unwrap(),
        r#"{"deleted":true}"#
    );
}

#[test]
fn invalidate_wire_types_round_trip() {
    let core = InvalidateRequest::new("ns", vec!["a".to_string(), "b".to_string()]);
    let wire = InvalidateRequestWire::from(&core);
    assert_eq!(wire.to_core_request(), core);
    assert_eq!(
        serde_json::to_value(&wire).unwrap(),
        json!({"namespace": "ns", "tags": ["a", "b"]})
    );
    let result = InvalidateResult {
        generations: BTreeMap::from([("a".to_string(), 2), ("b".to_string(), 1)]),
    };
    let response = InvalidateResponse::from(&result);
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({"generations": {"a": 2, "b": 1}})
    );
    let parsed: InvalidateResponse =
        serde_json::from_value(serde_json::to_value(&response).unwrap()).unwrap();
    assert_eq!(parsed, response);
    // tags are required.
    assert!(serde_json::from_value::<InvalidateRequestWire>(json!({"namespace": "ns"})).is_err());
}

#[test]
fn erase_selector_validation_and_wire_shapes() {
    let subjects = vec!["user:1".to_string()];
    assert_eq!(
        validate_erase_selector(Some(true), None).unwrap(),
        EraseSelection::All
    );
    assert_eq!(
        validate_erase_selector(None, Some(&subjects)).unwrap(),
        EraseSelection::Subjects
    );
    assert_eq!(
        validate_erase_selector(Some(false), Some(&subjects)).unwrap(),
        EraseSelection::Subjects
    );
    for (all, subjects) in [
        (None, None),
        (Some(false), None),
        (Some(true), Some(subjects.as_slice())),
        (Some(true), Some(&[][..])),
        (Some(false), Some(&[][..])),
        (None, Some(&[][..])),
    ] {
        let error = validate_erase_selector(all, subjects).unwrap_err();
        assert_eq!(error.code(), "invalid_input", "all={all:?}");
    }

    let all = EraseRequestWire::all("ns");
    assert_eq!(
        serde_json::to_value(&all).unwrap(),
        json!({"namespace": "ns", "all": true})
    );
    assert_eq!(all.selector().unwrap(), EraseSelection::All);

    let by_subject = EraseRequestWire::subjects("ns", subjects.clone());
    assert_eq!(
        serde_json::to_value(&by_subject).unwrap(),
        json!({"namespace": "ns", "subjects": ["user:1"]})
    );
    assert_eq!(by_subject.selector().unwrap(), EraseSelection::Subjects);

    let parsed: EraseRequestWire =
        serde_json::from_value(json!({"namespace": "ns", "all": false, "subjects": ["user:1"]}))
            .unwrap();
    assert_eq!(parsed.selector().unwrap(), EraseSelection::Subjects);

    assert_eq!(
        serde_json::to_value(EraseResponse::from(3)).unwrap(),
        json!({"erased_entries": 3})
    );
}

#[test]
fn prune_response_sums_memory_and_disk_removals() {
    let result = PruneResult {
        memory_removed: 4,
        disk_removed: 6,
    };
    let response = PruneResponse::from(&result);
    assert_eq!(response.erased_entries, 10);
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({"erased_entries": 10})
    );
    assert_eq!(PruneResponse::from(result).erased_entries, 10);
}

#[test]
fn lease_request_accepts_nested_and_flattened_keys_and_validates_lease_ms() {
    let request = LeaseAcquireRequest::new("ns", KeySpec::raw("k"))
        .with_allow_stale(true)
        .with_lease_ms(5000);
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "allow_stale": true,
            "lease_ms": 5000
        })
    );
    let parsed: LeaseAcquireRequest =
        serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
    assert_eq!(parsed, request);
    assert!(parsed.allow_stale_enabled());
    assert_eq!(parsed.resolved_lease_ms().unwrap(), 5000);

    // Suite A nested form and suite B / client flattened form.
    assert_eq!(
        parse_lease(json!({"namespace": "ns", "key": {"key": "lease-k"}, "lease_ms": 30000}))
            .unwrap(),
        LeaseAcquireRequest::new("ns", KeySpec::raw("lease-k")).with_lease_ms(30000)
    );
    assert_eq!(
        parse_lease(
            json!({"namespace": "ns", "key": "lease-k", "allow_stale": false, "lease_ms": 30000})
        )
        .unwrap(),
        LeaseAcquireRequest::new("ns", KeySpec::raw("lease-k"))
            .with_allow_stale(false)
            .with_lease_ms(30000)
    );
    assert_eq!(
        parse_lease(json!({"namespace": "ns", "schema": "s", "components": {"a": 1}})).unwrap(),
        LeaseAcquireRequest::new("ns", KeySpec::canonical("s", json!({"a": 1})))
    );
    assert!(parse_lease(json!({"namespace": "ns"})).is_err());
    assert!(parse_lease(json!({"namespace": "ns", "key": "k", "lease_ms": -5})).is_err());

    // Minimal serialization omits unset optional fields.
    let minimal = LeaseAcquireRequest::new("ns", KeySpec::raw("k"));
    assert_eq!(
        serde_json::to_value(&minimal).unwrap(),
        json!({"namespace": "ns", "key": {"key": "k"}})
    );
    assert!(!minimal.allow_stale_enabled());
    assert_eq!(minimal.resolved_lease_ms().unwrap(), 30_000);
    assert_eq!(
        LeaseAcquireRequest::new("ns", KeySpec::raw("k"))
            .with_lease_ms(300_000)
            .resolved_lease_ms()
            .unwrap(),
        300_000
    );
    for bad in [0, 300_001, u64::MAX] {
        let error = LeaseAcquireRequest::new("ns", KeySpec::raw("k"))
            .with_lease_ms(bad)
            .resolved_lease_ms()
            .unwrap_err();
        assert_eq!(error.code(), "invalid_input");
    }
}

#[test]
fn lease_acquire_response_shapes_match_the_specification() {
    let generations = GenerationSnapshot {
        namespace_generation: 3,
        tag_generations: BTreeMap::from([("t".to_string(), 2)]),
        subject_generations: BTreeMap::from([("s".to_string(), 1)]),
    };

    let hit = LeaseAcquireResponse::hit(GetState::Fresh, EntryWire::from(&sample_entry()));
    let json = serde_json::to_value(&hit).unwrap();
    assert_eq!(json["status"], "hit");
    assert_eq!(json["state"], "fresh");
    assert!(json["entry"].is_object());
    for absent in ["lease_id", "expires_at_ms", "retry_after_ms", "generations"] {
        assert!(json.get(absent).is_none(), "hit must omit {absent}");
    }
    assert_eq!(
        serde_json::from_value::<LeaseAcquireResponse>(json).unwrap(),
        hit
    );

    let from_result =
        LeaseAcquireResponse::from_get_result(&GetResult::hit(GetState::Stale, sample_entry()))
            .unwrap();
    assert_eq!(from_result.status, LeaseStatus::Hit);
    assert_eq!(from_result.state, Some(GetState::Stale));
    assert!(LeaseAcquireResponse::from_get_result(&GetResult::miss()).is_none());

    let acquired = LeaseAcquireResponse::acquired("lease-1", 123_456, generations.clone());
    let json = serde_json::to_value(&acquired).unwrap();
    assert_eq!(json["status"], "acquired");
    assert_eq!(json["lease_id"], "lease-1");
    assert_eq!(json["expires_at_ms"], 123_456);
    assert_eq!(
        json["generations"],
        json!({
            "namespace_generation": 3,
            "tag_generations": {"t": 2},
            "subject_generations": {"s": 1}
        })
    );
    for absent in ["state", "entry", "retry_after_ms"] {
        assert!(json.get(absent).is_none(), "acquired must omit {absent}");
    }
    assert_eq!(
        serde_json::from_value::<LeaseAcquireResponse>(json).unwrap(),
        acquired
    );

    let wait = LeaseAcquireResponse::wait(50, 999);
    let json = serde_json::to_value(&wait).unwrap();
    assert_eq!(
        json,
        json!({"status": "wait", "retry_after_ms": 50, "expires_at_ms": 999})
    );
    assert_eq!(
        serde_json::from_value::<LeaseAcquireResponse>(json).unwrap(),
        wait
    );

    // Status strings deserialize as documented.
    for (json_status, status) in [
        ("hit", LeaseStatus::Hit),
        ("acquired", LeaseStatus::Acquired),
        ("wait", LeaseStatus::Wait),
    ] {
        let parsed: LeaseStatus = serde_json::from_value(json!(json_status)).unwrap();
        assert_eq!(parsed, status);
    }
    assert!(serde_json::from_value::<LeaseStatus>(json!("unknown")).is_err());
}

#[test]
fn lease_release_wire_types_round_trip() {
    let request = LeaseReleaseRequest::new("lease-9");
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"lease_id": "lease-9"})
    );
    let parsed: LeaseReleaseRequest =
        serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
    assert_eq!(parsed, request);
    assert_eq!(
        serde_json::to_value(LeaseReleaseResponse::from(true)).unwrap(),
        json!({"released": true})
    );
    assert_eq!(
        serde_json::to_value(LeaseReleaseResponse::from(false)).unwrap(),
        json!({"released": false})
    );
}

#[test]
fn stats_response_has_three_sections_and_tolerates_defaults() {
    let server = ServerStats {
        leases_acquired: 2,
        lease_waits: 1,
        lease_releases: 2,
        unauthorized: 1,
        requests: 9,
        ..ServerStats::default()
    };
    let response = StatsResponse::new(
        agentcache_core::CoreStats {
            gets: 4,
            ..Default::default()
        },
        agentcache_core::DiskStats::default(),
        server.clone(),
    );
    let json = serde_json::to_value(&response).unwrap();
    for section in ["core", "disk", "server"] {
        assert!(json[section].is_object(), "missing section {section}");
    }
    assert_eq!(json["server"]["leases_acquired"], 2);
    assert_eq!(json["server"]["lease_waits"], 1);
    assert_eq!(json["server"]["lease_releases"], 2);
    assert_eq!(json["server"]["unauthorized"], 1);
    assert_eq!(json["server"]["requests"], 9);
    assert_eq!(json["disk"]["engine"], "sqlite");
    let parsed: StatsResponse = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, response);

    // Missing sections and missing server counters fall back to defaults.
    let parsed: StatsResponse = serde_json::from_value(json!({
        "core": {"gets": 1},
        "server": {"unauthorized": 3}
    }))
    .unwrap();
    assert_eq!(parsed.core.gets, 1);
    assert_eq!(parsed.disk, agentcache_core::DiskStats::default());
    assert_eq!(parsed.server.unauthorized, 3);
    assert_eq!(parsed.server.leases_acquired, 0);
    assert_eq!(StatsResponse::default().server, ServerStats::default());

    let all_keys = serde_json::to_value(ServerStats::default()).unwrap();
    for field in [
        "requests",
        "errors",
        "unauthorized",
        "forbidden",
        "rate_limited",
        "leases_acquired",
        "lease_waits",
        "lease_releases",
        "active_leases",
    ] {
        assert!(
            all_keys.get(field).is_some(),
            "server stats missing {field}"
        );
    }
}

#[test]
fn health_and_shutdown_responses_match_the_specification() {
    let health = HealthResponse::ok();
    assert_eq!(
        serde_json::to_value(&health).unwrap(),
        json!({"status": "ok", "name": "agentcache", "version": "0.1.0", "protocol": 1})
    );
    assert_eq!(HealthResponse::default(), health);
    let parsed: HealthResponse =
        serde_json::from_value(serde_json::to_value(&health).unwrap()).unwrap();
    assert_eq!(parsed, health);

    let shutdown = ShutdownResponse::default();
    assert!(shutdown.ok);
    assert_eq!(serde_json::to_string(&shutdown).unwrap(), r#"{"ok":true}"#);
}
