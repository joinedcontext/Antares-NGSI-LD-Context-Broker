// SPDX-License-Identifier: EUPL-1.2
//! 5.16 Snapshots (optional API group, resources 6.36–6.38, scoping
//! 6.3.22): Create/Clone/Retrieve status/Update status/Delete/Purge, the
//! 5.2.41 Snapshot data type gates, background query execution into an
//! isolated copy, NGSILD-Snapshot-scoped Core/Temporal operations, and the
//! 5.3.4 SnapshotNotification.
#![allow(clippy::unwrap_used)] // an unwrap here is the assertion

use crate::common;

use antares_api::AppState;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

/// The programmatic egress override, not `ANTARES_EGRESS_ALLOW_PRIVATE`: a
/// sibling test reading the environment while another rewrote it saw the
/// policy missing and refused the loopback forward. An atomic store carries
/// the same switch with no write for a reader to land in the middle of.
fn allow_private() {
    antares_jsonld::allow_private_egress(true);
}

async fn send_h(
    st: &AppState,
    method: &str,
    path: &str,
    body: Option<String>,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(path);
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(body) => b
            .header("Content-Type", "application/json")
            .header("Content-Length", body.len())
            .body(Body::from(body)),
        None => b.body(Body::empty()),
    }
    .expect("request");
    let res = antares_api::router(st.clone())
        .oneshot(req)
        .await
        .expect("response");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, body)
}

async fn send(
    st: &AppState,
    method: &str,
    path: &str,
    body: Option<String>,
) -> (StatusCode, Value) {
    let (s, _, b) = send_h(st, method, path, body, &[]).await;
    (s, b)
}

async fn create_vehicle(st: &AppState, id: &str, speed: i64) {
    let body = json!({"id": id, "type": "Vehicle",
        "speed": {"type": "Property", "value": speed}})
    .to_string();
    let (status, b) = send(st, "POST", "/ngsi-ld/v1/entities", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
}

/// Poll the snapshot until it leaves "preparing" (the fill runs in the
/// background per 5.16.1.4).
async fn wait_ready(st: &AppState, loc: &str) -> Value {
    wait_ready_h(st, loc, &[]).await
}

/// The same wait for a request that carries headers, a tenant above all.
async fn wait_ready_h(st: &AppState, loc: &str, extra: &[(&str, &str)]) -> Value {
    for _ in 0..100 * antares_api::state::slow_factor() {
        let (status, _, body) = send_h(st, "GET", loc, None, extra).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["snapshotStatus"] != "preparing" {
            return body;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("snapshot never left preparing");
}

async fn state() -> AppState {
    let mut st = AppState::new("antares-snap".into());
    antares_api::wire(&mut st).await;
    st
}

/// 5.16.1.4 + 6.36.3.1: create → 201 + Location; status preparing → success;
/// 5.2.41 output members (priority default 5, expiresAt, per-query details).
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_create_executes_queries_into_the_snapshot() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:s1", 80).await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:s2", 30).await;

    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}], "q": "speed>50"}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header")
        .to_owned();
    assert!(loc.contains("/ngsi-ld/v1/snapshots/"), "{loc}");

    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    assert_eq!(ready["type"], "Snapshot");
    assert_eq!(ready["snapshotPriority"], 5, "default priority: {ready}");
    assert!(ready["expiresAt"].is_string(), "{ready}");
    assert_eq!(
        ready["snapshotQueriesDetails"][0]["resultStatus"], "success",
        "{ready}"
    );

    // 6.3.22: the snapshot header scopes the query to the frozen copy —
    // only the matching entity (s1) is inside, and the header is echoed
    let sid = ready["id"].as_str().expect("id");
    let (status, headers, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        headers.get("NGSILD-Snapshot").and_then(|v| v.to_str().ok()),
        Some(sid),
        "6.3.22: header echoed"
    );
    let ids: Vec<&str> = list
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["urn:ngsi-ld:Vehicle:s1"], "{list}");

    // the snapshot is FROZEN: mutating the live entity does not leak in
    let patch = json!({"speed": {"type": "Property", "value": 99}}).to_string();
    let (status, _) = send(
        &st,
        "PATCH",
        "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:s1/attrs",
        Some(patch),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, frozen) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:s1",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(frozen["speed"]["value"], 80, "frozen copy: {frozen}");
}

/// 5.16.1.4: a query with no results → snapshotStatus "empty" with an
/// "empty" ExecutionResultDetails entry.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_empty_result_yields_empty_status() {
    let st = state().await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Nothing"}]}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "empty", "{ready}");
    assert_eq!(
        ready["snapshotQueriesDetails"][0]["resultStatus"], "empty",
        "{ready}"
    );
    // 6.3.22 over an empty Snapshot: the frozen copy holds nothing, which is
    // an empty result and not a Tenant that does not exist. The synthetic
    // tenant it is served from was never written to the tenant inventory —
    // a Snapshot's existence is its own document's to assert.
    let sid = ready["id"].as_str().expect("id");
    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Nothing",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list, json!([]), "{list}");
}

/// 5.2.41 gates: at least one of snapshotQueries/snapshotTemporalQueries;
/// snapshotQueries entries must NOT carry temporalQ; priority is 1..=10.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_2_41_create_validation() {
    let st = state().await;
    for bad in [
        json!({"type": "Snapshot"}),
        json!({"type": "Snapshot", "snapshotQueries": [
            {"type": "Query", "entities": [{"type": "V"}],
             "temporalQ": {"timerel": "after", "timeAt": "2020-01-01T00:00:00Z"}}]}),
        json!({"type": "Snapshot", "snapshotPriority": 11,
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
        json!({"type": "NotASnapshot",
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
        // Table 5.2.41-1 types endpoint as a Dereferenceable URI ...
        json!({"type": "Snapshot", "endpoint": "not a uri",
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
        // ... and receiverInfo as KeyValuePair[] (5.2.22: both members Strings)
        json!({"type": "Snapshot", "endpoint": "http://127.0.0.1:9/n",
            "receiverInfo": "not an array",
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
        json!({"type": "Snapshot", "endpoint": "http://127.0.0.1:9/n",
            "receiverInfo": [{"key": "k"}],
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
        // each pair is rendered as a header on the 5.16.6 notification, so
        // 6.3.8's RFC 7230 requirement binds it exactly as it binds a
        // Subscription's receiverInfo
        json!({"type": "Snapshot", "endpoint": "http://127.0.0.1:9/n",
            "receiverInfo": [{"key": "Bad Key", "value": "v"}],
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
        json!({"type": "Snapshot", "endpoint": "http://127.0.0.1:9/n",
            "receiverInfo": [{"key": "X", "value": "a\r\nInjected: 1"}],
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]}),
    ] {
        let (status, body) =
            send(&st, "POST", "/ngsi-ld/v1/snapshots", Some(bad.to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
        assert_eq!(
            body["type"], "https://uri.etsi.org/ngsi-ld/errors/BadRequestData",
            "{body}"
        );
    }
}

/// 5.2.41 + 5.5.14's own reasoning: a lifetime the broker rounds to nothing
/// answers 201 with a Location that is already gone. The EntityMap surface
/// floors the same suggestion at one second; a Snapshot is no different.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_2_41_a_zero_lifetime_does_not_create_a_snapshot_nobody_can_read() {
    let st = state().await;
    let body = json!({"type": "Snapshot", "snapshotLifetime": "PT0S",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]})
    .to_string();
    let (status, headers, b) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(body), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    let loc = headers
        .get("Location")
        .and_then(|l| l.to_str().ok())
        .expect("Location")
        .to_owned();
    let (status, b) = send(&st, "GET", &loc, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the created snapshot must be readable: {b}"
    );
}

/// 5.16.4: PATCH updates lifetime/priority/endpoint; the read-only
/// snapshotQueries member in a fragment is 400; unknown snapshot 404.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_4_update_status() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:u1", 80).await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (_, headers, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    wait_ready(&st, &loc).await;

    let (status, body) = send(
        &st,
        "PATCH",
        &loc,
        Some(json!({"snapshotPriority": 9}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["snapshotPriority"], 9, "{body}");

    let (status, body) = send(
        &st,
        "PATCH",
        &loc,
        Some(json!({"snapshotQueries": []}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "read-only member: {body}");

    let (status, _) = send(
        &st,
        "PATCH",
        "/ngsi-ld/v1/snapshots/urn:ngsi-ld:snapshot:nope",
        Some(json!({"snapshotPriority": 2}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 5.16.2: the clone copies the data; the original's deletion does not
/// touch the clone. Clone bodies must not carry snapshotQueries.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_2_clone_and_5_16_5_delete() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:c1", 80).await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (_, headers, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ready = wait_ready(&st, &loc).await;
    let sid = ready["id"].as_str().expect("id").to_owned();

    // a clone body with queries is 400
    let (status, _) = send(
        &st,
        "POST",
        &format!("{loc}/clone"),
        Some(
            json!({"type": "Snapshot",
                "snapshotQueries": [{"type": "Query", "entities": [{"type": "V"}]}]})
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, cheaders, body) = send_h(
        &st,
        "POST",
        &format!("{loc}/clone"),
        Some(json!({"type": "Snapshot"}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let cloc = cheaders
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let clone_ready = wait_ready(&st, &cloc).await;
    assert_eq!(clone_ready["snapshotStatus"], "success", "{clone_ready}");
    let cid = clone_ready["id"].as_str().expect("id").to_owned();
    assert_ne!(cid, sid);

    // delete the ORIGINAL — the clone still serves its frozen copy
    let (status, _) = send(&st, "DELETE", &loc, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&st, "GET", &loc, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", &cid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    // operations against the deleted original are 404
    let (status, _, _) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 5.16.7 + 6.36.3.2: purge with a q over Snapshot members deletes only the
/// matching snapshots.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_7_purge_by_query() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:p1", 80).await;
    let mk = |prio: i64| {
        json!({"type": "Snapshot", "snapshotPriority": prio,
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
        .to_string()
    };
    let (_, h1, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(2)), &[]).await;
    let low = h1.get("Location").unwrap().to_str().unwrap().to_owned();
    let (_, h2, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(8)), &[]).await;
    let high = h2.get("Location").unwrap().to_str().unwrap().to_owned();
    wait_ready(&st, &low).await;
    wait_ready(&st, &high).await;

    let (status, body) = send(
        &st,
        "DELETE",
        "/ngsi-ld/v1/snapshots?q=snapshotPriority%3C5",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = send(&st, "GET", &low, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "low priority purged");
    let (status, _) = send(&st, "GET", &high, None).await;
    assert_eq!(status, StatusCode::OK, "high priority survives");

    // a purge without a q is 400 (5.16.7.4)
    let (status, _) = send(&st, "DELETE", "/ngsi-ld/v1/snapshots", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// 5.16.6 / 5.3.4: with an endpoint set, a SnapshotNotification arrives
/// after the fill, carrying snapshotId + status.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_6_snapshot_notification() {
    allow_private();
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:n1", 80).await;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(4);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = axum::Router::new().route(
        "/snapnotify",
        axum::routing::post(move |body: axum::body::Bytes| {
            let tx = tx.clone();
            async move {
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let _ = tx.send(v).await;
                StatusCode::OK
            }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let snap = json!({"type": "Snapshot",
        "endpoint": format!("http://{addr}/snapnotify"),
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}],
        "snapshotTemporalQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}],
            "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z",
                          "timeproperty": "createdAt"}}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ready = wait_ready(&st, &loc).await;

    let n = tokio::time::timeout(
        std::time::Duration::from_secs(5 * antares_api::state::slow_factor()),
        rx.recv(),
    )
    .await
    .expect("SnapshotNotification within 5s")
    .expect("one notification");
    assert_eq!(n["type"], "SnapshotNotification", "{n}");
    assert_eq!(n["snapshotId"], ready["id"], "{n}");
    assert_eq!(n["snapshotStatus"], "success", "{n}");
    assert!(n["notifiedAt"].is_string(), "{n}");
    assert!(n["expiresAt"].is_string(), "{n}");
    assert_eq!(
        n["snapshotQueriesDetails"][0]["resultStatus"], "success",
        "{n}"
    );
    // 5.3.4 key naming: temporalSnapshotQueriesDetails, NOT the 5.2.41
    // Snapshot-member key — and no snapshotReady member exists.
    assert_eq!(
        n["temporalSnapshotQueriesDetails"][0]["resultStatus"], "success",
        "{n}"
    );
    assert!(n["snapshotTemporalQueriesDetails"].is_null(), "{n}");
    assert!(n["snapshotReady"].is_null(), "{n}");
}

/// 5.16.1.4 temporal: snapshotTemporalQueries feed the snapshot's Temporal
/// API view (NGSILD-Snapshot on GET /temporal/entities).
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_temporal_queries_fill_the_temporal_view() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:t1", 80).await;

    let snap = json!({"type": "Snapshot",
        "snapshotTemporalQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}],
            "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z",
                          "timeproperty": "createdAt"}}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id");

    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/temporal/entities?type=Vehicle&timerel=after&timeAt=2000-01-01T00:00:00Z&timeproperty=createdAt",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let ids: Vec<&str> = list
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["urn:ngsi-ld:Vehicle:t1"], "{list}");
}

/// 5.16.1.4: snapshot queries follow 5.7.2.4 — the DISTRIBUTED query
/// behaviour. Entities served by a registered Context Source are part of
/// the snapshot alongside local ones.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_federated_fill() {
    allow_private();
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:fedlocal", 70).await;

    // a context source serving one remote Vehicle on the query path
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = axum::Router::new().route(
        "/ngsi-ld/v1/entities",
        axum::routing::get(|| async {
            axum::Json(
                json!([{"id": "urn:ngsi-ld:Vehicle:fedremote", "type": "Vehicle",
                "speed": {"type": "Property", "value": 80}}]),
            )
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    let reg = json!({
        "id": "urn:ngsi-ld:ContextSourceRegistration:snapfed",
        "type": "ContextSourceRegistration",
        "information": [{"entities": [{"type": "Vehicle"}]}],
        "operations": ["queryEntity"],
        "endpoint": format!("http://{addr}"),
    });
    let (status, body) = send(
        &st,
        "POST",
        "/ngsi-ld/v1/csourceRegistrations",
        Some(reg.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}], "q": "speed>50"}]})
    .to_string();
    let (_, h, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id");

    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut ids: Vec<&str> = list
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![
            "urn:ngsi-ld:Vehicle:fedlocal",
            "urn:ngsi-ld:Vehicle:fedremote"
        ],
        "5.7.2.4: the remote entity is part of the snapshot: {list}"
    );
    // the local q still applies: no third entity, no duplicates
    assert_eq!(ids.len(), 2, "{list}");
}

/// 5.16.1.4 temporal, distributed: a temporal Snapshot query follows 5.7.4.4
/// the way an Entity one follows 5.7.2.4, so an evolution served by a
/// registered Context Source belongs in the snapshot too. The fill answers
/// the query through the distributed path and then copies each matched id
/// from the LOCAL temporal store — which a remote evolution is not in, so
/// everything the fan-out brought back was counted and thrown away.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_temporal_federated_fill() {
    allow_private();
    let st = state().await;
    let local = json!({"id": "urn:ngsi-ld:Vehicle:tfedlocal", "type": "Vehicle",
        "speed": [{"type": "Property", "value": 70,
                   "observedAt": "2026-05-01T00:00:00Z"}]})
    .to_string();
    let (status, b) = send(&st, "POST", "/ngsi-ld/v1/temporal/entities", Some(local)).await;
    assert!(status.is_success(), "seed: {status} {b}");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = axum::Router::new().route(
        "/ngsi-ld/v1/temporal/entities",
        axum::routing::get(|| async {
            axum::Json(json!([{
            "id": "urn:ngsi-ld:Vehicle:tfedremote", "type": "Vehicle",
            "speed": [
                {"type": "Property", "value": 80,
                 "observedAt": "2026-05-01T00:00:00Z"},
                {"type": "Property", "value": 85,
                 "observedAt": "2026-05-02T00:00:00Z"}
            ]}]))
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    let reg = json!({
        "id": "urn:ngsi-ld:ContextSourceRegistration:snapfedtemporal",
        "type": "ContextSourceRegistration",
        "information": [{"entities": [{"type": "Vehicle"}]}],
        "operations": ["queryTemporal"],
        "endpoint": format!("http://{addr}"),
    });
    let (status, body) = send(
        &st,
        "POST",
        "/ngsi-ld/v1/csourceRegistrations",
        Some(reg.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let snap = json!({"type": "Snapshot",
        "snapshotTemporalQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}],
            "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z"}}]})
    .to_string();
    let (_, h, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id");

    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/temporal/entities?type=Vehicle&timerel=after&timeAt=2000-01-01T00:00:00Z",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut ids: Vec<&str> = list
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![
            "urn:ngsi-ld:Vehicle:tfedlocal",
            "urn:ngsi-ld:Vehicle:tfedremote"
        ],
        "5.7.4.4: the remote evolution is part of the snapshot: {list}"
    );
    let remote = list
        .as_array()
        .expect("array")
        .iter()
        .find(|d| d["id"] == "urn:ngsi-ld:Vehicle:tfedremote")
        .expect("the remote evolution");
    assert_eq!(
        remote["speed"].as_array().map(Vec::len),
        Some(2),
        "the whole evolution the source served is what was copied: {remote}"
    );
}

/// 5.16.1.4: "If the size of the respective results require pagination,
/// all pages are to be retrieved completely" — the temporal fill must page
/// past the broker's max_limit.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_temporal_fill_pages_past_max_limit() {
    let mut st = state().await;
    st.max_limit = 2;
    for i in 1..=3 {
        create_vehicle(&st, &format!("urn:ngsi-ld:Vehicle:page{i}"), 60 + i).await;
    }
    let snap = json!({"type": "Snapshot",
        "snapshotTemporalQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}],
            "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z",
                          "timeproperty": "createdAt"}}]})
    .to_string();
    let (_, h, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id");

    // the verification itself must page (max_limit is 2)
    let mut ids = std::collections::BTreeSet::new();
    for offset in [0, 2] {
        let (status, _, list) = send_h(
            &st,
            "GET",
            &format!("/ngsi-ld/v1/temporal/entities?type=Vehicle&timerel=after&timeAt=2000-01-01T00:00:00Z&timeproperty=createdAt&limit=2&offset={offset}"),
            None,
            &[("NGSILD-Snapshot", sid)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        for d in list.as_array().expect("array") {
            ids.insert(d["id"].as_str().expect("id").to_owned());
        }
    }
    assert_eq!(
        ids.len(),
        3,
        "all pages retrieved into the snapshot: {ids:?}"
    );
}

/// 5.5.15: under resource pressure (the per-tenant cap) snapshots are
/// evicted lowest-snapshotPriority-first; higher-priority snapshots
/// survive.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_5_15_priority_eviction_over_cap() {
    let mut st = state().await;
    st.snapshot_cap = 2;
    let mk = |prio: i64| {
        json!({"type": "Snapshot", "snapshotPriority": prio,
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
        .to_string()
    };
    let (_, h_hi, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(8)), &[]).await;
    let hi = h_hi.get("Location").unwrap().to_str().unwrap().to_owned();
    let (_, h_lo, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(2)), &[]).await;
    let lo = h_lo.get("Location").unwrap().to_str().unwrap().to_owned();
    let (status, _, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(5)), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // the lowest priority (2) was evicted; 8 and 5 survive
    let (status, _) = send(&st, "GET", &lo, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "priority 2 evicted");
    let (status, _) = send(&st, "GET", &hi, None).await;
    assert_eq!(status, StatusCode::OK, "priority 8 must survive");
}

/// 5.2.41 Table 5.2.41-2: lastUsedAt is initialized at creation time and
/// refreshed when the snapshot is used via NGSILD-Snapshot (5.5.15); plain
/// status retrieval is not "use".
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_2_41_last_used_at() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:l1", 80).await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (_, headers, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ready = wait_ready(&st, &loc).await;
    let first = ready["lastUsedAt"]
        .as_str()
        .expect("lastUsedAt initialized at creation")
        .to_owned();
    let sid = ready["id"].as_str().expect("id").to_owned();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (status, _, _) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, after_use) = send(&st, "GET", &loc, None).await;
    let used = after_use["lastUsedAt"]
        .as_str()
        .expect("lastUsedAt")
        .to_owned();
    assert!(used > first, "use refreshes lastUsedAt: {first} -> {used}");
}

/// 5.16.7.4: the purge q is restricted to members of the Snapshot data
/// type — any other attribute is BadRequestData and nothing is purged.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_7_purge_q_restricted_to_snapshot_members() {
    let st = state().await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (_, h, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    let (status, body) = send(&st, "DELETE", "/ngsi-ld/v1/snapshots?q=speed%3E50", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["type"], "https://uri.etsi.org/ngsi-ld/errors/BadRequestData",
        "{body}"
    );
    let (status, _) = send(&st, "GET", &loc, None).await;
    assert_eq!(status, StatusCode::OK, "nothing purged");
}

/// 6.3.22: notifications resulting from a subscription created under an
/// NGSILD-Snapshot scope carry the NGSILD-Snapshot header — and the
/// internal synthetic tenant never leaks as NGSILD-Tenant.
#[tokio::test(flavor = "multi_thread")]
async fn clause_6_3_22_snapshot_scoped_subscription_notification_header() {
    allow_private();
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:sn1", 80).await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (_, h, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    let ready = wait_ready(&st, &loc).await;
    let sid = ready["id"].as_str().expect("id").to_owned();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<(axum::http::HeaderMap, Value)>(4);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = axum::Router::new().route(
        "/notify",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let tx = tx.clone();
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let _ = tx.send((headers, v)).await;
                    StatusCode::OK
                }
            },
        ),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let sub = json!({"id": "urn:ngsi-ld:Subscription:snap1", "type": "Subscription",
        "entities": [{"type": "Vehicle"}],
        "notification": {"endpoint": {"uri": format!("http://{addr}/notify")}}})
    .to_string();
    let (status, _, body) = send_h(
        &st,
        "POST",
        "/ngsi-ld/v1/subscriptions",
        Some(sub),
        &[("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // a write INSIDE the snapshot triggers the snapshot-scoped subscription
    let patch = json!({"speed": {"type": "Property", "value": 10}}).to_string();
    let (status, _, _) = send_h(
        &st,
        "PATCH",
        "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:sn1/attrs",
        Some(patch),
        &[("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (nh, nb) = tokio::time::timeout(
        std::time::Duration::from_secs(5 * antares_api::state::slow_factor()),
        rx.recv(),
    )
    .await
    .expect("notification within 5s")
    .expect("one notification");
    assert_eq!(
        nh.get("NGSILD-Snapshot").and_then(|v| v.to_str().ok()),
        Some(sid.as_str()),
        "6.3.22: NGSILD-Snapshot on the notification"
    );
    let leaked = nh
        .get("NGSILD-Tenant")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("snap-"));
    assert!(!leaked, "synthetic tenant must not leak into NGSILD-Tenant");
    assert_eq!(nb["data"][0]["id"], "urn:ngsi-ld:Vehicle:sn1", "{nb}");
}

/// 5.5.15: Snapshots are orthogonal to Tenants — a snapshot created on a
/// tenant needs BOTH headers, and is invisible from any other tenant.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_5_15_snapshot_is_tenant_scoped() {
    let st = state().await;
    let tenant = &[("NGSILD-Tenant", "acme")];
    let body = json!({"id": "urn:ngsi-ld:Vehicle:ten1", "type": "Vehicle",
        "speed": {"type": "Property", "value": 80}})
    .to_string();
    let (status, _, b) = send_h(&st, "POST", "/ngsi-ld/v1/entities", Some(body), tenant).await;
    assert_eq!(status, StatusCode::CREATED, "{b}");

    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, h, b) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), tenant).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    let ready = wait_ready_h(&st, &loc, tenant).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id").to_owned();

    // both headers → the snapshot serves the tenant's frozen copy
    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Tenant", "acme"), ("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");

    // the snapshot id is INVISIBLE without its tenant (default tenant here)
    let (status, _, _) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "other tenant must not see it"
    );
    let (status, _, _) = send_h(&st, "GET", &loc, None, &[]).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "status invisible cross-tenant"
    );

    // and not from a second NAMED tenant either: the default Tenant is the
    // one case the response path treats specially (it drops the echo rather
    // than setting it), so a guard that only held there would pass above.
    let other = &[("NGSILD-Tenant", "rival"), ("NGSILD-Snapshot", &sid[..])];
    let seed = json!({"id": "urn:ngsi-ld:Vehicle:ten2", "type": "Vehicle"}).to_string();
    let (status, _, b) = send_h(
        &st,
        "POST",
        "/ngsi-ld/v1/entities",
        Some(seed),
        &[("NGSILD-Tenant", "rival")],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
    let (status, h, _) = send_h(&st, "GET", "/ngsi-ld/v1/entities?type=Vehicle", None, other).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a named tenant sees no more");
    // 6.3.22 keeps the snapshot header on the refusal, and the tenant echoed
    // is the caller's own — never the snapshot's internal one
    assert_eq!(
        h.get("NGSILD-Tenant").and_then(|v| v.to_str().ok()),
        Some("rival"),
        "the synthetic tenant must not reach the caller"
    );
    assert_eq!(
        h.get("NGSILD-Snapshot").and_then(|v| v.to_str().ok()),
        Some(&sid[..])
    );
}

/// 6.3.22: an unknown NGSILD-Snapshot reference is ResourceNotFound.
#[tokio::test(flavor = "multi_thread")]
async fn clause_6_3_22_unknown_snapshot_is_404() {
    let st = state().await;
    let (status, _, body) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", "urn:ngsi-ld:snapshot:missing")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// 6.3.22 gives NGSILD-Snapshot one value, the way 6.3.14 gives
/// NGSILD-Tenant one — and `tenant_from` already refuses a repeated
/// NGSILD-Tenant, because a field that is not list-type cannot have its
/// repeated lines joined (RFC 9110 clause 5.3) and silently taking the
/// first lets a second value decide nothing while looking like it should.
/// The same reasoning holds one header over, and the stakes are higher:
/// the header decides whether a request is answered from a frozen copy or
/// from live data, so a value the broker and an intermediary read
/// differently is a request served against the wrong dataset. A header the
/// broker cannot read at all is the same question with an obvious wrong
/// answer — running unscoped hands back live data to a client that asked
/// for a snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn clause_6_3_22_an_ambiguous_snapshot_header_is_refused() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:amb", 10).await;
    let body = json!({
        "id": "urn:ngsi-ld:snapshot:amb", "type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]
    })
    .to_string();
    let (status, headers, b) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(body), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    let loc = headers
        .get("Location")
        .expect("Location")
        .to_str()
        .expect("ascii")
        .to_owned();
    wait_ready(&st, &loc).await;

    // Two values, one of which is a snapshot that exists: the answer may not
    // be "the first one wins".
    let (status, _, body) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[
            ("NGSILD-Snapshot", "urn:ngsi-ld:snapshot:amb"),
            ("NGSILD-Snapshot", "urn:ngsi-ld:snapshot:other"),
        ],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a repeated NGSILD-Snapshot names no single snapshot: {body}"
    );

    // A value the header parser cannot read is not "no header": answering it
    // unscoped serves live data to a request that asked for a frozen copy.
    let req = Request::builder()
        .method("GET")
        .uri("/ngsi-ld/v1/entities?type=Vehicle")
        .header(
            "NGSILD-Snapshot",
            axum::http::HeaderValue::from_bytes(b"\xff\xfe").expect("opaque header value"),
        )
        .body(Body::empty())
        .expect("request");
    let res = antares_api::router(st.clone())
        .oneshot(req)
        .await
        .expect("response");
    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "an unreadable NGSILD-Snapshot must not fall through to live data"
    );
}

/// How many snap-index reverse-lookup markers point at `sid`. The markers
/// share Kind::Snapshot storage with the snapshot documents themselves.
async fn index_markers(st: &AppState, sid: &str) -> usize {
    let idx = antares_model::TenantId::new_internal("snap-index").expect("tenant");
    st.store
        .list(&idx, antares_sql::store::Kind::Snapshot)
        .await
        .unwrap_or_default()
        .iter()
        .filter(|d| d["snapshot"] == sid)
        .count()
}

async fn make_snapshot(st: &AppState, tenant: &[(&str, &str)], prio: i64) -> String {
    let snap = json!({"type": "Snapshot", "snapshotPriority": prio,
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, h, b) = send_h(st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), tenant).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    h.get("Location").unwrap().to_str().unwrap().to_owned()
}

/// 5.5.15 resource-pressure eviction is about Snapshots — 5.2.41 fixes
/// their type. The reverse-lookup markers share Kind::Snapshot storage but
/// are not Snapshots: counting them doubles the apparent registry size, and
/// since they carry no snapshotPriority (default 5) and no expiresAt they
/// take victim slots, so snapshots still inside the cap get deleted.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_5_15_eviction_counts_snapshots_only() {
    let mut st = state().await;
    st.snapshot_cap = 2;
    // priorities below the markers' default 5 so an unguarded sort puts the
    // snapshots ahead of the markers in the victim order. The markers live
    // under the broker's own snap-index tenant whoever owns the snapshot, and
    // 6.3.14 refuses that tenant to clients, so this drives the default one —
    // a named tenant would have to be created first (5.5.10 answers
    // NonexistentTenant on every non-create operation).
    let t: &[(&str, &str)] = &[];
    let lo = make_snapshot(&st, t, 2).await;
    let mid = make_snapshot(&st, t, 3).await;

    // two snapshots against a cap of two: nothing is over the cap
    for loc in [&lo, &mid] {
        let (status, _, body) = send_h(&st, "GET", loc, None, t).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "5.5.15: only Snapshots count towards the cap: {body}"
        );
    }
    // and the marker itself is not a victim either
    let (_, _, meta) = send_h(&st, "GET", &lo, None, t).await;
    let sid = meta["id"].as_str().expect("id").to_owned();
    assert_eq!(
        index_markers(&st, &sid).await,
        1,
        "the reverse index survives the eviction pass"
    );
}

/// 5.16.7.4: a purge deletes the Snapshots matching the q. The snap-index
/// markers are not Snapshots (5.2.41 type), so a q that only they can
/// satisfy purges nothing.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_7_purge_spares_the_snapshot_index() {
    let st = state().await;
    let loc = make_snapshot(&st, &[], 5).await;
    let ready = wait_ready(&st, &loc).await;
    let sid = ready["id"].as_str().expect("id").to_owned();
    assert_eq!(
        index_markers(&st, &sid).await,
        1,
        "marker written at creation"
    );

    // Every snapshot carries snapshotPriority (defaulted at creation), so only
    // the markers satisfy this q. The purge runs on the owner tenant because
    // 6.3.14 refuses the broker's own snap- namespace to clients; the markers
    // are out of reach of any purge a client can actually issue.
    let (status, _, body) = send_h(
        &st,
        "DELETE",
        "/ngsi-ld/v1/snapshots?q=%21snapshotPriority",
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");
    assert_eq!(
        index_markers(&st, &sid).await,
        1,
        "5.16.7.4: the reverse index is not purgeable as a snapshot"
    );
    let (status, _) = send(&st, "GET", &loc, None).await;
    assert_eq!(status, StatusCode::OK, "nothing purged on the owner tenant");
}

/// 5.5.15: the resource-pressure cap applies to every new snapshot, so a
/// clone (5.16.2) cannot be used to grow the registry past it — the
/// lowest-snapshotPriority snapshot is evicted exactly as on a create.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_5_15_clone_respects_the_cap() {
    let mut st = state().await;
    st.snapshot_cap = 2;
    let mk = |prio: i64| {
        json!({"type": "Snapshot", "snapshotPriority": prio,
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
        .to_string()
    };
    let (_, h_hi, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(8)), &[]).await;
    let hi = h_hi.get("Location").unwrap().to_str().unwrap().to_owned();
    let (_, h_lo, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(mk(2)), &[]).await;
    let lo = h_lo.get("Location").unwrap().to_str().unwrap().to_owned();
    wait_ready(&st, &hi).await;
    wait_ready(&st, &lo).await;

    let (status, ch, body) = send_h(
        &st,
        "POST",
        &format!("{hi}/clone"),
        Some(json!({"type": "Snapshot"}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let cloc = ch.get("Location").unwrap().to_str().unwrap().to_owned();

    let (status, _) = send(&st, "GET", &lo, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "5.5.15: the clone is over the cap, priority 2 is evicted"
    );
    let (status, _) = send(&st, "GET", &hi, None).await;
    assert_eq!(status, StatusCode::OK, "priority 8 must survive");
    let (status, _) = send(&st, "GET", &cloc, None).await;
    assert_eq!(status, StatusCode::OK, "the clone is never its own victim");
}

/// 5.16.2.4 / 5.16.3.4 / 5.16.4.4 / 5.16.5.4 all open with the same SHALL:
/// "If the Snapshot Id is not present or it is not a valid URI, then an error
/// of type BadRequestData shall be raised." It binds before the snapshot is
/// looked up, so a malformed id is 400 and never the 404 of an absent one.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_3_snapshot_id_must_be_a_uri() {
    let st = state().await;
    for bad in [
        "notauri",
        "snapshot",
        ":nostem",
        "urn:",
        "urn:ngsi-ld:snap%20shot",
    ] {
        for (method, suffix, body) in [
            ("GET", "", None),
            ("DELETE", "", None),
            (
                "PATCH",
                "",
                Some(json!({"snapshotPriority": 3}).to_string()),
            ),
            // 5.16.2.3 makes the clone body optional — an empty one still
            // needs its declared length, or the surface answers 411 first
            ("POST", "/clone", Some(String::new())),
        ] {
            let (status, b) = send(
                &st,
                method,
                &format!("/ngsi-ld/v1/snapshots/{bad}{suffix}"),
                body,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{method} {bad}{suffix} -> {b}"
            );
            assert_eq!(
                b["type"], "https://uri.etsi.org/ngsi-ld/errors/BadRequestData",
                "{method} {bad}{suffix} -> {b}"
            );
            // 6.3.2: the problem detail carries no internal member
            for leaked in ["snapshotQueries", "endpoint", "receiverInfo", "tenant"] {
                assert!(b.get(leaked).is_none(), "{leaked} leaked into {b}");
            }
        }
    }
}

/// 5.16.1.4: the fill copies query results "into an isolated copy", and
/// 5.2.41's `snapshotStatus` / ExecutionResultDetails are what a client has
/// to decide whether that copy holds anything. A write the store refuses is
/// therefore not a detail the fill may keep to itself: a snapshot that
/// reports `success` while holding nothing sends every later read to a
/// frozen copy that is empty for a reason nobody recorded.
///
/// The one entity the query matches is refused by the store. Both halves are
/// asserted, because the count the fill keeps drives them separately: the
/// per-query detail must say `failure`, and the synthetic tenant must still
/// be materialized — 6.3.22 scoped reads answer an empty snapshot with an
/// empty list, and NonexistentTenant only when a tenant genuinely never
/// existed.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_a_refused_copy_is_not_reported_as_a_filled_snapshot() {
    use antares_store::Kind;
    use std::sync::Arc;

    let mut st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:refused", 80).await;
    // wrapped AFTER the seed: the entity has to exist for the query to match
    // it, and it is the copy INTO the snapshot that is refused
    st.store = Arc::new(common::Double::refusing_create(
        st.store.clone(),
        Kind::Entity,
        "urn:ngsi-ld:Vehicle:refused",
    ));

    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header")
        .to_owned();
    let ready = wait_ready(&st, &loc).await;

    assert_eq!(
        ready["snapshotQueriesDetails"][0]["resultStatus"], "failure",
        "a copy the store refused is not a successful query: {ready}"
    );
    assert_ne!(
        ready["snapshotStatus"], "success",
        "the snapshot holds nothing it was asked to hold: {ready}"
    );

    let sid = ready["id"].as_str().expect("id");
    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an empty snapshot reads as empty, not as a missing tenant: {list}"
    );
    assert_eq!(list.as_array().map(Vec::len), Some(0), "{list}");
}

/// 5.16.1.4 runs a Snapshot's Entity queries and its temporal queries into
/// the same isolated copy, and copying an Entity there fires the 5.6.11
/// auto-record hook — which writes a Temporal Evolution holding one instance,
/// the instant of the copy. The temporal query's own copy is the source's
/// whole history (5.7.3), so it is the one the snapshot has to keep: a
/// snapshot that answers a temporal read with the instant it was taken is
/// not a snapshot of an evolution, and it reports the query a success.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_1_the_temporal_copy_outlives_the_auto_recorded_stub() {
    let st = state().await;
    create_vehicle(&st, "urn:ngsi-ld:Vehicle:hist", 80).await;
    // a second instance, so the source history is longer than any stub the
    // Entity copy can leave behind
    let patch = json!({"speed": {"type": "Property", "value": 30}}).to_string();
    let (status, b) = send(
        &st,
        "PATCH",
        "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:hist/attrs",
        Some(patch),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{b}");

    let tq = json!({"type": "Query", "entities": [{"type": "Vehicle"}],
        "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z",
                      "timeproperty": "createdAt"}});
    // both kinds, Entity queries first — the order `fill` runs them in
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}],
        "snapshotTemporalQueries": [tq]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header")
        .to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id");

    let (status, _, evo) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/temporal/entities/urn:ngsi-ld:Vehicle:hist\
         ?timerel=after&timeAt=2000-01-01T00:00:00Z&timeproperty=createdAt",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{evo}");
    let instances = evo["speed"].as_array().map(Vec::len).unwrap_or(0);
    assert_eq!(
        instances, 2,
        "the snapshot holds the copied history, not the instant of the copy: {evo}"
    );
}

/// 5.16.6 sends the SnapshotNotification with each `receiverInfo` pair as a
/// header (6.3.8) — an Authorization header the usual one. A read of the
/// Snapshot answers those values masked, as a Subscription read does, and so
/// does the 200 body of an update.
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_receiver_info_is_masked_on_read() {
    let st = state().await;
    let snap = json!({"type": "Snapshot", "endpoint": "http://user:pw@127.0.0.1:9/n",
        "receiverInfo": [{"key": "Authorization", "value": "Bearer s3cret"}],
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, headers, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let (status, body) = send(&st, "GET", &loc, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.to_string().contains("s3cret"),
        "credential served: {body}"
    );
    assert!(
        !body.to_string().contains("pw@"),
        "endpoint userinfo served: {body}"
    );
    assert_eq!(body["receiverInfo"][0]["key"], "Authorization", "{body}");
    // the read written back keeps the stored credential
    let back = json!({"receiverInfo": body["receiverInfo"], "endpoint": body["endpoint"],
        "snapshotPriority": 7})
    .to_string();
    let (status, body) = send(&st, "PATCH", &loc, Some(back)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.to_string().contains("s3cret"),
        "credential served: {body}"
    );
    let id = loc.rsplit('/').next().unwrap();
    let stored = st
        .store
        .get(
            &antares_model::TenantId::default(),
            antares_store::Kind::Snapshot,
            id,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored["receiverInfo"][0]["value"], "Bearer s3cret",
        "{stored}"
    );
    assert_eq!(
        stored["endpoint"], "http://user:pw@127.0.0.1:9/n",
        "{stored}"
    );
}

/// The credential stays with its endpoint: an update that names another
/// endpoint and no `receiverInfo` must not leave the stored credential to be
/// sent there with the next 5.16.6 notification, and a masked value cannot
/// travel to the new endpoint either.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_endpoint_moved_by_update_does_not_take_the_credential() {
    let st = state().await;
    let snap = json!({"type": "Snapshot", "endpoint": "http://127.0.0.1:9/n",
        "receiverInfo": [{"key": "Authorization", "value": "Bearer s3cret"}],
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, headers, _) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let loc = headers
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let (status, body) = send(
        &st,
        "PATCH",
        &loc,
        Some(
            json!({"endpoint": "http://127.0.0.1:8/x",
            "receiverInfo": [{"key": "Authorization", "value": "***"}]})
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a masked value moved: {body}"
    );
    let (status, body) = send(
        &st,
        "PATCH",
        &loc,
        Some(json!({"endpoint": "http://127.0.0.1:8/x"}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = loc.rsplit('/').next().unwrap();
    let stored = st
        .store
        .get(
            &antares_model::TenantId::default(),
            antares_store::Kind::Snapshot,
            id,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        !stored.to_string().contains("s3cret"),
        "the stored credential follows the new endpoint: {stored}"
    );
}

/// 6.3.5: a POST in application/ld+json takes its @context from the body, and
/// the Snapshot's queries are written in that body's terms. The fill runs
/// after the request is answered, so it has to read them in that @context:
/// read in the core one, `Car` names default-context/Car, matches nothing and
/// the snapshot ends "empty".
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_queries_expand_with_the_body_context() {
    let st = state().await;
    let ctx = json!({"Car": "https://example.org/ns/Car"});
    let post = |path: &str, body: Value| {
        let b = body.to_string();
        Request::builder()
            .method("POST")
            .uri(path)
            .header("Content-Type", "application/ld+json")
            .header("Content-Length", b.len())
            .body(Body::from(b))
            .unwrap()
    };
    let e = json!({"@context": ctx, "id": "urn:ngsi-ld:Car:1", "type": "Car",
        "speed": {"type": "Property", "value": 1}});
    let r = antares_api::router(st.clone())
        .oneshot(post("/ngsi-ld/v1/entities", e))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let s = json!({"@context": ctx, "type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Car"}]}]});
    let r = antares_api::router(st.clone())
        .oneshot(post("/ngsi-ld/v1/snapshots", s))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let loc = r.headers()["Location"].to_str().unwrap().to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    assert!(
        !ready.to_string().contains("__context"),
        "the recorded @context is the broker's own: {ready}"
    );
}

/// 5.16.7.4: a purge q may not name `receiverInfo` or `endpoint`. Both hold
/// the credentials the 5.16.6 notification is sent with, which every read
/// answers masked; a purge that matched on them answered 204 either way and
/// told the caller, by which snapshots disappeared, whether a regex guess of
/// a stored token was right.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_7_purge_q_cannot_probe_the_credentials() {
    let st = state().await;
    let snap = json!({"type": "Snapshot",
        "endpoint": "http://probe:guess@localhost:1/snapnotify",
        "receiverInfo": [{"key": "Authorization", "value": "Bearer s3cr3t"}],
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, h, body) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = h.get("Location").unwrap().to_str().unwrap().to_owned();
    wait_ready(&st, &loc).await;
    for q in [
        "receiverInfo~=%22%5EBearer%20s%22",
        "receiverInfo%5Bvalue%5D~=%22%5EBearer%20s%22",
        "receiverInfo%5Bkey%5D==%22Authorization%22",
        "receiverInfo",
        "endpoint~=%22probe:g%22",
        "id==%22urn:x:y%22%7CreceiverInfo~=%22.%22",
    ] {
        let (status, body) =
            send(&st, "DELETE", &format!("/ngsi-ld/v1/snapshots?q={q}"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "q={q}: {body}");
        assert_eq!(
            body["type"], "https://uri.etsi.org/ngsi-ld/errors/BadRequestData",
            "{body}"
        );
        assert!(!body.to_string().contains("s3cr3t"), "{body}");
        let (status, _) = send(&st, "GET", &loc, None).await;
        assert_eq!(status, StatusCode::OK, "q={q} purged the snapshot");
    }
}

/// S2-05: the temporal half of the same. A Snapshot posted with an inline
/// body @context, which has no Link form, fills its temporal queries in that
/// @context: read in the core one, `Car` and `rpm` name default-context terms,
/// the query matches nothing and the snapshot ends "empty".
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_temporal_queries_expand_with_the_inline_body_context() {
    let st = state().await;
    let ctx = json!({"Car": "https://example.org/ns/Car", "rpm": "https://example.org/ns/rpm"});
    let e = json!({"@context": ctx, "id": "urn:ngsi-ld:Car:t1", "type": "Car",
        "rpm": {"type": "Property", "value": 3000}})
    .to_string();
    let post_ld = |path: &'static str, b: String| {
        let st = st.clone();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri(path)
                .header("Content-Type", "application/ld+json")
                .header("Content-Length", b.len())
                .body(Body::from(b))
                .unwrap();
            antares_api::router(st).oneshot(req).await.unwrap()
        }
    };
    let r = post_ld("/ngsi-ld/v1/entities", e).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let snap = json!({"@context": ctx, "type": "Snapshot",
        "snapshotTemporalQueries": [{"type": "Query", "entities": [{"type": "Car"}],
            "attrs": ["rpm"],
            "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z",
                          "timeproperty": "createdAt"}}]})
    .to_string();
    let r = post_ld("/ngsi-ld/v1/snapshots", snap).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let loc = r.headers()["Location"].to_str().unwrap().to_owned();
    let ready = wait_ready(&st, &loc).await;
    assert_eq!(ready["snapshotStatus"], "success", "{ready}");
    let sid = ready["id"].as_str().expect("id");
    let (status, _, list) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/temporal/entities?type=https://example.org/ns/Car&timerel=after&timeAt=2000-01-01T00:00:00Z&timeproperty=createdAt",
        None,
        &[("NGSILD-Snapshot", sid)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let car = list
        .as_array()
        .and_then(|a| a.iter().find(|d| d["id"] == "urn:ngsi-ld:Car:t1"))
        .unwrap_or_else(|| panic!("the Car's evolution is in the snapshot: {list}"));
    assert!(
        car["https://example.org/ns/rpm"]
            .to_string()
            .contains("3000"),
        "the term's data was copied: {car}"
    );
}

/// A Snapshot registry that cannot be listed is an error, never an empty
/// one: the create that would check the per-tenant cap against it is
/// refused and leaves no snapshot behind, and a purge answers the error
/// instead of a 204 for a purge that never ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_listing_that_fails_is_not_read_as_empty() {
    use std::sync::Arc;

    let mut st = state().await;
    let base = st.store.clone();
    st.store = Arc::new(common::Double::flaky_list(base.clone(), 1));
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, _, body) = send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert!(!status.is_success(), "{status}: {body}");
    let left = base
        .list(&Default::default(), antares_store::Kind::Snapshot)
        .await
        .expect("list");
    assert!(left.is_empty(), "the refused snapshot stayed: {left:?}");

    st.store = Arc::new(common::Double::flaky_list(base, 1));
    let (status, _, body) = send_h(
        &st,
        "DELETE",
        "/ngsi-ld/v1/snapshots?q=snapshotPriority==5",
        None,
        &[],
    )
    .await;
    assert!(!status.is_success(), "{status}: {body}");
}

/// 5.16.3 / 6.3.22: a snapshot the store cannot read right now is an error,
/// not one that does not exist: a 404 would tell the client to create it again.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_3_an_unreadable_snapshot_is_not_reported_missing() {
    use antares_store::Kind;
    use std::sync::Arc;

    let mut st = state().await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header")
        .to_owned();
    let ready = wait_ready(&st, &loc).await;
    let sid = ready["id"].as_str().expect("id").to_owned();
    st.store = Arc::new(common::Double::refusing_doc(
        st.store.clone(),
        Kind::Snapshot,
        &sid,
    ));
    let (status, _, body) = send_h(&st, "GET", &loc, None, &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_ne!(
        body["type"],
        "https://uri.etsi.org/ngsi-ld/errors/ResourceNotFound"
    );
    let (status, _, body) = send_h(
        &st,
        "GET",
        "/ngsi-ld/v1/entities?type=Vehicle",
        None,
        &[("NGSILD-Snapshot", &sid)],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

/// 5.16.7.4: a purge q may name the Snapshot's timestamps, and one that
/// names them deletes the snapshots it matches, no more.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_7_purge_by_creation_time() {
    let st = state().await;
    let snap = json!({"type": "Snapshot",
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header")
        .to_owned();
    wait_ready(&st, &loc).await;
    let (status, body) = send(
        &st,
        "DELETE",
        "/ngsi-ld/v1/snapshots?q=createdAt%3C2000-01-01T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _) = send(&st, "GET", &loc, None).await;
    assert_eq!(status, StatusCode::OK, "a snapshot made later is kept");
    let (status, body) = send(
        &st,
        "DELETE",
        "/ngsi-ld/v1/snapshots?q=createdAt%3C2999-01-01T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = send(&st, "GET", &loc, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a snapshot made earlier is purged"
    );
}

/// 5.16.4.4: an update merges onto the snapshot as stored when it writes,
/// so an update of another member that landed after its read is kept.
#[tokio::test(flavor = "multi_thread")]
async fn clause_5_16_4_two_updates_keep_each_others_members() {
    use antares_store::Kind;
    use std::sync::Arc;

    let mut st = state().await;
    let snap = json!({"type": "Snapshot", "snapshotPriority": 2,
        "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]})
    .to_string();
    let (status, headers, body) =
        send_h(&st, "POST", "/ngsi-ld/v1/snapshots", Some(snap), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let loc = headers
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header")
        .to_owned();
    wait_ready(&st, &loc).await;
    let sid = loc.rsplit('/').next().expect("id").to_owned();
    let tenant = antares_model::TenantId::default();
    // the other update: priority 9, landing right after this one's read
    let mut other = st
        .store
        .get(&tenant, Kind::Snapshot, &sid)
        .await
        .expect("read")
        .expect("stored");
    other["snapshotPriority"] = json!(9);
    st.store = Arc::new(common::Double::racing_write_of(
        st.store.clone(),
        Kind::Snapshot,
        other,
    ));
    let (status, body) = send(
        &st,
        "PATCH",
        &loc,
        Some(json!({"snapshotLifetime": "PT2H"}).to_string()),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, _, now) = send_h(&st, "GET", &loc, None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        now["snapshotPriority"],
        json!(9),
        "the other update was lost: {now}"
    );
    assert_eq!(now["snapshotLifetime"], json!("PT2H"), "{now}");
}
