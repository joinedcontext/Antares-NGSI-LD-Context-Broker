// SPDX-License-Identifier: EUPL-1.2
//! 4.5.23.1: "When retrieving Linked Entities, it is necessary to limit
//! retrieval to avoid cascades of an excessive length, duplicates or loops."
//! `joinLevel` limits the depth of the cascade; the broker's own lookup
//! ceiling limits its width. A query answers a whole page, so the ceiling has
//! to be spent across the page — minting a fresh allowance for every Entity
//! in the answer multiplies it by the page size, and the request the ceiling
//! exists to bound is exactly a page of densely linked Entities.

use antares_api::AppState;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

/// Targets per root. Two roots at this width demand more lookups than one
/// request's ceiling (1000) allows, and fewer than one root's own would.
const WIDTH: usize = 600;

async fn send(st: &AppState, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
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

async fn create(st: &AppState, doc: Value) {
    let body = doc.to_string();
    let (status, _, b) = send(
        st,
        Request::builder()
            .method("POST")
            .uri("/ngsi-ld/v1/entities")
            .header("Content-Type", "application/json")
            .header("Content-Length", body.len())
            .body(Body::from(body))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
}

fn warned(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get_all("NGSILD-Warning")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("linked entity retrieval was truncated"))
}

/// Two Linking Entities on one page, each naming `WIDTH` Linked Entities:
/// together they ask for more lookups than the request may buy, so the answer
/// is truncated and says so (6.3.17). With an allowance per Entity instead,
/// neither root reaches its own ceiling and the request quietly performs
/// twice the work the ceiling names.
#[tokio::test(flavor = "multi_thread")]
async fn the_lookup_ceiling_bounds_the_request_not_each_entity_on_the_page() {
    let st = AppState::new("antares-join-budget".into());
    for i in 0..WIDTH {
        create(
            &st,
            json!({"id": format!("urn:ngsi-ld:T:{i}"), "type": "T"}),
        )
        .await;
    }
    for root in ["a", "b"] {
        let mut doc = serde_json::Map::new();
        doc.insert("id".into(), json!(format!("urn:ngsi-ld:Root:{root}")));
        doc.insert("type".into(), json!("Root"));
        for i in 0..WIDTH {
            doc.insert(
                format!("r{i}"),
                json!({"type": "Relationship", "object": format!("urn:ngsi-ld:T:{i}")}),
            );
        }
        create(&st, Value::Object(doc)).await;
    }

    // one root alone stays inside the allowance: no truncation
    let (status, headers, body) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/ngsi-ld/v1/entities/urn:ngsi-ld:Root:a?join=inline&joinLevel=1")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !warned(&headers),
        "one Entity fits the allowance: {headers:?}"
    );

    // the page of both does not
    let (status, headers, body) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/ngsi-ld/v1/entities?type=Root&join=inline&joinLevel=1")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().map(Vec::len), Some(2), "{body}");
    assert!(
        warned(&headers),
        "a page that asks for more lookups than the request may buy must say the \
         retrieval was truncated: {headers:?}"
    );
}
/// The POST twin of the same rule. `POST /entityOperations/query` answers a
/// page exactly as `GET /entities` does, so it spends the same one
/// allowance across it. 6.3.17 scopes the truncation warning to the GET
/// resource, so what the answer carries is counted instead: with two roots
/// naming DISJOINT target sets, an allowance per request cannot return more
/// linked Entities than the ceiling, and an allowance per Entity returns all
/// of them.
#[tokio::test(flavor = "multi_thread")]
async fn the_post_query_spends_one_allowance_across_its_page() {
    const CEILING: usize = 1000; // entities::MAX_JOIN_LOOKUPS
    let st = AppState::new("antares-join-budget-post".into());

    // Two disjoint target sets, created in one batch each: together they ask
    // for more lookups than the ceiling, and neither alone reaches it.
    for tag in ["A", "B"] {
        let items: Vec<Value> = (0..WIDTH)
            .map(|i| json!({"id": format!("urn:ngsi-ld:{tag}:{i}"), "type": "T"}))
            .collect();
        let body = Value::Array(items).to_string();
        let (status, _, b) = send(
            &st,
            Request::builder()
                .method("POST")
                .uri("/ngsi-ld/v1/entityOperations/create")
                .header("Content-Type", "application/json")
                .header("Content-Length", body.len())
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert!(status.is_success(), "batch create {tag}: {status} {b}");
    }
    for (root, tag) in [("a", "A"), ("b", "B")] {
        let mut doc = serde_json::Map::new();
        doc.insert("id".into(), json!(format!("urn:ngsi-ld:PostRoot:{root}")));
        doc.insert("type".into(), json!("PostRoot"));
        for i in 0..WIDTH {
            doc.insert(
                format!("r{i}"),
                json!({"type": "Relationship", "object": format!("urn:ngsi-ld:{tag}:{i}")}),
            );
        }
        create(&st, Value::Object(doc)).await;
    }

    let body = json!({
        "type": "Query",
        "entities": [{"type": "PostRoot"}],
        "join": "flat",
        "joinLevel": 1,
    })
    .to_string();
    let (status, _, out) = send(
        &st,
        Request::builder()
            .method("POST")
            .uri("/ngsi-ld/v1/entityOperations/query")
            .header("Content-Type", "application/json")
            .header("Content-Length", body.len())
            .body(Body::from(body))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let returned = out.as_array().map(Vec::len).unwrap_or(0);
    // the two roots plus the Linked Entities the request was allowed to buy
    assert!(
        returned <= CEILING + 2,
        "one request returned {returned} Entities; the ceiling is {CEILING}          lookups plus the 2 roots"
    );
    assert!(
        returned < 2 * WIDTH + 2,
        "the page returned every target of both roots ({returned}) — the          allowance was minted per Entity, not per request"
    );
    assert!(returned > 2, "the join returned nothing at all: {returned}");
}

/// R links A and B; A links B; B links C; C links D. Met first through A,
/// B sits at depth 2; through R it sits at depth 1, its shallowest.
async fn diamond(st: &AppState) {
    let rel = |id: &str| json!({"type": "Relationship", "object": format!("urn:ngsi-ld:N:{id}")});
    create(st, json!({"id": "urn:ngsi-ld:N:d", "type": "N"})).await;
    create(
        st,
        json!({"id": "urn:ngsi-ld:N:c", "type": "N", "next": rel("d")}),
    )
    .await;
    create(
        st,
        json!({"id": "urn:ngsi-ld:N:b", "type": "N", "next": rel("c")}),
    )
    .await;
    create(
        st,
        json!({"id": "urn:ngsi-ld:N:a", "type": "N", "next": rel("b")}),
    )
    .await;
    create(
        st,
        json!({"id": "urn:ngsi-ld:N:r", "type": "N", "first": rel("a"), "second": rel("b")}),
    )
    .await;
}

async fn get(st: &AppState, uri: &str) -> Value {
    let (status, _, body) = send(st, Request::get(uri).body(Body::empty()).expect("request")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// TS 104 175 7.7.4: "whenever a Linked Entity has already been previously
/// encountered during graph traversal at a shallower depth, its Linked
/// Entities shall not undergo further expansion for a second time" — so an
/// Entity is expanded where it is shallowest. A depth-first walk meets B under
/// A first (depth 2), spends its expansion there, and leaves the depth-1 B
/// under R unexpanded, so D (depth 3 through R → B → C) never arrives.
#[tokio::test(flavor = "multi_thread")]
async fn join_expands_an_entity_at_its_shallowest_depth() {
    let st = AppState::new("antares-join-shallowest".into());
    diamond(&st).await;

    let inline = get(
        &st,
        "/ngsi-ld/v1/entities/urn:ngsi-ld:N:r?join=inline&joinLevel=3",
    )
    .await;
    let b = &inline["second"]["entity"];
    assert_eq!(b["id"], "urn:ngsi-ld:N:b", "{inline}");
    assert_eq!(
        b["next"]["entity"]["next"]["entity"]["id"], "urn:ngsi-ld:N:d",
        "B at depth 1 carries C and C's D: {inline}"
    );
    // Under A, B is depth 2 and was met at depth 1, so it stays a plain
    // reference (TS 104 175 10.4.2: "unless a URI has been previously
    // encountered").
    let b_under_a = &inline["first"]["entity"]["next"];
    assert_eq!(b_under_a["object"], "urn:ngsi-ld:N:b", "{inline}");
    assert!(b_under_a.get("entity").is_none(), "{inline}");

    let flat = get(
        &st,
        "/ngsi-ld/v1/entities/urn:ngsi-ld:N:r?join=flat&joinLevel=3",
    )
    .await;
    let mut ids: Vec<&str> = flat
        .as_array()
        .expect("a flattened graph is an array")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "urn:ngsi-ld:N:a",
            "urn:ngsi-ld:N:b",
            "urn:ngsi-ld:N:c",
            "urn:ngsi-ld:N:d",
            "urn:ngsi-ld:N:r"
        ],
        "{flat}"
    );
}

/// 4.5.23.2 simplified: the inline join replaces a Relationship's object URI
/// by the Linked Entity. A Property whose value happens to be a URI string
/// links nothing — in keyValues the two look alike, so the walk reads the
/// attribute type off the Entity, not off the simplified string — and a
/// multi-instance Relationship (the `dataset` map) joins per instance. The
/// same holds one level down, inside a joined Entity, and on a query page.
#[tokio::test(flavor = "multi_thread")]
async fn keyvalues_inline_join_follows_relationships_only() {
    let st = AppState::new("kv-join".into());
    for id in ["urn:ngsi-ld:T:1", "urn:ngsi-ld:T:2", "urn:ngsi-ld:T:3"] {
        create(&st, json!({"id": id, "type": "T"})).await;
    }
    create(
        &st,
        json!({"id": "urn:ngsi-ld:M:1", "type": "M",
               "note": {"type": "Property", "value": "urn:ngsi-ld:T:3"},
               "next": {"type": "Relationship", "object": "urn:ngsi-ld:T:3"},
               "again": {"type": "Relationship", "object": "urn:ngsi-ld:T:1"}}),
    )
    .await;
    create(
        &st,
        json!({"id": "urn:ngsi-ld:R:1", "type": "R",
               "note": {"type": "Property", "value": "urn:ngsi-ld:T:1"},
               "notes": {"type": "ListProperty", "valueList": ["urn:ngsi-ld:T:1"]},
               "rel": {"type": "Relationship", "object": "urn:ngsi-ld:M:1"},
               "many": [{"type": "Relationship", "object": "urn:ngsi-ld:T:1"},
                        {"type": "Relationship", "object": "urn:ngsi-ld:T:2",
                         "datasetId": "urn:ngsi-ld:Dataset:b"}]}),
    )
    .await;
    let get = |uri: &str| {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    };
    let (status, _, one) = send(
        &st,
        get("/ngsi-ld/v1/entities/urn:ngsi-ld:R:1?format=keyValues&join=inline&joinLevel=2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    let (status, _, page) = send(
        &st,
        get("/ngsi-ld/v1/entities?type=R&format=keyValues&join=inline&joinLevel=2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    for v in [&one, &page[0]] {
        assert_eq!(
            v["note"], "urn:ngsi-ld:T:1",
            "a Property value is not a Linked Entity: {v}"
        );
        assert_eq!(
            v["notes"],
            json!(["urn:ngsi-ld:T:1"]),
            "nor a ListProperty's: {v}"
        );
        assert_eq!(
            v["rel"]["id"], "urn:ngsi-ld:M:1",
            "the Relationship joins: {v}"
        );
        assert_eq!(
            v["rel"]["note"], "urn:ngsi-ld:T:3",
            "one level down too: {v}"
        );
        assert_eq!(v["rel"]["next"]["id"], "urn:ngsi-ld:T:3", "{v}");
        assert_eq!(
            v["rel"]["again"], "urn:ngsi-ld:T:1",
            "met at depth 1, so a plain URI here (10.4.2): {v}"
        );
        for (ds, id) in [
            ("@none", "urn:ngsi-ld:T:1"),
            ("urn:ngsi-ld:Dataset:b", "urn:ngsi-ld:T:2"),
        ] {
            assert_eq!(
                v["many"]["dataset"][ds]["id"], id,
                "each instance of a multi-instance Relationship joins: {v}"
            );
        }
    }
}

/// 4.5.23 with `omit=id`: the rendered Entity carries no id, yet the inline
/// join still reads the Relationships of the Entity it was rendered from,
/// so a keyValues Relationship is joined and a URI-valued Property is not.
#[tokio::test]
async fn keyvalues_inline_join_reads_relationships_when_the_id_is_omitted() {
    let st = AppState::new("kv-join-omit".into());
    create(&st, json!({"id": "urn:ngsi-ld:T:1", "type": "T"})).await;
    create(
        &st,
        json!({"id": "urn:ngsi-ld:R:1", "type": "R",
               "note": {"type": "Property", "value": "urn:ngsi-ld:T:1"},
               "rel": {"type": "Relationship", "object": "urn:ngsi-ld:T:1"}}),
    )
    .await;
    let get = |uri: &str| {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    };
    let (status, _, one) = send(
        &st,
        get("/ngsi-ld/v1/entities/urn:ngsi-ld:R:1?format=keyValues&join=inline&omit=id"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    let (status, _, page) = send(
        &st,
        get("/ngsi-ld/v1/entities?type=R&format=keyValues&join=inline&omit=id"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    for v in [&one, &page[0]] {
        assert!(v.get("id").is_none(), "omit=id drops the id: {v}");
        assert_eq!(
            v["note"], "urn:ngsi-ld:T:1",
            "a Property stays a value: {v}"
        );
        assert_eq!(
            v["rel"]["id"], "urn:ngsi-ld:T:1",
            "the Relationship joins: {v}"
        );
    }
}
