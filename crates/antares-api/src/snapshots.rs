// SPDX-License-Identifier: EUPL-1.2
//! 5.16 Snapshots (optional API group; resources 6.36 /snapshots,
//! 6.37 /snapshots/{id}, 6.38 /snapshots/{id}/clone; scoping 6.3.22).
//!
//! A Snapshot freezes the results of a set of queries (5.2.41) into an
//! isolated copy on which Core + Temporal API operations run implicitly
//! local (5.5.15). Implementation shape: each snapshot owns a synthetic
//! internal tenant ("snap-…"); the 6.3.22 NGSILD-Snapshot header is resolved
//! by a middleware that rewrites the request's tenant, so every existing
//! Core/Temporal handler serves snapshot content unchanged — and, because
//! no registrations exist under the synthetic tenant, all operations are
//! naturally local.
//!
//! Snapshot metadata lives in the store (Kind::Snapshot, ADR-0012) —
//! persistent modes serve snapshots across restarts; 5.5.15 still allows
//! dropping them under resource pressure (evict_over_cap).
//! Fills follow the 5.7.2.4 distributed path and page past max_limit, up to
//! the 5.5.6 result ceiling (fill_cap) and only for as long as the snapshot
//! exists — a fill whose snapshot was deleted or evicted frees its copy
//! (fill_cancelled), which nothing else could reach.
//! Resource pressure evicts lowest-priority snapshots (evict_over_cap).

use crate::negotiate::{
    check_params, created, no_content, parse_accept, parse_body, respond, single_header,
    tenant_from, ApiError, ApiResult, BodyKind, CleanParams,
};
use crate::state::{now_iso, AppState};
use antares_model::{NgsiError, TenantId, API_ROOT};
use antares_store::CurrentStateDriverExt;
use antares_store::Kind;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const DEFAULT_LIFETIME_SECS: i64 = 86_400; // 1 day
const MAX_LIFETIME_SECS: i64 = 604_800; // 7 days — the "configured limit"

fn bad(m: String) -> NgsiError {
    NgsiError::BadRequestData(m)
}

/// 5.5.6: an unexpected failure while filling a snapshot surfaces as
/// InternalError. Its detail reaches the client twice — in
/// snapshotQueriesDetails.problemDetails (5.2.41) and in the 5.3.4
/// SnapshotNotification body — so the internal error text stays in the
/// server log and the client-visible detail is generic.
fn opaque(what: &str, e: &dyn std::fmt::Debug) -> NgsiError {
    tracing::error!("snapshot {what} failed: {e:?}");
    NgsiError::InternalError(format!("{what} failed"))
}

/// 5.2.41: expiresAt from the suggested snapshotLifetime, bounded by the
/// system limit (5.16.1.4 "applying the configured limit").
fn expires_at(meta: &Map<String, Value>) -> Result<String, NgsiError> {
    let secs = match meta.get("snapshotLifetime").and_then(Value::as_str) {
        Some(d) => crate::entity_map::iso8601_secs(d)
            .ok_or_else(|| {
                bad(format!(
                    "snapshotLifetime is not an ISO 8601 duration: {d:?}"
                ))
            })?
            // A zero or negative suggestion would answer 201 with a Location
            // that is already expired, so the broker floor applies as well as
            // the ceiling — the same reasoning the EntityMap lifetime carries.
            .clamp(1, MAX_LIFETIME_SECS),
        None => DEFAULT_LIFETIME_SECS,
    };
    // `secs` is clamped to MAX_LIFETIME_SECS above, far inside chrono's range.
    let now = chrono::Utc::now();
    Ok(now
        .checked_add_signed(chrono::Duration::seconds(secs))
        .unwrap_or(now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn expired(meta: &Value) -> bool {
    meta.get("expiresAt")
        .and_then(Value::as_str)
        .and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok())
        .is_some_and(|e| e < chrono::Utc::now())
}

/// The internal tenant holding the synth-tenant -> (owner, snapshot id)
/// index docs (durable reverse lookup for 6.3.22 notification stamping).
fn snap_index_tenant() -> Option<TenantId> {
    TenantId::new_internal("snap-index").ok()
}

/// 5.2.41: a Snapshot's type is fixed to "Snapshot". The reverse-index
/// marker docs share Kind::Snapshot storage but are not Snapshots, so every
/// place that reads a document as one filters on this — a listing that does
/// not would count and select the markers as snapshots.
fn is_snapshot(meta: &Value) -> bool {
    meta.get("type").and_then(Value::as_str) == Some("Snapshot")
}

/// Registry access with lazy expiry: an expired snapshot is gone to every
/// caller. Reading is a read — the meta row, its reverse-index entry and
/// the synthetic tenant's data are freed by `sweep_expired_snapshots` on
/// the sweep tick, not by the request that found the expiry. Snapshot docs
/// live in the store (Kind::Snapshot) so restarts keep them on persistent
/// store modes.
/// A store that cannot answer is an error, never "no such snapshot": read as
/// absent, one failed read mid-fill purged the copy as if the snapshot had
/// been deleted, and a read answered 404 for a snapshot that exists.
pub(crate) async fn snap_get(
    st: &AppState,
    tenant: &TenantId,
    id: &str,
) -> Result<Option<Value>, NgsiError> {
    Ok(st
        .store
        .get(tenant, Kind::Snapshot, id)
        .await?
        .filter(|meta| is_snapshot(meta) && !expired(meta)))
}

/// 5.16.1.4: "If the NGSI-LD endpoint already knows about this Snapshot …
/// an error of type AlreadyExists shall be raised." The store's create is
/// the atomic check-and-insert, so two concurrent creates of the same id
/// cannot both succeed and overwrite each other's synthetic tenant.
async fn snap_insert(
    st: &AppState,
    tenant: &TenantId,
    id: &str,
    meta: &Value,
) -> Result<(), NgsiError> {
    if !st
        .store
        .create(tenant, Kind::Snapshot, id, meta.clone())
        .await?
    {
        return Err(NgsiError::AlreadyExists(format!(
            "snapshot {id} already exists"
        )));
    }
    // Durable reverse index for snapshot_of_synth. The marker carries the
    // synthetic tenant as its `id` as well as its key: it is the only record
    // that names that tenant once the Snapshot document is gone, and a
    // document a listing cannot identify is one nothing can walk.
    if let (Some(synth), Some(idx)) = (
        meta.get("__tenant").and_then(Value::as_str),
        snap_index_tenant(),
    ) {
        let _ = st
            .store
            .create(
                &idx,
                Kind::Snapshot,
                synth,
                json!({"id": synth, "tenant": tenant.as_str(), "snapshot": id}),
            )
            .await;
    }
    Ok(())
}

/// Members `finish` owns (5.2.41 Table 5.2.41-2, output only).
const FINISH_MEMBERS: &[&str] = &[
    "snapshotStatus",
    "modifiedAt",
    "snapshotQueriesDetails",
    "snapshotTemporalQueriesDetails",
];

/// Members an Update Snapshot (5.16.4.4) writes.
const UPDATE_MEMBERS: &[&str] = &[
    "snapshotLifetime",
    "snapshotPriority",
    "endpoint",
    "receiverInfo",
    "expiresAt",
    "modifiedAt",
];

/// Write `members` of `meta` back onto a snapshot that already exists (a
/// member `meta` lacks is removed); a snapshot deleted meanwhile is not
/// resurrected. Only the named members are written, so a fill finishing
/// beside an Update Snapshot keeps the other's members: each writer read
/// the document before the other wrote it. Returns the stored document.
async fn snap_put(
    st: &AppState,
    tenant: &TenantId,
    meta: &Value,
    members: &[&str],
) -> Option<Value> {
    let id = meta.get("id").and_then(Value::as_str)?;
    st.store
        .mutate(tenant, Kind::Snapshot, id, |d| {
            if let Some(o) = d.as_object_mut() {
                for k in members {
                    match meta.get(*k) {
                        Some(v) => o.insert((*k).to_owned(), v.clone()),
                        None => o.remove(*k),
                    };
                }
            }
            Ok::<_, std::convert::Infallible>(d.clone())
        })
        .await
        .ok()
        .flatten()
        .and_then(Result::ok)
}

/// 5.16.4.4 / 5.5.8: merge an Update Snapshot fragment onto the stored
/// document: the updatable members, the expiry a new lifetime moves, the
/// default priority again for a removed one.
fn merge_update(o: &mut Map<String, Value>, mut frag: Map<String, Value>) -> Result<(), NgsiError> {
    keep_receiver_info(&mut frag, o)?;
    for k in [
        "snapshotLifetime",
        "snapshotPriority",
        "endpoint",
        "receiverInfo",
    ] {
        match frag.get(k) {
            None => {}
            Some(Value::Null) => {
                o.remove(k);
            }
            Some(v) => {
                o.insert(k.into(), v.clone());
            }
        }
    }
    if frag.contains_key("snapshotLifetime") {
        // "it is possible to indirectly update expiresAt" (5.2.41)
        o.insert("expiresAt".into(), Value::String(expires_at(o)?));
    }
    // a removed priority is the default one again (Table 5.2.41-1)
    o.entry("snapshotPriority".to_owned())
        .or_insert(Value::Number(5.into()));
    o.insert("modifiedAt".into(), Value::String(now_iso()));
    Ok(())
}

/// Remove a snapshot everywhere: doc, synth-tenant index, data purge.
pub(crate) async fn snap_remove(st: &AppState, tenant: &TenantId, id: &str, meta: &Value) {
    let _ = st.store.delete(tenant, Kind::Snapshot, id).await;
    purge_data_bg(st, meta);
}

/// 4.22 for snapshots: `snap_get` refuses an expired one, and this is what
/// removes it — meta, reverse-index entry and the synthetic tenant's data,
/// through the same `snap_remove` a read used to call, so an expiry
/// collected on the tick frees exactly what an expiry collected on a read
/// freed.
pub(crate) async fn sweep_expired_snapshots(st: &AppState, tenant: &TenantId) -> usize {
    let mut dead: Vec<(String, Value)> = Vec::new();
    if crate::csource::walk_docs(st, tenant, Kind::Snapshot, |doc| {
        if is_snapshot(&doc) && expired(&doc) {
            if let Some(id) = doc.get("id").and_then(Value::as_str) {
                dead.push((id.to_owned(), doc));
            }
        }
        Ok(())
    })
    .await
    .is_err()
    {
        // nothing is freed this round, and that is not silent: the tenant
        // only, no error text (a value that would not open is a credential)
        tracing::error!(
            tenant = tenant.as_str(),
            "the expired-snapshot sweep could not list this tenant's snapshots"
        );
        return 0;
    }
    let n = dead.len();
    for (id, meta) in dead {
        snap_remove(st, tenant, &id, &meta).await;
    }
    n
}

fn synth_tenant(meta: &Value) -> Option<TenantId> {
    meta.get("__tenant")
        .and_then(Value::as_str)
        .and_then(|t| TenantId::new_internal(t).ok())
}

/// Free the snapshot's isolated copy. 5.5.15 permits every Core and
/// Temporal operation on a snapshot, so a snapshot-scoped request can put
/// documents of ANY kind under the synthetic tenant — once the snapshot is
/// gone none of them is reachable (no client may name the internal tenant),
/// so every kind is dropped, not only the filled data.
///
/// The tenant purge, not a per-document sweep: it covers every kind rather
/// than a list that has to be kept in step with `Kind`, and it removes the
/// tenant itself. A sweep leaves the empty tenant behind, and `/q/tenants`
/// reports what the store holds a tenant entry for — so every snapshot ever
/// deleted would leave a `snap-<uuid>` name in the inventory for the life of
/// the deployment.
async fn purge_synth(st: &AppState, synth: &TenantId) {
    // history lives behind its own driver seam
    let _ = st.temporal.purge_tenant(synth).await;
    let _ = st.store.purge_tenant(synth).await;
}

/// The teardown that outlives the request: the copy is dropped, and only
/// then the reverse-index entry that named the synthetic tenant. That order
/// is the recovery path — the Snapshot document is already gone, so the index
/// entry is the last thing that says which tenant holds the copy, and a
/// broker that stops mid-teardown leaves it pointing at data still there
/// rather than data nothing names.
fn purge_data_bg(st: &AppState, meta: &Value) {
    let Some(synth) = synth_tenant(meta) else {
        return;
    };
    let st = st.clone();
    crate::spawn(async move {
        purge_synth(&st, &synth).await;
        if let Some(idx) = snap_index_tenant() {
            let _ = st.store.delete(&idx, Kind::Snapshot, synth.as_str()).await;
        }
    });
}

/// The snapshot document as presented to clients (internal members hidden).
/// `receiverInfo` and userinfo in `endpoint` are the credentials the 5.16.6
/// notification is sent with, so a read answers them masked, exactly as a
/// Subscription's (`subscriptions::mask_receiver_info`).
fn present(meta: &Value) -> Value {
    let mut out = meta.clone();
    crate::policy::strip_internal(&mut out);
    if let Some(o) = out.as_object_mut() {
        let mut n = as_notification(o);
        crate::subscriptions::mask_receiver_info(&mut n);
        from_notification(o, n);
    }
    out
}

/// A Snapshot's `endpoint` and `receiverInfo` (Table 5.2.41-1) in the
/// `notification.endpoint` shape a Subscription keeps them in (5.2.15), so
/// both go through the one masking rule.
fn as_notification(o: &Map<String, Value>) -> Map<String, Value> {
    let mut ep = Map::new();
    if let Some(u) = o.get("endpoint") {
        ep.insert("uri".into(), u.clone());
    }
    if let Some(r) = o.get("receiverInfo") {
        ep.insert("receiverInfo".into(), r.clone());
    }
    Map::from_iter([("endpoint".to_owned(), Value::Object(ep))])
}

/// [`as_notification`] back: the members it carried, as they now stand.
fn from_notification(o: &mut Map<String, Value>, n: Map<String, Value>) {
    let Some(Value::Object(ep)) = n.get("endpoint") else {
        return;
    };
    for (from, to) in [("uri", "endpoint"), ("receiverInfo", "receiverInfo")] {
        if let (Some(v), true) = (ep.get(from), o.contains_key(to)) {
            o.insert(to.into(), v.clone());
        }
    }
}

/// 5.16.4 update of the notification members. A client that read the
/// Snapshot and writes it back sends the masked values it was answered:
/// those keep the stored credential, and only beside the stored endpoint
/// (`subscriptions::keep_masked_receiver_info`). The credential stays with
/// its endpoint the other way too: an update that moves the endpoint and
/// sends no `receiverInfo` drops the stored one, or the next notification
/// would carry it to whatever host the update named.
fn keep_receiver_info(
    frag: &mut Map<String, Value>,
    stored: &Map<String, Value>,
) -> Result<(), NgsiError> {
    if !frag.contains_key("endpoint") && !frag.contains_key("receiverInfo") {
        return Ok(());
    }
    let mut f = Map::from_iter([(
        "notification".to_owned(),
        Value::Object(as_notification(frag)),
    )]);
    let held = Map::from_iter([(
        "notification".to_owned(),
        Value::Object(as_notification(stored)),
    )]);
    crate::subscriptions::keep_masked_receiver_info(&mut f, &held)?;
    if let Some(Value::Object(n)) = f.remove("notification") {
        from_notification(frag, n);
    }
    let moved = frag
        .get("endpoint")
        .is_some_and(|e| Some(e) != stored.get("endpoint"));
    if moved && !frag.contains_key("receiverInfo") && stored.contains_key("receiverInfo") {
        frag.insert("receiverInfo".into(), Value::Null);
    }
    Ok(())
}

enum Mode {
    Create,
    Clone,
    Update,
}

/// 5.2.41 Table 5.2.41-1/-2 validation. Output-only members are IGNORED
/// (stripped); read-only members in the wrong mode are BadRequestData.
fn validate(body: &Value, mode: Mode) -> Result<Map<String, Value>, NgsiError> {
    let mut o = body
        .as_object()
        .cloned()
        .ok_or_else(|| bad("snapshot must be a JSON object".into()))?;
    o.remove("@context");
    // the broker's own members (the synthetic tenant, the creating subject)
    // are not the client's to send — see policy::strip_internal
    o.retain(|k, _| !k.starts_with("__"));
    // output-only members (Table 5.2.41-2) "shall be ignored"
    for k in [
        "snapshotStatus",
        "snapshotQueriesDetails",
        "snapshotTemporalQueriesDetails",
        "createdAt",
        "modifiedAt",
        "expiresAt",
        "lastUsedAt",
    ] {
        o.remove(k);
    }
    match mode {
        Mode::Create => {
            if o.get("type").and_then(Value::as_str) != Some("Snapshot") {
                return Err(bad("type must be \"Snapshot\" (5.2.41)".into()));
            }
            if !o.contains_key("snapshotQueries") && !o.contains_key("snapshotTemporalQueries") {
                return Err(bad(
                    "at least one of snapshotQueries or snapshotTemporalQueries \
                     shall be present (5.2.41)"
                        .into(),
                ));
            }
        }
        Mode::Clone | Mode::Update => {
            // "both shall be omitted when updating the Snapshot status or
            // cloning the Snapshot" — read-only after creation
            if o.contains_key("snapshotQueries") || o.contains_key("snapshotTemporalQueries") {
                return Err(bad(
                    "snapshotQueries/snapshotTemporalQueries are read-only after \
                     creation (5.2.41)"
                        .into(),
                ));
            }
            // Table 5.2.41-1: the id "cannot be later modified in update
            // operations" — of whatever JSON type it is sent as
            if matches!(mode, Mode::Update) && o.contains_key("id") {
                return Err(bad("the snapshot id cannot be modified (5.2.41)".into()));
            }
            // 5.16.4.4 modifies the Snapshot "as mandated by clause 5.5.8":
            // a member whose value is an NGSI-LD Null, in either form, is
            // removed. It reaches the merge as JSON null, which the type
            // checks below pass by.
            if matches!(mode, Mode::Update) {
                for k in UPDATE_MEMBERS {
                    if o.get(*k)
                        .is_some_and(|v| v.is_null() || v.as_str() == Some("urn:ngsi-ld:null"))
                    {
                        o.insert((*k).to_owned(), Value::Null);
                    }
                }
            }
        }
    }
    // an update's removal (above); anywhere else a null is a wrong type
    let removed = |v: &Value| matches!(mode, Mode::Update) && v.is_null();
    for (key, temporal) in [
        ("snapshotQueries", false),
        ("snapshotTemporalQueries", true),
    ] {
        if let Some(qs) = o.get(key) {
            let arr = qs
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| bad(format!("{key} must be a non-empty array of Query (5.2.41)")))?;
            for q in arr {
                let qo = q
                    .as_object()
                    .ok_or_else(|| bad(format!("{key} entries must be Query objects (5.2.23)")))?;
                if qo.get("type").and_then(Value::as_str) != Some("Query") {
                    return Err(bad(format!("{key} entries must have type Query (5.2.23)")));
                }
                if temporal != qo.contains_key("temporalQ") {
                    return Err(bad(format!(
                        "{key} entries must {} a temporalQ element (5.2.41)",
                        if temporal { "carry" } else { "not carry" }
                    )));
                }
            }
        }
    }
    if let Some(p) = o.get("snapshotPriority").filter(|v| !removed(v)) {
        let ok = p.as_i64().is_some_and(|n| (1..=10).contains(&n));
        if !ok {
            return Err(bad(
                "snapshotPriority must be an integer between 1 and 10 (5.2.41)".into(),
            ));
        }
    }
    if let Some(l) = o.get("snapshotLifetime").filter(|v| !removed(v)) {
        let ok = l
            .as_str()
            .and_then(crate::entity_map::iso8601_secs)
            .is_some();
        if !ok {
            return Err(bad(
                "snapshotLifetime must be an ISO 8601 duration (5.2.41)".into(),
            ));
        }
    }
    // Table 5.2.41-1: endpoint is a "Dereferenceable URI", so a string that is
    // no URI at all names nothing the 5.16.6 notification could be sent to.
    if let Some(e) = o.get("endpoint").filter(|v| !removed(v)) {
        let uri = e
            .as_str()
            .ok_or_else(|| bad("endpoint must be a URI string (5.2.41)".into()))?;
        antares_model::EntityId::new(uri).map_err(|_| {
            bad(format!(
                "endpoint is not a valid URI: {:?} (5.2.41)",
                antares_notifier::redact_userinfo(uri)
            ))
        })?;
        // 5.16.6 sends the SnapshotNotification by HTTP POST: an endpoint
        // that binding cannot send to (one written `http:user:pass@host`,
        // without the `//`, included) names nothing the notification could
        // reach, and its userinfo would escape the masking and the sealing,
        // which read the credential after a `//`
        antares_notifier::http::check_http_endpoint(uri)?;
    }
    // Table 5.2.41-1: receiverInfo is a KeyValuePair[] (5.2.22 — both members
    // Strings), and 5.16.6 renders each pair as one header on the
    // SnapshotNotification POST. 6.3.8 binds those to RFC 7230 for the same
    // reason it binds a Subscription's: a pair that cannot be a header leaves
    // a Snapshot whose notification can only ever fail, silently.
    if let Some(ri) = o.get("receiverInfo").filter(|v| !removed(v)) {
        let pairs = ri
            .as_array()
            .ok_or_else(|| bad("receiverInfo must be a KeyValuePair array (5.2.41)".into()))?;
        for kv in pairs {
            let (k, v) = (kv["key"].as_str(), kv["value"].as_str());
            if !k.is_some_and(crate::negotiate::is_field_name)
                || !v.is_some_and(crate::negotiate::is_field_value)
            {
                return Err(bad(format!(
                    "receiverInfo entry {kv} is not a valid HTTP header (RFC 7230, 6.3.8)"
                )));
            }
        }
    }
    Ok(o)
}

/// Fresh metadata for a new snapshot (create or clone) — 5.16.1.4/5.16.2.4:
/// timestamps now, status "preparing", priority default 5, bounded expiresAt.
fn new_meta(
    mut o: Map<String, Value>,
    tenant: &TenantId,
    headers: &HeaderMap,
) -> Result<(String, Value), NgsiError> {
    let id = match o.get("id").and_then(Value::as_str) {
        Some(id) => {
            antares_model::EntityId::new(id)
                .map_err(|_| bad(format!("snapshot id is not a valid URI: {id:?}")))?;
            id.to_owned()
        }
        None => {
            let id = format!("urn:ngsi-ld:Snapshot:{}", uuid::Uuid::new_v4());
            o.insert("id".into(), Value::String(id.clone()));
            id
        }
    };
    let ts = now_iso();
    o.insert("type".into(), Value::String("Snapshot".into()));
    o.insert("createdAt".into(), Value::String(ts.clone()));
    o.insert("modifiedAt".into(), Value::String(ts));
    o.insert("snapshotStatus".into(), Value::String("preparing".into()));
    // 5.2.41 Table 5.2.41-2: lastUsedAt "is initialized at creation time"
    o.insert("lastUsedAt".into(), Value::String(now_iso()));
    o.insert("expiresAt".into(), Value::String(expires_at(&o)?));
    o.entry("snapshotPriority".to_owned())
        .or_insert(Value::Number(5.into()));
    o.insert(
        "__tenant".into(),
        Value::String(format!("snap-{}", uuid::Uuid::new_v4().simple())),
    );
    // Whose snapshot this is. 5.16.1's fill runs after the request has been
    // answered, so the subject it copies under has to be recorded here or it
    // is gone; and 5.16.1/5.16.2/5.16.7 act on everything the tenant holds,
    // which is why a narrowing answer to any of them is a refusal
    // (policy::WHOLE_TENANT) rather than a smaller snapshot.
    if let Some(subject) =
        crate::policy::subject_member(&crate::policy::subject_of(tenant, headers))
    {
        o.insert(crate::policy::SUBJECT_MEMBER.into(), subject);
    }
    Ok((id, Value::Object(o)))
}

/// 5.2.41: lastUsedAt tracks "the point in time when the snapshot was most
/// recently used" — refreshed on every snapshot-scoped operation.
async fn snap_touch(st: &AppState, tenant: &TenantId, id: &str) {
    let _ = st
        .store
        .mutate(tenant, Kind::Snapshot, id, |meta| {
            if let Some(o) = meta.as_object_mut() {
                o.insert("lastUsedAt".into(), Value::String(now_iso()));
            }
            Ok::<_, std::convert::Infallible>(())
        })
        .await;
}

/// Reverse lookup: which (owner tenant, snapshot id) does a synthetic
/// "snap-…" tenant belong to? Used to stamp NGSILD-Snapshot on
/// notifications from snapshot-scoped subscriptions (6.3.22) without
/// leaking the internal tenant.
pub(crate) async fn snapshot_of_synth(st: &AppState, synth: &str) -> Option<(TenantId, String)> {
    // only synthetic tenants are indexed; every other tenant skips the lookup
    if !synth.starts_with("snap-") {
        return None;
    }
    let idx = snap_index_tenant()?;
    let doc = st
        .store
        .get(&idx, Kind::Snapshot, synth)
        .await
        .ok()
        .flatten()?;
    let owner = TenantId::new(doc.get("tenant")?.as_str()?).ok()?;
    Some((owner, doc.get("snapshot")?.as_str()?.to_owned()))
}

/// The tenant an operation is judged under. 6.3.22 scopes a request to a
/// Snapshot by swapping the tenant for the snapshot's internal one, so the
/// handlers below it serve the frozen copy; the subject asking is still the
/// owner tenant's. An engine keyed by tenant — which is the shape every
/// rule set has — would otherwise be asked about an id no deployment ever
/// wrote a rule for, and every snapshot-scoped read would step out from
/// under its rules. Only a synthetic tenant costs the lookup.
pub(crate) async fn asking_tenant(st: &AppState, tenant: &TenantId) -> TenantId {
    match snapshot_of_synth(st, tenant.as_str()).await {
        Some((owner, _)) => owner,
        None => tenant.clone(),
    }
}

/// 5.5.15: "If an implementation determines that it is low on resources,
/// it may delete one or more snapshots", considering snapshotPriority
/// (lowest first; earliest expiresAt breaks ties). The resource signal is
/// the per-tenant registry cap (AppState.snapshot_cap); the just-created
/// snapshot is never the victim. Evicted snapshots with an endpoint are
/// notified with expiresAt set before notifiedAt — the 5.3.4 deletion
/// encoding.
///
/// A registry that cannot be listed is an error, not an empty one: read as
/// empty, the cap was never enforced while the listing failed.
async fn evict_over_cap(st: &AppState, tenant: &TenantId, keep: &str) -> Result<(), NgsiError> {
    let victims: Vec<Value> = {
        let mut metas: Vec<Value> = st
            .store
            .list(tenant, Kind::Snapshot)
            .await?
            .into_iter()
            .filter(is_snapshot)
            .collect();
        if metas.len() <= st.snapshot_cap {
            return Ok(());
        }
        let over = metas.len().saturating_sub(st.snapshot_cap);
        metas.sort_by_key(|v| {
            (
                v.get("snapshotPriority")
                    .and_then(Value::as_i64)
                    .unwrap_or(5),
                v.get("expiresAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            )
        });
        metas
            .into_iter()
            .filter(|v| v.get("id").and_then(Value::as_str) != Some(keep))
            .take(over)
            .collect()
    };
    for mut meta in victims {
        if let Some(id) = meta.get("id").and_then(Value::as_str).map(str::to_owned) {
            snap_remove(st, tenant, &id, &meta).await;
        }
        if let Some(o) = meta.as_object_mut() {
            // deletion signal: expiresAt strictly before the notification
            o.insert("expiresAt".into(), Value::String(now_iso()));
        }
        let st2 = st.clone();
        crate::spawn(async move {
            send_notification(&st2, &meta).await;
        });
    }
    Ok(())
}

/// Tables 13.2.3.1-1 and 13.4.3.1-1 of TS 104 176: 202 Accepted, with the
/// Location of the Snapshot that is being filled.
fn accepted(id: &str, tenant: &TenantId) -> Response {
    let mut resp = created(format!("/ngsi-ld/v1/snapshots/{id}"), tenant);
    *resp.status_mut() = StatusCode::ACCEPTED;
    resp
}

// ---------- 5.16.1 Create Snapshot (POST /snapshots, 6.36.3.1) ----------

pub async fn create_snapshot(
    State(st): State<AppState>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let go = async {
        let tenant = tenant_from(&headers)?;
        check_params(&params, &["local"])?;
        gate!(st, &tenant, &headers, "5.16.1").await?;
        // 6.3.5: the @context rules apply to the snapshot body like to any
        // other POST payload (media type, Link header, body @context)
        let parsed = parse_body(&st, &headers, &body, BodyKind::Standard).await?;
        let mut o = validate(&parsed.value, Mode::Create)?;
        // The queries are written in the terms of this request's @context
        // (6.3.5) and run after it has been answered, so the context is
        // recorded with them, as a Subscription records its own.
        o.insert("__context".into(), parsed.ctx.source.clone());
        let (id, meta) = new_meta(o, &tenant, &headers)?;
        snap_insert(&st, &tenant, &id, &meta).await?;
        // the cap cannot be checked: the new snapshot does not stay
        if let Err(e) = evict_over_cap(&st, &tenant, &id).await {
            snap_remove(&st, &tenant, &id, &meta).await;
            return Err(e.into());
        }
        let (st2, t2, id2) = (st.clone(), tenant.clone(), id.clone());
        crate::spawn(async move {
            fill_snapshot(&st2, &t2, &id2).await;
        });
        Ok::<_, ApiError>(accepted(&id, &tenant))
    };
    go.await.unwrap_or_else(|e| e.into_response())
}

/// 5.16.1.4 background fill: execute every (temporal) query, store the
/// results under the synthetic tenant, derive the status, notify.
async fn fill_snapshot(st: &AppState, tenant: &TenantId, id: &str) {
    let meta = match snap_get(st, tenant, id).await {
        Ok(Some(meta)) => meta,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("snapshot {id} unreadable at fill start: {e}");
            finish(st, tenant, id, "failure", None).await;
            return;
        }
    };
    let Some(synth) = synth_tenant(&meta) else {
        return;
    };
    let ctx = snapshot_context(st, tenant, &meta).await;
    let (mut n_fail, mut n_res, mut n_empty, mut copied) = (0usize, 0usize, 0usize, 0usize);
    let mut detail = |r: Result<usize, NgsiError>| -> Value {
        match r {
            Ok(0) => {
                n_empty = n_empty.saturating_add(1);
                json!({"resultStatus": "empty"})
            }
            Ok(_) => {
                n_res = n_res.saturating_add(1);
                json!({"resultStatus": "success"})
            }
            Err(e) => {
                n_fail = n_fail.saturating_add(1);
                json!({"resultStatus": "failure",
                       "problemDetails": crate::negotiate::problem_value(&e)})
            }
        }
    };
    let cap = fill_cap(st);
    let mut q_details = Vec::new();
    for q in meta
        .get("snapshotQueries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if fill_cancelled(st, tenant, id, &synth).await {
            return;
        }
        let r = run_query(st, tenant, &synth, q, &ctx, cap.saturating_sub(copied)).await;
        if let Ok(n) = &r {
            copied = copied.saturating_add(*n);
        }
        q_details.push(detail(r));
    }
    let mut tq_details = Vec::new();
    for q in meta
        .get("snapshotTemporalQueries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if fill_cancelled(st, tenant, id, &synth).await {
            return;
        }
        let r =
            run_temporal_query(st, tenant, &synth, id, q, &ctx, cap.saturating_sub(copied)).await;
        if let Ok(n) = &r {
            copied = copied.saturating_add(*n);
        }
        tq_details.push(detail(r));
    }
    if fill_cancelled(st, tenant, id, &synth).await {
        return;
    }
    let status = if n_fail == 0 && n_empty == 0 && n_res > 0 {
        "success"
    } else if n_res > 0 {
        "partial"
    } else if n_empty > 0 {
        "empty"
    } else {
        "failure"
    };
    finish(st, tenant, id, status, Some((q_details, tq_details))).await;
}

/// The @context the creating request was expanded with (6.3.5), resolved
/// within the Snapshot's Tenant (5.5.10); the core context for a Snapshot
/// stored without one, or one whose context no longer loads.
async fn snapshot_context(
    st: &AppState,
    tenant: &TenantId,
    meta: &Value,
) -> std::sync::Arc<antares_jsonld::Context> {
    match meta.get("__context").filter(|v| !v.is_null()) {
        Some(v) => st
            .loader
            .resolve_quiet_for(tenant, v)
            .await
            .unwrap_or_else(|_| st.loader.core()),
        None => st.loader.core(),
    }
}

/// One 5.2.23 Query executed per the DISTRIBUTED query behaviour
/// (5.16.1.4 -> 5.7.2.4): local content plus every matching Context
/// Source; results are copied into the snapshot's synthetic tenant. Every
/// page is retrieved ("all pages are to be retrieved completely") within
/// `budget` documents — beyond it nothing is copied (5.5.6).
async fn run_query(
    st: &AppState,
    tenant: &TenantId,
    synth: &TenantId,
    q: &Value,
    ctx: &antares_jsonld::Context,
    budget: usize,
) -> Result<usize, NgsiError> {
    let qo = q
        .as_object()
        .ok_or_else(|| bad("Query must be an object".into()))?;
    let mut vp: HashMap<String, String> = HashMap::new();
    crate::paging::query_doc_params(qo, false, &mut vp)?;
    // the caller's own `q`, held to the caller's caps before the paged
    // filter reads it with the narrowed ones (threat V23)
    if let Some(q) = vp.get("q") {
        antares_ql::parse_q(q)?;
    }
    for k in ["limit", "offset", "count"] {
        vp.remove(k);
    }
    let headers = HeaderMap::new();
    let mut warnings = Vec::new();
    let fed = if crate::federation::active(&vp) {
        crate::federation::fed_query(st, tenant, &headers, ctx, &vp, &mut warnings).await?
    } else {
        Vec::new()
    };
    // 5.16.1.4: "If the size of the respective results require pagination,
    // all pages are to be retrieved completely." They are retrieved one at a
    // time. A query wider than the budget is refused, and it has to be
    // refused without first holding its whole match set in memory to measure
    // it: the store's pre-LIMIT count is that measurement. The count is the
    // match set's only while every predicate reached the store — an
    // idPattern is applied after it (5.2.33), so with one present the
    // documents that survive are counted instead.
    let exact_total = !vp.contains_key("idPattern");
    // Federated candidates are merged after the store answers (5.7.2.4), so
    // that round takes no page and is the whole match set; only a local
    // query walks on.
    let mut fed = fed;
    let mut n = 0usize;
    let mut offset = 0usize;
    loop {
        // Only the first round asks the store to count: the pre-LIMIT total
        // makes it visit the whole match set, and the budget needs that once.
        // Later rounds carry the next-page hint in the same member, which is
        // not a count and is not read as one.
        let counted = offset == 0;
        if counted {
            vp.insert("count".into(), "true".into());
        } else {
            vp.remove("count");
        }
        let batch = crate::entities::filter_entities_paged(
            st,
            tenant,
            &vp,
            ctx,
            std::mem::take(&mut fed),
            crate::entities::Pushdown {
                page: Some((offset, st.max_limit)),
                proj: None,
                order_keys: None,
            },
            // a snapshot under a narrowing is refused at its gate
            None,
        )
        .await
        .map_err(|e| match e {
            ApiError::Ngsi(n) => n,
            other => opaque("query execution", &other),
        })?;
        if exact_total && counted {
            if let Some(total) = batch.total.filter(|_| batch.paged) {
                if total > budget {
                    return Err(too_many(total, budget));
                }
            }
        }
        let rows = batch.rows;
        let got = batch.docs.len();
        if n.saturating_add(got) > budget {
            return Err(too_many(n.saturating_add(got), budget));
        }
        // A write the store refuses fails the query. What this returns is
        // what the caller adds to `copied`, and `copied` decides both the
        // budget left for the next query and whether the synthetic tenant is
        // materialized — an empty snapshot has to read as empty rather than
        // as a tenant that never existed. Counting a copy that never happened
        // costs the snapshot both, and 5.2.41 would publish the query as a
        // success besides.
        for doc in batch.docs {
            if let Some(id) = doc.get("id").and_then(Value::as_str) {
                st.store
                    .create(synth, Kind::Entity, id, doc.clone())
                    .await?;
            }
        }
        n = n.saturating_add(got);
        match crate::entities::next_scan_offset(offset, rows, 0, batch.paged, st.max_limit) {
            Some(next) => offset = next,
            None => break,
        }
    }
    Ok(n)
}

/// One temporal Query (temporalQ mandatory) — ids via the 5.7.4.4 path,
/// full evolutions copied via the store, every page retrieved but never
/// more than `budget` evolutions (5.5.6).
async fn run_temporal_query(
    st: &AppState,
    tenant: &TenantId,
    synth: &TenantId,
    id: &str,
    q: &Value,
    ctx: &antares_jsonld::Context,
    budget: usize,
) -> Result<usize, NgsiError> {
    let qo = q
        .as_object()
        .ok_or_else(|| bad("Query must be an object".into()))?;
    let mut vp: HashMap<String, String> = HashMap::new();
    crate::paging::query_doc_params(qo, true, &mut vp)?;
    for k in ["limit", "offset", "count"] {
        vp.remove(k);
    }
    // The copy holds what the query selects: its attrs and its window. A
    // whole Evolution would hand a snapshot reader history the query never
    // asked for.
    let tq = crate::temporalq::TemporalQ::from_params(&vp, true)?;
    let attrs: Option<Vec<String>> = vp
        .get("attrs")
        .map(|a| a.split(',').map(|t| ctx.expand_key(t.trim())).collect());
    let tf = antares_store::filter::TemporalFilter {
        attrs: attrs.as_deref(),
        range: tq.as_ref().map(|t| antares_store::filter::InstanceRange {
            timerel: t.timerel.as_str(),
            time_at: &t.time_at,
            end_time_at: t.end_time_at.as_deref(),
            timeproperty: &t.timeproperty,
        }),
        timeproperty: tq
            .as_ref()
            .map_or("observedAt", |t| t.timeproperty.as_str()),
        ..Default::default()
    };
    let mut headers = HeaderMap::new();
    if let Ok(v) = tenant.as_str().parse() {
        headers.insert("NGSILD-Tenant", v);
    }
    // The query expands its terms with `ctx`, passed below; a URL context
    // rides as the Link a request carries (6.3.5) as well, which a Context
    // Source the query reaches is handed.
    if let Some(url) = ctx.source.as_str() {
        let link = format!(
            "<{url}>; rel=\"http://www.w3.org/ns/json-ld#context\"; type=\"application/ld+json\""
        );
        if let Ok(v) = link.parse() {
            headers.insert("Link", v);
        }
    }
    // 5.16.1.4: "If the size of the respective results require pagination,
    // all pages are to be retrieved completely."
    let mut n = 0usize;
    let mut offset = 0usize;
    loop {
        // a snapshot deleted (or evicted) mid-fill stops the paging; what is
        // already copied is reaped by the caller
        if matches!(snap_get(st, tenant, id).await, Ok(None)) {
            break;
        }
        vp.insert("limit".into(), st.max_limit.to_string());
        vp.insert("offset".into(), offset.to_string());
        // The fill runs after the request that created the snapshot has
        // been answered, under a header map that is not the client's, so
        // the narrowing the creating subject was given is not in scope here
        // — a snapshot under a policy is P5's box (ADR-0020: a `Filter` on
        // a fill is a `Deny`, and the fill records whose it is).
        // The merged documents come back beside the response: an Evolution
        // this broker holds is copied from the store below, whole, and one a
        // registered Context Source holds exists only here.
        let mut merged: Vec<Value> = Vec::new();
        let resp = crate::temporal::query_temporal_collected(
            st,
            &vp,
            &headers,
            &crate::policy::Filter::default(),
            Some(&mut merged),
            Some(std::sync::Arc::new(ctx.clone())),
        )
        .await
        .map_err(|e| match e {
            ApiError::Ngsi(n) => n,
            other => opaque("temporal query execution", &other),
        })?;
        let bytes = axum::body::to_bytes(resp.into_body(), st.max_answer_bytes)
            .await
            .map_err(|_| NgsiError::TooManyResults(crate::bounds::ANSWER_TOO_LARGE.into()))?;
        let arr: Vec<Value> = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let got = arr.len();
        if n.saturating_add(got) > budget {
            return Err(too_many(n.saturating_add(got), budget));
        }
        for d in arr {
            let Some(eid) = d.get("id").and_then(Value::as_str) else {
                continue;
            };
            // `None` is an Entity with no Temporal Evolution to copy; an Err
            // is the store refusing the read, which is not the same thing and
            // is not this snapshot's to swallow.
            //
            // The copy REPLACES: a snapshot carrying both kinds of query runs
            // its Entity queries first, and copying an Entity into the
            // synthetic tenant fires the 5.6.11 auto-record hook, which leaves
            // a Temporal Evolution holding only the instant of the copy. An
            // insert-if-absent would find that stub and keep it, so the
            // snapshot would answer temporal reads with one instance of a
            // history the source has many of — and report the query a success.
            let held = st
                .temporal
                .get_temporal(tenant, eid, &tf)
                .await?
                .map(|doc| selected(doc, attrs.as_deref(), tq.as_ref()));
            // Nothing local means the Evolution came from a registered
            // Context Source (5.7.4.4). The query's merged answer is every
            // instance of it this broker was given, so it is what the
            // snapshot keeps — a local copy is the source's whole history,
            // a remote one is as much of it as the fan-out returned.
            let doc = match held {
                Some(doc) => Some(doc),
                None => merged
                    .iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(eid))
                    .cloned(),
            };
            if let Some(doc) = doc {
                st.temporal.upsert(synth, eid, doc).await?;
                n = n.saturating_add(1);
            }
        }
        if got < st.max_limit {
            break;
        }
        offset = offset.saturating_add(st.max_limit);
    }
    Ok(n)
}

/// An Evolution cut to the Attributes `attrs` names and the instances in
/// `tq`'s window; meta members stay. The store's window prunes too, but only
/// as a narrowing a backend may skip.
fn selected(
    mut doc: Value,
    attrs: Option<&[String]>,
    tq: Option<&crate::temporalq::TemporalQ>,
) -> Value {
    if let Some(o) = doc.as_object_mut() {
        o.retain(|k, v| {
            if antares_model::is_meta(k) {
                return true;
            }
            if attrs.is_some_and(|want| !want.iter().any(|w| w == k)) {
                return false;
            }
            if let (Some(tq), Some(insts)) = (tq, v.as_array_mut()) {
                insts.retain(|i| tq.instance_matches(i));
            }
            true
        });
    }
    doc
}

async fn finish(
    st: &AppState,
    tenant: &TenantId,
    id: &str,
    status: &str,
    details: Option<(Vec<Value>, Vec<Value>)>,
) {
    let mut meta = match snap_get(st, tenant, id).await {
        Ok(Some(meta)) => meta,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("snapshot {id} unreadable, status {status} not written: {e}");
            return;
        }
    };
    if let Some(o) = meta.as_object_mut() {
        o.insert("snapshotStatus".into(), Value::String(status.into()));
        o.insert("modifiedAt".into(), Value::String(now_iso()));
        if let Some((q, tq)) = details {
            if !q.is_empty() {
                o.insert("snapshotQueriesDetails".into(), Value::Array(q));
            }
            if !tq.is_empty() {
                o.insert("snapshotTemporalQueriesDetails".into(), Value::Array(tq));
            }
        }
    }
    if let Some(meta) = snap_put(st, tenant, &meta, FINISH_MEMBERS).await {
        send_notification(st, &meta).await;
    }
}

/// A Snapshot still `preparing` when this process starts has no fill
/// running: fills run in the process that created them, and a single
/// process (the local bus) has just started. Each such Snapshot is
/// finished as a failure, the status 5.16 gives a fill that did not
/// complete, so it does not stay `preparing` until it expires and its
/// clones settle instead of waiting on it. The number finished is returned.
pub async fn fail_unfinished_snapshots(st: &AppState) -> usize {
    let Ok(tenants) = st.store.tenant_ids().await else {
        return 0;
    };
    let mut n: usize = 0;
    for name in tenants {
        let Ok(tenant) = TenantId::new(&name) else {
            continue;
        };
        let mut preparing = Vec::new();
        let walked = crate::csource::walk_docs(st, &tenant, Kind::Snapshot, |meta| {
            if is_snapshot(&meta)
                && meta.get("snapshotStatus").and_then(Value::as_str) == Some("preparing")
            {
                if let Some(id) = meta.get("id").and_then(Value::as_str) {
                    preparing.push(id.to_owned());
                }
            }
            Ok(())
        })
        .await;
        if let Err(e) = walked {
            tracing::warn!("snapshots of tenant {name} not walked at start: {e}");
            continue;
        }
        for id in preparing {
            finish(st, &tenant, &id, "failure", None).await;
            n = n.saturating_add(1);
        }
    }
    n
}

/// 5.16.6 / 5.3.4 SnapshotNotification (sent only when endpoint is set).
async fn send_notification(st: &AppState, meta: &Value) {
    let Some(uri) = meta.get("endpoint").and_then(Value::as_str) else {
        return;
    };
    if st.egress.check_url(uri).await.is_err() {
        return;
    }
    let mut body = json!({
        "id": format!("urn:ngsi-ld:SnapshotNotification:{}", uuid::Uuid::new_v4()),
        "type": "SnapshotNotification",
        "notifiedAt": now_iso(),
        "snapshotId": meta.get("id").cloned().unwrap_or_default(),
        "snapshotStatus": meta.get("snapshotStatus").cloned().unwrap_or_default(),
        "snapshotPriority": meta.get("snapshotPriority").cloned().unwrap_or_default(),
        "expiresAt": meta.get("expiresAt").cloned().unwrap_or_default(),
    });
    // 5.3.4 Table 5.3.4-1 names the temporal list
    // "temporalSnapshotQueriesDetails" (unlike 5.2.41's
    // "snapshotTemporalQueriesDetails") — the notification datatype's own
    // table governs the notification payload.
    for (from, to) in [
        ("snapshotQueriesDetails", "snapshotQueriesDetails"),
        (
            "snapshotTemporalQueriesDetails",
            "temporalSnapshotQueriesDetails",
        ),
    ] {
        if let (Some(v), Some(body)) = (meta.get(from), body.as_object_mut()) {
            body.insert(to.into(), v.clone());
        }
    }
    let mut req = st.http.post(uri).header("Content-Type", "application/json");
    if let Some(ri) = meta.get("receiverInfo").and_then(Value::as_array) {
        for kv in ri {
            if let (Some(k), Some(v)) = (
                kv.get("key").and_then(Value::as_str),
                kv.get("value").and_then(Value::as_str),
            ) {
                req = req.header(k, v);
            }
        }
    }
    let req = req.body(serde_json::to_vec(&body).unwrap_or_default());
    let _ = antares_jsonld::io_deadline(req.send(), 8_000).await;
}

// ---------- 5.16.7 Purge Snapshots (DELETE /snapshots, 6.36.3.2) ----------

pub async fn purge_snapshots(
    State(st): State<AppState>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
) -> Response {
    let go = async {
        let tenant = tenant_from(&headers)?;
        check_params(&params, &["q", "local"])?;
        gate!(st, &tenant, &headers, "5.16.7").await?;
        // 5.16.7.4: the query is mandatory and restricted to Snapshot members
        let q = params
            .get("q")
            .ok_or_else(|| bad("purge requires a q over Snapshot members (5.16.7.4)".into()))?;
        let ast = antares_ql::parse_q(q)?;
        // 5.16.7.4: the query is "restricted to members of the Snapshot
        // data type" (Tables 5.2.41-1/-2)
        const MEMBERS: [&str; 15] = [
            "id",
            "type",
            "snapshotQueries",
            "snapshotTemporalQueries",
            "snapshotLifetime",
            "snapshotPriority",
            "endpoint",
            "receiverInfo",
            "snapshotStatus",
            "snapshotQueriesDetails",
            "snapshotTemporalQueriesDetails",
            "createdAt",
            "modifiedAt",
            "expiresAt",
            "lastUsedAt",
        ];
        if let Some(alien) = ast
            .attribute_paths()
            .into_iter()
            .find(|a| !MEMBERS.contains(a))
        {
            return Err(bad(format!(
                "purge q is restricted to Snapshot members (5.16.7.4): {alien:?}"
            ))
            .into());
        }
        // `endpoint` (its userinfo) and `receiverInfo` are the credentials
        // the 5.16.6 notification is sent with, which every read answers
        // masked (`present`). A purge matching on them answers 204 either
        // way and shows by which snapshots are gone whether a guessed
        // token matched, so a q may not name them.
        if let Some(secret) = ast
            .attribute_paths()
            .into_iter()
            .find(|a| ["endpoint", "receiverInfo"].contains(a))
        {
            return Err(bad(format!(
                "purge q may not filter on {secret:?}: it holds the notification \
                 credentials (5.16.7.4)"
            ))
            .into());
        }
        let ctx = st.loader.core();
        // a listing that fails purges nothing, and says so: a 204 here
        // would report a purge that never ran
        let victims: Vec<Value> = st
            .store
            .list(&tenant, Kind::Snapshot)
            .await?
            .into_iter()
            .filter(|meta| is_snapshot(meta) && purge_q_matches(&ast, meta, &ctx))
            .collect();
        // Table 13.2.3.2-2: "a filter not matching any Snapshots"
        if victims.is_empty() {
            return Err(
                NgsiError::ResourceNotFound("no snapshot matches the filter".into()).into(),
            );
        }
        for meta in victims {
            if let Some(id) = meta.get("id").and_then(Value::as_str) {
                snap_remove(&st, &tenant, id, &meta).await;
            }
        }
        Ok::<_, ApiError>(no_content(&tenant))
    };
    go.await.unwrap_or_else(|e| e.into_response())
}

/// 5.16.2.4 / 5.16.3.4 / 5.16.4.4 / 5.16.5.4: every /snapshots/{id} method
/// opens the same way — the tenant it runs in, `local` (6.3.18) as the only
/// parameter this resource takes, and an id that must be a valid URI before
/// the store is touched at all.
fn open_snapshot(
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    id: &str,
) -> ApiResult<TenantId> {
    let tenant = tenant_from(headers)?;
    check_params(params, &["local"])?;
    antares_model::EntityId::new(id)
        .map_err(|_| bad(format!("snapshot id is not a valid URI: {id:?}")))?;
    Ok(tenant)
}

// ---------- 5.16.3/5.16.4/5.16.5: /snapshots/{id} (6.37) ----------

pub async fn retrieve_snapshot(
    State(st): State<AppState>,
    Path(id): Path<String>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
) -> Response {
    let go = async {
        let tenant = open_snapshot(&params, &headers, &id)?;
        gate!(st, &tenant, &headers, "5.16.3", ids: &[&id]).await?;
        let accept = parse_accept(&headers)?;
        let meta = snap_get(&st, &tenant, &id)
            .await?
            .ok_or_else(|| NgsiError::ResourceNotFound(format!("snapshot {id} not found")))?;
        let ctx = st.loader.core();
        Ok::<_, ApiError>(respond(
            StatusCode::OK,
            present(&meta),
            &ctx,
            accept,
            &tenant,
        ))
    };
    go.await.unwrap_or_else(|e| e.into_response())
}

pub async fn update_snapshot(
    State(st): State<AppState>,
    Path(id): Path<String>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let go = async {
        let tenant = open_snapshot(&params, &headers, &id)?;
        gate!(st, &tenant, &headers, "5.16.4", ids: &[&id]).await?;
        let accept = parse_accept(&headers)?;
        // 5.16.4.4 binds this operation to 5.5.4, hence to the 6.3.5 rules;
        // a PATCH may name its body application/merge-patch+json (6.3.4)
        let v = parse_body(&st, &headers, &body, BodyKind::MergePatch)
            .await?
            .value;
        let frag = validate(&v, Mode::Update)?;
        let gone = || NgsiError::ResourceNotFound(format!("snapshot {id} not found"));
        snap_get(&st, &tenant, &id).await?.ok_or_else(gone)?;
        // merged onto the document as stored at the write, under its row
        // lock: two updates of different members keep each other's
        let meta = match st
            .store
            .mutate(&tenant, Kind::Snapshot, &id, |d| {
                let Some(o) = d.as_object_mut() else {
                    return Err(NgsiError::InternalError(
                        "stored snapshot is not a JSON object".into(),
                    ));
                };
                merge_update(o, frag.clone())?;
                Ok(d.clone())
            })
            .await?
        {
            None => return Err(gone().into()),
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(meta)) => meta,
        };
        // 5.16.6: notifications are also sent after any status update
        let (st2, meta2) = (st.clone(), meta.clone());
        crate::spawn(async move {
            send_notification(&st2, &meta2).await;
        });
        let ctx = st.loader.core();
        Ok::<_, ApiError>(respond(
            StatusCode::OK,
            present(&meta),
            &ctx,
            accept,
            &tenant,
        ))
    };
    go.await.unwrap_or_else(|e| e.into_response())
}

pub async fn delete_snapshot(
    State(st): State<AppState>,
    Path(id): Path<String>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
) -> Response {
    let go = async {
        let tenant = open_snapshot(&params, &headers, &id)?;
        gate!(st, &tenant, &headers, "5.16.5", ids: &[&id]).await?;
        let meta = snap_get(&st, &tenant, &id)
            .await?
            .ok_or_else(|| NgsiError::ResourceNotFound(format!("snapshot {id} not found")))?;
        snap_remove(&st, &tenant, &id, &meta).await;
        Ok::<_, ApiError>(no_content(&tenant))
    };
    go.await.unwrap_or_else(|e| e.into_response())
}

// ---------- 5.16.2 Clone Snapshot (POST /snapshots/{id}/clone, 6.38) ----------

pub async fn clone_snapshot(
    State(st): State<AppState>,
    Path(id): Path<String>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let go = async {
        let tenant = open_snapshot(&params, &headers, &id)?;
        gate!(st, &tenant, &headers, "5.16.2", ids: &[&id]).await?;
        let src = snap_get(&st, &tenant, &id)
            .await?
            .ok_or_else(|| NgsiError::ResourceNotFound(format!("snapshot {id} not found")))?;
        // 5.16.2.3 makes the clone body optional; a body that IS sent obeys
        // the 6.3.5 @context rules
        let v: Value = if body.is_empty() {
            json!({})
        } else {
            parse_body(&st, &headers, &body, BodyKind::Standard)
                .await?
                .value
        };
        let mut o = validate(&v, Mode::Clone)?;
        // the clone carries the source's (read-only) query lineage
        for k in ["snapshotQueries", "snapshotTemporalQueries"] {
            if let Some(qv) = src.get(k) {
                o.insert(k.into(), qv.clone());
            }
        }
        let (new_id, meta) = new_meta(o, &tenant, &headers)?;
        snap_insert(&st, &tenant, &new_id, &meta).await?;
        // a clone is a new snapshot: 5.5.15 resource pressure applies to it
        // exactly as it does to a create, so cloning cannot grow the
        // registry past the cap
        if let Err(e) = evict_over_cap(&st, &tenant, &new_id).await {
            snap_remove(&st, &tenant, &new_id, &meta).await;
            return Err(e.into());
        }
        let (st2, t2, sid, nid) = (st.clone(), tenant.clone(), id.clone(), new_id.clone());
        crate::spawn(async move {
            clone_fill(&st2, &t2, &sid, &nid).await;
        });
        Ok::<_, ApiError>(accepted(&new_id, &tenant))
    };
    go.await.unwrap_or_else(|e| e.into_response())
}

/// 5.16.2.4 background copy: all Entity and Temporal data of the source.
/// A source still `preparing` is waited for (its copy is not complete
/// until its fill finishes), for as long as both snapshots exist; a source
/// that ends in `failure` or disappears makes the clone a `failure`. The
/// copy stops at the same ceiling a fill does (5.5.6).
async fn clone_fill(st: &AppState, tenant: &TenantId, src_id: &str, new_id: &str) {
    let mut looked = 0u32;
    let src = loop {
        match snap_get(st, tenant, src_id).await {
            Ok(None) => {
                finish(st, tenant, new_id, "failure", None).await;
                return;
            }
            Ok(Some(src))
                if src.get("snapshotStatus").and_then(Value::as_str) != Some("preparing") =>
            {
                break src;
            }
            Ok(Some(_)) => {}
            // a read that failed says nothing about the source: look again
            Err(e) => tracing::warn!("snapshot {src_id} unreadable while cloned: {e}"),
        }
        if matches!(snap_get(st, tenant, new_id).await, Ok(None)) {
            return;
        }
        let wait = clone_poll_ms(looked);
        looked = looked.saturating_add(1);
        // the browser's own timer on wasm32 (tokio time has no reactor there)
        #[cfg(not(target_arch = "wasm32"))]
        tokio::time::sleep(std::time::Duration::from_millis(wait.into())).await;
        #[cfg(target_arch = "wasm32")]
        gloo_timers::future::TimeoutFuture::new(wait).await;
    };
    let (Some(from), Some(to)) = (
        synth_tenant(&src),
        snap_get(st, tenant, new_id)
            .await
            .ok()
            .flatten()
            .as_ref()
            .and_then(synth_tenant),
    ) else {
        finish(st, tenant, new_id, "failure", None).await;
        return;
    };
    let failed = src.get("snapshotStatus").and_then(Value::as_str) == Some("failure")
        || copy_snapshot_data(st, &from, &to, fill_cap(st))
            .await
            .is_err();
    if fill_cancelled(st, tenant, new_id, &to).await {
        return;
    }
    finish(
        st,
        tenant,
        new_id,
        if failed { "failure" } else { "success" },
        None,
    )
    .await;
}

/// How often a clone looks whether its source finished preparing.
const CLONE_POLL_MS: u32 = 50;

/// The longest a clone waits between two looks: a source that stays
/// `preparing` for long (a fill that died with its broker never finishes)
/// costs two reads per this period, not per [`CLONE_POLL_MS`], until it
/// expires.
const CLONE_POLL_MAX_MS: u32 = 5_000;

/// The wait before look `n + 1`: [`CLONE_POLL_MS`], doubling up to
/// [`CLONE_POLL_MAX_MS`].
fn clone_poll_ms(n: u32) -> u32 {
    CLONE_POLL_MS
        .saturating_mul(1u32.checked_shl(n.min(16)).unwrap_or(u32::MAX))
        .min(CLONE_POLL_MAX_MS)
}

/// Copy every Entity (one `list_page` at a time) and every Temporal
/// Evolution of `from` into `to`, at most `cap` documents of each. An
/// Evolution REPLACES what `to` holds: copying an Entity fires the 5.6.11
/// auto-record hook, which leaves a stub Evolution of one instance.
async fn copy_snapshot_data(
    st: &AppState,
    from: &TenantId,
    to: &TenantId,
    cap: usize,
) -> Result<(), NgsiError> {
    let mut n = 0usize;
    let mut after: Option<String> = None;
    loop {
        let page = st
            .store
            .list_page(from, Kind::Entity, after.as_deref(), st.max_limit)
            .await?;
        let Some(last) = page
            .last()
            .and_then(|d| d.get("id"))
            .and_then(Value::as_str)
        else {
            break;
        };
        after = Some(last.to_owned());
        n = n.saturating_add(page.len());
        if n > cap {
            return Err(too_many(n, cap));
        }
        let full = page.len() >= st.max_limit;
        for doc in page {
            if let Some(id) = doc.get("id").and_then(Value::as_str) {
                st.store.create(to, Kind::Entity, id, doc.clone()).await?;
            }
        }
        if !full {
            break;
        }
    }
    let docs = st.temporal.list(from).await?;
    if docs.len() > cap {
        return Err(too_many(docs.len(), cap));
    }
    for doc in docs {
        if let Some(id) = doc.get("id").and_then(Value::as_str) {
            st.temporal.upsert(to, id, doc.clone()).await?;
        }
    }
    Ok(())
}

// ---------- 6.3.22: NGSILD-Snapshot scoping middleware ----------

/// 6.3.22 / 5.5.15: resolve the NGSILD-Snapshot header to the snapshot's
/// synthetic tenant, so every Core/Temporal handler serves the frozen copy;
/// the header is echoed on the response (and the synthetic tenant never
/// leaks into NGSILD-Tenant).
pub async fn snapshot_layer(
    State(st): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // 6.3.22 gives the header one value, and it decides whether the request
    // is answered from a frozen copy or from live data: an ambiguous one
    // would serve the request against a dataset nobody named.
    let sid = match single_header(req.headers(), "NGSILD-Snapshot") {
        Ok(None) => return next.run(req).await,
        Ok(Some(sid)) => sid,
        Err(e) => return e.into_response(),
    };
    // 6.3.22: "If the HTTP header NGSILD-Snapshot is present in the HTTP
    // request, it shall also be present in HTTP response" — every exit,
    // the unscoped and the error ones included, leaves through here
    let mut resp = scoped(&st, &sid, req, next).await;
    if let Ok(v) = sid.parse() {
        resp.headers_mut().insert("NGSILD-Snapshot", v);
    }
    resp
}

async fn scoped(
    st: &AppState,
    sid: &str,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // the Snapshot API's own resources (6.36-6.38) are never
    // snapshot-scoped — that is the /snapshots RESOURCE, not any path
    // merely containing the word (an Attribute may be named "snapshots")
    if req
        .uri()
        .path()
        .trim_start_matches(API_ROOT)
        .starts_with("/snapshots")
    {
        return next.run(req).await;
    }
    let tenant = match tenant_from(req.headers()) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let meta = match snap_get(st, &tenant, sid).await {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            return ApiError::from(NgsiError::ResourceNotFound(format!(
                "snapshot {sid} not found"
            )))
            .into_response()
        }
        Err(e) => return ApiError::from(e).into_response(),
    };
    let Some(synth) = synth_tenant(&meta) else {
        return ApiError::from(NgsiError::InternalError("snapshot without tenant".into()))
            .into_response();
    };
    snap_touch(st, &tenant, sid).await;
    if let Ok(v) = synth.as_str().parse() {
        req.headers_mut().insert("NGSILD-Tenant", v);
    }
    let mut resp = next.run(req).await;
    // restore the caller's tenant view (the synthetic one is internal)
    match tenant.as_str() {
        "default" => {
            resp.headers_mut().remove("NGSILD-Tenant");
        }
        t => {
            if let Ok(v) = t.parse() {
                resp.headers_mut().insert("NGSILD-Tenant", v);
            }
        }
    }
    resp
}

/// 5.5.6: the fill copies its results into a second (isolated) tenant, so an
/// unbounded result set doubles the stored data set in one request. The
/// implementation threshold — "up to each implementation" — is a hundred
/// full pages per snapshot; beyond it the query reports TooManyResults.
fn fill_cap(st: &AppState) -> usize {
    st.max_limit.saturating_mul(100)
}

/// 5.16.7.4: the purge `q` over one Snapshot's members, each a Property of
/// a pseudo-Entity, the timestamps among them: the registration csf wrapper
/// drops `createdAt`/`modifiedAt` (a registration filters on its own Context
/// Source Properties), which left a purge by age matching nothing.
fn purge_q_matches(q: &antares_ql::QNode, meta: &Value, ctx: &antares_jsonld::Context) -> bool {
    let Some(obj) = meta.as_object() else {
        return false;
    };
    let mut pseudo = serde_json::Map::new();
    pseudo.insert("id".into(), obj.get("id").cloned().unwrap_or(Value::Null));
    pseudo.insert("type".into(), json!(["Snapshot"]));
    for (k, v) in obj {
        if k == "id" || k == "type" || k.starts_with("__") {
            continue;
        }
        pseudo.insert(ctx.expand_key(k), json!([{"type": "Property", "value": v}]));
    }
    antares_ql::eval::eval_q(q, &Value::Object(pseudo), ctx, &|_| None)
}

/// 5.16.1.4 + 5.5.15: the copied data is reachable only through its snapshot
/// document, so a fill whose snapshot was deleted (or evicted under resource
/// pressure) must stop and free what it already copied.
async fn fill_cancelled(st: &AppState, tenant: &TenantId, id: &str, synth: &TenantId) -> bool {
    // only a snapshot known to be gone cancels: a failed read does not
    if !matches!(snap_get(st, tenant, id).await, Ok(None)) {
        return false;
    }
    purge_synth(st, synth).await;
    true
}

/// 5.5.6: "When a query operation is producing so many results that can
/// potentially exhaust client or server resources … implementations shall
/// raise an error of type TooManyResults" — reported per query in the
/// 5.2.42 ExecutionResultDetails of the snapshot.
fn too_many(got: usize, budget: usize) -> NgsiError {
    NgsiError::TooManyResults(format!(
        "snapshot query yields {got} results, {budget} left of the snapshot ceiling"
    ))
}

#[cfg(test)]
mod clause_5_5_6 {
    use super::*;

    /// 5.5.6 InternalError: the client-visible `detail` — served in
    /// snapshotQueriesDetails.problemDetails and copied into the 5.3.4
    /// SnapshotNotification body — must be generic. The Debug/IO text of
    /// the underlying failure belongs in the server log only.
    #[test]
    fn snapshot_fill_error_detail_is_generic() {
        let inner = ApiError::Bare(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let pd = crate::negotiate::problem_value(&opaque("query execution", &inner));
        let detail = pd["detail"].as_str().unwrap_or_default();
        assert_eq!(detail, "query execution failed");
        assert!(
            !detail.contains("Bare") && !detail.contains("Unsupported"),
            "internal error text leaked into the client-visible detail: {detail}"
        );
    }
}

#[cfg(test)]
mod clause_5_16 {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn state() -> AppState {
        crate::wired_state("antares-snapshots").await
    }

    /// A Snapshot left `preparing` by a previous life of a single-process
    /// broker is finished as a failure at start; a finished one is kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_snapshot_left_preparing_is_failed_at_start() {
        let st = state().await;
        let t = TenantId::default();
        for (id, status) in [
            ("urn:ngsi-ld:Snapshot:left", "preparing"),
            ("urn:ngsi-ld:Snapshot:done", "success"),
        ] {
            st.store
                .create(
                    &t,
                    Kind::Snapshot,
                    id,
                    json!({"id": id, "type": "Snapshot", "snapshotStatus": status,
                           "expiresAt": "2999-01-01T00:00:00Z"}),
                )
                .await
                .expect("seed");
        }
        assert_eq!(fail_unfinished_snapshots(&st).await, 1);
        let status = |id: &'static str| {
            let st = st.clone();
            let t = t.clone();
            async move {
                st.store
                    .get(&t, Kind::Snapshot, id)
                    .await
                    .expect("get")
                    .expect("doc")["snapshotStatus"]
                    .clone()
            }
        };
        assert_eq!(status("urn:ngsi-ld:Snapshot:left").await, json!("failure"));
        assert_eq!(status("urn:ngsi-ld:Snapshot:done").await, json!("success"));
    }

    /// 5.16 with RFC 9110 §9.2.1: reading an expired Snapshot must not
    /// write. The meta row survives the read; the sweep is what frees it,
    /// its reverse-index entry and the synthetic tenant's data.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_snapshot_is_refused_by_a_read_that_writes_nothing() {
        let st = state().await;
        let t = TenantId::default();
        let id = "urn:ngsi-ld:Snapshot:stale";
        let synth = "snap-default-stale";
        st.store
            .create(
                &t,
                Kind::Snapshot,
                id,
                json!({"id": id, "type": "Snapshot", "__tenant": synth,
                       "expiresAt": "2000-01-01T00:00:00Z"}),
            )
            .await
            .expect("seed");
        let idx = TenantId::new_internal("snap-index").expect("index tenant");
        st.store
            .create(&idx, Kind::Snapshot, synth, json!({"id": synth}))
            .await
            .expect("seed index");

        assert!(
            snap_get(&st, &t, id).await.expect("read").is_none(),
            "5.16: not served"
        );
        assert!(
            st.store
                .get(&t, Kind::Snapshot, id)
                .await
                .expect("store")
                .is_some(),
            "the read deleted the meta: a GET must be safe (RFC 9110 9.2.1)"
        );

        assert_eq!(sweep_expired_snapshots(&st, &t).await, 1, "the sweep reaps");
        assert!(
            st.store
                .get(&t, Kind::Snapshot, id)
                .await
                .expect("store")
                .is_none(),
            "the sweep left the meta behind"
        );
        // The teardown runs behind the sweep: the copy is dropped first and
        // the entry that names it last, so a broker that stops in the middle
        // leaves a pointer to data that is still there.
        for _ in 0..100 {
            if st
                .store
                .get(&idx, Kind::Snapshot, synth)
                .await
                .expect("store")
                .is_none()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the sweep left the reverse-index entry behind");
    }

    /// The sweep takes the expiry and nothing else: a live Snapshot and the
    /// reverse-index markers that share its storage both survive.
    #[tokio::test]
    async fn the_sweep_keeps_a_live_snapshot_and_the_index_markers() {
        let st = state().await;
        let t = TenantId::default();
        let live = "urn:ngsi-ld:Snapshot:live";
        st.store
            .create(
                &t,
                Kind::Snapshot,
                live,
                json!({"id": live, "type": "Snapshot",
                       "expiresAt": "2999-01-01T00:00:00Z"}),
            )
            .await
            .expect("seed");
        // a marker doc: same Kind, not a Snapshot, and long past any expiry
        st.store
            .create(
                &t,
                Kind::Snapshot,
                "snap-default-marker",
                json!({"id": "snap-default-marker", "expiresAt": "2000-01-01T00:00:00Z"}),
            )
            .await
            .expect("seed marker");

        assert_eq!(sweep_expired_snapshots(&st, &t).await, 0);
        assert!(
            snap_get(&st, &t, live).await.expect("read").is_some(),
            "live one survives"
        );
        assert!(
            st.store
                .get(&t, Kind::Snapshot, "snap-default-marker")
                .await
                .expect("store")
                .is_some(),
            "the sweep took a reverse-index marker for a Snapshot"
        );
    }

    /// One request through the full router — the 6.3.22 middleware included.
    async fn send(
        st: &AppState,
        method: &str,
        path: &str,
        body: Option<(&str, String)>,
        extra: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some((ct, payload)) => b
                .header("Content-Type", ct)
                .header("Content-Length", payload.len())
                .body(Body::from(payload)),
            None => b.body(Body::empty()),
        }
        .expect("request");
        let res = crate::router(st.clone())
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

    /// 5.16.4.4 modifies the Snapshot "as mandated by clause 5.5.8": a
    /// member whose value is an NGSI-LD Null (JSON null or
    /// "urn:ngsi-ld:null") is removed, and 6.3.4 lets a PATCH name its body
    /// application/merge-patch+json. The type checks refused the null with
    /// 400, the literal "urn:ngsi-ld:null" was stored as the endpoint, and a
    /// merge-patch body was 415.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_4_4_an_ngsi_ld_null_removes_a_member() {
        let st = state().await;
        let snap = json!({"type": "Snapshot", "endpoint": "http://127.0.0.1:9/n",
            "snapshotPriority": 3, "snapshotLifetime": "PT1H",
            "receiverInfo": [{"key": "X-A", "value": "1"}],
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]});
        let (status, headers, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &snap).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{b}");
        let loc = header(&headers, "Location").expect("Location").to_owned();
        let patch = json!({"endpoint": null, "receiverInfo": "urn:ngsi-ld:null",
            "snapshotPriority": null, "snapshotLifetime": "urn:ngsi-ld:null"});
        let (status, _, body) = send(
            &st,
            "PATCH",
            &loc,
            Some(("application/merge-patch+json", patch.to_string())),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for k in ["endpoint", "receiverInfo", "snapshotLifetime"] {
            assert!(body.get(k).is_none(), "{k} not removed: {body}");
        }
        assert_eq!(body["snapshotPriority"], 5, "the default priority: {body}");
        // a null where no update removes it stays a wrong type
        let mut bad = snap.clone();
        bad["endpoint"] = Value::Null;
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
    }

    /// 5.16.6 notifies by HTTP POST: an endpoint written `http:user:pass@host`
    /// (no `//`) is refused on create and on update, without the credential
    /// in the answer; stored, its userinfo would be neither masked nor sealed
    /// and reqwest would still send it.
    #[tokio::test]
    async fn an_endpoint_without_the_double_slash_is_refused_unechoed() {
        let st = state().await;
        let uri = "http:hook:pa55word@localhost:1/n";
        let snap = json!({"type": "Snapshot", "endpoint": uri,
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]});
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &snap).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
        assert!(
            !b.to_string().contains("pa55word"),
            "the credential was echoed"
        );
        let ok = json!({"type": "Snapshot",
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]});
        let (status, headers, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &ok).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{b}");
        let loc = header(&headers, "Location").expect("Location").to_owned();
        let (status, _, b) = send(
            &st,
            "PATCH",
            &loc,
            Some(("application/json", json!({"endpoint": uri}).to_string())),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
        assert!(
            !b.to_string().contains("pa55word"),
            "the credential was echoed"
        );
    }

    async fn post_json(st: &AppState, path: &str, doc: &Value) -> (StatusCode, HeaderMap, Value) {
        send(
            st,
            "POST",
            path,
            Some(("application/json", doc.to_string())),
            &[],
        )
        .await
    }

    fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
        h.get(name).and_then(|v| v.to_str().ok())
    }

    /// Create a snapshot over every Vehicle and wait for the background fill.
    async fn snapshot_over_vehicles(st: &AppState) -> String {
        let doc = json!({"type": "Snapshot",
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]});
        let (status, headers, body) = post_json(st, "/ngsi-ld/v1/snapshots", &doc).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let loc = header(&headers, "Location").expect("Location").to_owned();
        for _ in 0..200 {
            let (_, _, b) = send(st, "GET", &loc, None, &[]).await;
            if b["snapshotStatus"] != "preparing" {
                return b["id"].as_str().expect("snapshot id").to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("snapshot never left preparing");
    }

    async fn stored(st: &AppState, id: &str) -> Value {
        st.store
            .get(&TenantId::default(), Kind::Snapshot, id)
            .await
            .ok()
            .flatten()
            .expect("snapshot document")
    }

    /// 6.3.22: the Snapshot API's own resources are never snapshot-scoped —
    /// but that exemption is the /snapshots RESOURCE, not any path in which
    /// the word occurs. An Entity attribute named "snapshots" stays scoped
    /// to the frozen copy, so the live entity is untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_6_3_22_scope_guard_matches_only_the_snapshot_resource() {
        let st = state().await;
        let ent = json!({"id": "urn:ngsi-ld:Vehicle:g1", "type": "Vehicle",
            "snapshots": {"type": "Property", "value": 3}});
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/entities", &ent).await;
        assert_eq!(status, StatusCode::CREATED, "{b}");
        let sid = snapshot_over_vehicles(&st).await;

        let (status, headers, b) = send(
            &st,
            "DELETE",
            "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:g1/attrs/snapshots",
            None,
            &[("NGSILD-Snapshot", sid.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{b}");
        assert_eq!(header(&headers, "NGSILD-Snapshot"), Some(sid.as_str()));

        let (status, _, live) = send(
            &st,
            "GET",
            "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:g1",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{live}");
        assert!(
            live.get("snapshots").is_some(),
            "a snapshot-scoped request deleted the LIVE attribute: {live}"
        );
        let (_, _, frozen) = send(
            &st,
            "GET",
            "/ngsi-ld/v1/entities/urn:ngsi-ld:Vehicle:g1",
            None,
            &[("NGSILD-Snapshot", sid.as_str())],
        )
        .await;
        assert!(
            frozen.get("snapshots").is_none(),
            "the frozen copy still carries the deleted attribute: {frozen}"
        );
    }

    /// 6.3.22: "If the HTTP header NGSILD-Snapshot is present in the HTTP
    /// request, it shall also be present in HTTP response" — on the
    /// unscoped Snapshot resources and on the error exits as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_6_3_22_header_is_echoed_on_every_exit() {
        let st = state().await;
        let sid = snapshot_over_vehicles(&st).await;
        let (status, headers, b) = send(
            &st,
            "GET",
            &format!("/ngsi-ld/v1/snapshots/{sid}"),
            None,
            &[("NGSILD-Snapshot", sid.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{b}");
        assert_eq!(header(&headers, "NGSILD-Snapshot"), Some(sid.as_str()));

        let unknown = "urn:ngsi-ld:Snapshot:nope";
        let (status, headers, b) = send(
            &st,
            "GET",
            "/ngsi-ld/v1/entities?type=Vehicle",
            None,
            &[("NGSILD-Snapshot", unknown)],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{b}");
        assert_eq!(header(&headers, "NGSILD-Snapshot"), Some(unknown));
        assert!(
            !b.to_string().contains("snap-"),
            "the synthetic tenant leaked to the client: {b}"
        );
    }

    /// 5.16.1.4: "If the NGSI-LD endpoint already knows about this Snapshot,
    /// as there is an existing Snapshot whose id (URI) is equivalent, an
    /// error of type AlreadyExists shall be raised" — and the rejected
    /// create must not have replaced the existing snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_1_4_duplicate_id_is_already_exists() {
        let st = state().await;
        let mut doc = json!({"id": "urn:ngsi-ld:Snapshot:dup", "type": "Snapshot",
            "snapshotPriority": 3,
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]});
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &doc).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{b}");
        doc["snapshotPriority"] = json!(9);
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &doc).await;
        assert_eq!(status, StatusCode::CONFLICT, "{b}");
        assert!(
            b["type"]
                .as_str()
                .unwrap_or_default()
                .ends_with("AlreadyExists"),
            "{b}"
        );
        let (_, _, got) = send(
            &st,
            "GET",
            "/ngsi-ld/v1/snapshots/urn:ngsi-ld:Snapshot:dup",
            None,
            &[],
        )
        .await;
        assert_eq!(
            got["snapshotPriority"], 3,
            "the rejected create overwrote the existing snapshot: {got}"
        );
        assert!(
            got.get("__tenant").is_none(),
            "internal member served to the client: {got}"
        );
    }

    /// 6.3.5 (5.16.4.4 → 5.5.4): snapshot bodies obey the @context rules —
    /// application/json with a body @context is BadRequestData,
    /// application/ld+json without one is BadRequestData, any other media
    /// type is a bare 415, and @context is never stored in the snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_6_3_5_snapshot_bodies_follow_the_context_rules() {
        let st = state().await;
        let core = "https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v1.9.jsonld";
        let plain = json!({"type": "Snapshot",
            "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]});
        let mut with_ctx = plain.clone();
        with_ctx["@context"] = json!(core);

        for (ct, doc) in [
            ("application/json", &with_ctx),
            ("application/ld+json", &plain),
        ] {
            let (status, _, b) = send(
                &st,
                "POST",
                "/ngsi-ld/v1/snapshots",
                Some((ct, doc.to_string())),
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{ct}: {b}");
        }
        let (status, _, _) = send(
            &st,
            "POST",
            "/ngsi-ld/v1/snapshots",
            Some(("text/plain", plain.to_string())),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

        let (status, headers, b) = send(
            &st,
            "POST",
            "/ngsi-ld/v1/snapshots",
            Some(("application/ld+json", with_ctx.to_string())),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{b}");
        let loc = header(&headers, "Location").expect("Location").to_owned();
        let (_, _, got) = send(&st, "GET", &loc, None, &[]).await;
        assert!(
            got.get("@context").is_none(),
            "@context stored as a snapshot member: {got}"
        );
        let patch = json!({"snapshotPriority": 7, "@context": core});
        let (status, _, b) = send(
            &st,
            "PATCH",
            &loc,
            Some(("application/json", patch.to_string())),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
    }

    /// 5.5.6: "When a query operation is producing so many results that can
    /// potentially exhaust client or server resources … implementations
    /// shall raise an error of type TooManyResults." A fill copies its
    /// results, so the ceiling is enforced before anything is copied.
    /// 5.5.6 and a temporal fill page larger than the broker buffers
    /// for one request is TooManyResults, not held whole in memory.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_5_6_fill_stops_at_the_answer_byte_bound() {
        let mut st = state().await;
        let ent = json!({"id": "urn:ngsi-ld:Vehicle:big", "type": "Vehicle",
            "speed": {"type": "Property", "value": 80}});
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/entities", &ent).await;
        assert_eq!(status, StatusCode::CREATED, "{b}");
        st.max_answer_bytes = 16;
        let doc = json!({"type": "Snapshot",
            "snapshotTemporalQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}],
                "temporalQ": {"timerel": "after", "timeAt": "2000-01-01T00:00:00Z",
                    "timeproperty": "createdAt"}}]});
        let (status, headers, body) = post_json(&st, "/ngsi-ld/v1/snapshots", &doc).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let loc = header(&headers, "Location").expect("Location").to_owned();
        let mut ready = Value::Null;
        for _ in 0..200 {
            let (_, _, b) = send(&st, "GET", &loc, None, &[]).await;
            if b["snapshotStatus"] != "preparing" {
                ready = b;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(ready["snapshotStatus"], "failure", "{ready}");
        let detail = ready["snapshotTemporalQueriesDetails"][0]["problemDetails"].clone();
        assert!(
            detail["type"]
                .as_str()
                .unwrap_or_default()
                .ends_with("TooManyResults"),
            "{ready}"
        );
        assert_eq!(detail["detail"], crate::bounds::ANSWER_TOO_LARGE, "{ready}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_5_6_fill_stops_at_the_result_ceiling() {
        let mut st = state().await;
        st.max_limit = 1;
        st.default_limit = 1;
        for i in 0..=fill_cap(&st) {
            let ent = json!({"id": format!("urn:ngsi-ld:Vehicle:c{i}"), "type": "Vehicle"});
            let (status, _, b) = post_json(&st, "/ngsi-ld/v1/entities", &ent).await;
            assert_eq!(status, StatusCode::CREATED, "{b}");
        }
        let sid = snapshot_over_vehicles(&st).await;
        let ready = stored(&st, &sid).await;
        assert_eq!(ready["snapshotStatus"], "failure", "{ready}");
        let detail = &ready["snapshotQueriesDetails"][0];
        assert_eq!(detail["resultStatus"], "failure", "{ready}");
        assert!(
            detail["problemDetails"]["type"]
                .as_str()
                .unwrap_or_default()
                .ends_with("TooManyResults"),
            "{detail}"
        );
        let (status, _, list) = send(
            &st,
            "GET",
            "/ngsi-ld/v1/entities?type=Vehicle&limit=1",
            None,
            &[("NGSILD-Snapshot", sid.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(
            list,
            json!([]),
            "the oversized result set was copied into the snapshot anyway"
        );
    }

    /// 5.16.1.4 + 5.5.15: the filled copy is reachable only through its
    /// snapshot document, so a fill whose snapshot has been deleted (or
    /// evicted) stops and frees what it already copied.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_1_4_fill_stops_and_reaps_when_its_snapshot_is_gone() {
        let st = state().await;
        let tenant = TenantId::default();
        let orphan = TenantId::new_internal("snap-reap-test").expect("tenant");
        let _ = st
            .store
            .create(
                &orphan,
                Kind::Entity,
                "urn:ngsi-ld:Vehicle:r1",
                json!({"id": "urn:ngsi-ld:Vehicle:r1"}),
            )
            .await;
        assert!(
            fill_cancelled(&st, &tenant, "urn:ngsi-ld:Snapshot:gone", &orphan).await,
            "a fill kept running after its snapshot was deleted"
        );
        assert!(
            st.store
                .list(&orphan, Kind::Entity)
                .await
                .unwrap_or_default()
                .is_empty(),
            "the orphaned copy outlived its snapshot"
        );

        let sid = snapshot_over_vehicles(&st).await;
        let synth = synth_tenant(&stored(&st, &sid).await).expect("__tenant");
        let _ = st
            .store
            .create(
                &synth,
                Kind::Entity,
                "urn:ngsi-ld:Vehicle:r2",
                json!({"id": "urn:ngsi-ld:Vehicle:r2"}),
            )
            .await;
        assert!(
            !fill_cancelled(&st, &tenant, &sid, &synth).await,
            "a live snapshot must not cancel its own fill"
        );
        assert_eq!(
            st.store
                .list(&synth, Kind::Entity)
                .await
                .unwrap_or_default()
                .len(),
            1,
            "a live snapshot's copy was reaped"
        );
    }

    /// 5.16.5.4 + 5.5.15: deleting a snapshot frees the whole isolated copy,
    /// including the subscriptions created through the 6.3.22 header — no
    /// client can reach them afterwards, so nothing may keep firing.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_5_delete_frees_the_whole_snapshot_copy() {
        let st = state().await;
        let sid = snapshot_over_vehicles(&st).await;
        let synth = synth_tenant(&stored(&st, &sid).await).expect("__tenant");
        let sub = json!({"type": "Subscription", "entities": [{"type": "Vehicle"}],
            "notification": {"endpoint": {"uri": "http://127.0.0.1:9/none"}}});
        let (status, _, b) = send(
            &st,
            "POST",
            "/ngsi-ld/v1/subscriptions",
            Some(("application/json", sub.to_string())),
            &[("NGSILD-Snapshot", sid.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{b}");
        assert!(
            !st.store
                .list(&synth, Kind::Subscription)
                .await
                .unwrap_or_default()
                .is_empty(),
            "the scoped subscription did not land in the snapshot copy"
        );

        let (status, _, _) = send(
            &st,
            "DELETE",
            &format!("/ngsi-ld/v1/snapshots/{sid}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        for _ in 0..100 {
            let left = st
                .store
                .list(&synth, Kind::Subscription)
                .await
                .unwrap_or_default()
                .len();
            if left == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("a snapshot-scoped subscription outlived its snapshot");
    }

    /// 5.2.41 Table 5.2.41-1: the snapshot id "cannot be later modified in
    /// update operations" — whatever JSON type the client sends it as.
    #[test]
    fn clause_5_16_4_4_id_cannot_be_modified() {
        assert!(validate(&json!({"id": "urn:ngsi-ld:Snapshot:1"}), Mode::Update).is_err());
        assert!(
            validate(&json!({"id": 5}), Mode::Update).is_err(),
            "a non-string id escaped the 5.2.41 restriction"
        );
        assert!(validate(&json!({"snapshotPriority": 7}), Mode::Update).is_ok());
    }

    /// 5.16.1.4: expiresAt is set "taking into account the snapshotLifetime
    /// requested, but applying the configured limit of the NGSI-LD system";
    /// a malformed duration is BadRequestData, and a snapshot past its
    /// expiresAt is gone together with its copy.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_1_4_lifetime_is_clamped_and_expiry_removes_the_snapshot() {
        let mut o = Map::new();
        o.insert("snapshotLifetime".into(), json!("P10Y"));
        let exp = chrono::DateTime::parse_from_rfc3339(&expires_at(&o).expect("expiresAt"))
            .expect("rfc3339")
            .with_timezone(&chrono::Utc);
        let limit = chrono::Utc::now() + chrono::Duration::seconds(MAX_LIFETIME_SECS);
        assert!(exp <= limit, "the configured limit was not applied: {exp}");
        assert!(
            exp > chrono::Utc::now() + chrono::Duration::days(6),
            "the suggested lifetime was ignored: {exp}"
        );
        assert!(validate(
            &json!({"type": "Snapshot", "snapshotLifetime": "tomorrow",
                "snapshotQueries": [{"type": "Query", "entities": [{"type": "Vehicle"}]}]}),
            Mode::Create
        )
        .is_err());

        let st = state().await;
        let sid = snapshot_over_vehicles(&st).await;
        let synth = synth_tenant(&stored(&st, &sid).await).expect("__tenant");
        let _ = st
            .store
            .create(
                &synth,
                Kind::Entity,
                "urn:ngsi-ld:Vehicle:e1",
                json!({"id": "urn:ngsi-ld:Vehicle:e1"}),
            )
            .await;
        let _ = st
            .store
            .mutate(&TenantId::default(), Kind::Snapshot, &sid, |d| {
                if let Some(o) = d.as_object_mut() {
                    o.insert("expiresAt".into(), json!("2000-01-01T00:00:00.000Z"));
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        let (status, _, b) = send(
            &st,
            "GET",
            &format!("/ngsi-ld/v1/snapshots/{sid}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an expired snapshot: {b}");
        assert!(
            !st.store
                .list(&synth, Kind::Entity)
                .await
                .unwrap_or_default()
                .is_empty(),
            "the GET freed the copy: reading must not write"
        );
        // The sweep is what frees it, and the purge it starts is background.
        assert_eq!(
            sweep_expired_snapshots(&st, &TenantId::default()).await,
            1,
            "the sweep did not reap the expired snapshot"
        );
        for _ in 0..100 {
            if st
                .store
                .list(&synth, Kind::Entity)
                .await
                .unwrap_or_default()
                .is_empty()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the copy of an expired snapshot was not freed");
    }

    const DEF: &str = "https://uri.etsi.org/ngsi-ld/default-context/";

    /// A Snapshot document held directly, with its synthetic tenant.
    async fn seeded_snapshot(st: &AppState, id: &str, status: &str) -> TenantId {
        let synth = format!("snap-default-{}", id.rsplit(':').next().unwrap_or("x"));
        st.store
            .create(
                &TenantId::default(),
                Kind::Snapshot,
                id,
                json!({"id": id, "type": "Snapshot", "__tenant": synth,
                       "snapshotStatus": status, "expiresAt": "2999-01-01T00:00:00Z"}),
            )
            .await
            .expect("seed snapshot");
        synth_tenant(&stored(st, id).await).expect("__tenant")
    }

    async fn vehicle_in(st: &AppState, t: &TenantId, n: usize) {
        let id = format!("urn:ngsi-ld:Vehicle:c{n}");
        st.store
            .create(
                t,
                Kind::Entity,
                &id,
                json!({"id": id, "type": format!("{DEF}Vehicle")}),
            )
            .await
            .expect("seed entity");
    }

    /// POST .../clone and the clone's id.
    async fn clone_of(st: &AppState, sid: &str) -> String {
        let (status, headers, body) = send(
            st,
            "POST",
            &format!("/ngsi-ld/v1/snapshots/{sid}/clone"),
            Some(("application/json", String::new())),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let loc = header(&headers, "Location").expect("Location");
        loc.rsplit('/').next().expect("clone id").to_owned()
    }

    async fn settled(st: &AppState, id: &str) -> Value {
        for _ in 0..200 {
            let meta = stored(st, id).await;
            if meta["snapshotStatus"] != "preparing" {
                return meta;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("snapshot {id} never left preparing");
    }

    /// 5.16.2.4: the clone holds the source's whole Temporal
    /// Evolution, never the one-instance stub its own Entity copy recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_2_4_clone_copies_every_temporal_instance() {
        let st = state().await;
        let sid = "urn:ngsi-ld:Snapshot:tsrc";
        let from = seeded_snapshot(&st, sid, "success").await;
        let eid = "urn:ngsi-ld:Vehicle:c0";
        let insts: Vec<Value> = (1..=5)
            .map(|d| {
                json!({"type": "Property", "value": d,
                            "observedAt": format!("2026-01-0{d}T00:00:00Z")})
            })
            .collect();
        st.temporal
            .upsert(
                &from,
                eid,
                json!({"id": eid, "type": format!("{DEF}Vehicle"),
                                        format!("{DEF}speed"): insts.clone()}),
            )
            .await
            .expect("seed evolution");
        vehicle_in(&st, &from, 0).await;
        let cid = clone_of(&st, sid).await;
        assert_eq!(settled(&st, &cid).await["snapshotStatus"], "success");
        let to = synth_tenant(&stored(&st, &cid).await).expect("__tenant");
        let doc = st
            .temporal
            .get(&to, eid)
            .await
            .expect("store")
            .expect("evolution");
        assert_eq!(
            doc[format!("{DEF}speed")].as_array().map(Vec::len),
            Some(5),
            "the clone kept a stub: {doc}"
        );
        // the stub the 5.6.11 hook leaves when it records the Entity copy
        let stubbed = TenantId::new_internal("snap-default-stubbed").expect("tenant");
        st.temporal
            .upsert(
                &stubbed,
                eid,
                json!({"id": eid, format!("{DEF}speed"): [insts.first().cloned().expect("an instance")]}),
            )
            .await
            .expect("seed stub");
        copy_snapshot_data(&st, &from, &stubbed, fill_cap(&st))
            .await
            .expect("copy");
        let doc = st
            .temporal
            .get(&stubbed, eid)
            .await
            .expect("store")
            .expect("evolution");
        assert_eq!(
            doc[format!("{DEF}speed")].as_array().map(Vec::len),
            Some(5),
            "the copy kept the hook's stub: {doc}"
        );
    }

    /// 5.16.2.4: a clone of a source still preparing waits for
    /// the source's fill and copies what it ends with; a source that fails
    /// fails the clone.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_2_4_clone_waits_for_a_preparing_source() {
        let st = state().await;
        let sid = "urn:ngsi-ld:Snapshot:psrc";
        let from = seeded_snapshot(&st, sid, "preparing").await;
        vehicle_in(&st, &from, 1).await;
        let cid = clone_of(&st, sid).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(stored(&st, &cid).await["snapshotStatus"], "preparing");
        vehicle_in(&st, &from, 2).await;
        let _ = st
            .store
            .mutate(&TenantId::default(), Kind::Snapshot, sid, |d| {
                d["snapshotStatus"] = json!("success");
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        assert_eq!(settled(&st, &cid).await["snapshotStatus"], "success");
        let to = synth_tenant(&stored(&st, &cid).await).expect("__tenant");
        assert_eq!(
            st.store.list(&to, Kind::Entity).await.expect("list").len(),
            2
        );

        let fid = "urn:ngsi-ld:Snapshot:fsrc";
        seeded_snapshot(&st, fid, "failure").await;
        let cid = clone_of(&st, fid).await;
        assert_eq!(settled(&st, &cid).await["snapshotStatus"], "failure");
    }

    /// A clone waiting on a source that stays `preparing` backs off: the
    /// looks start at the poll period and level off at the ceiling, so a
    /// source whose fill died costs a bounded rate of reads until it expires.
    #[test]
    fn a_clone_waiting_on_its_source_backs_off_to_a_ceiling() {
        assert_eq!(clone_poll_ms(0), CLONE_POLL_MS);
        assert_eq!(clone_poll_ms(1), 2 * CLONE_POLL_MS);
        assert!((0..40).map(clone_poll_ms).all(|w| w <= CLONE_POLL_MAX_MS));
        assert_eq!(clone_poll_ms(u32::MAX), CLONE_POLL_MAX_MS);
        // a day of waiting is a few tens of thousands of looks, not 1.7 million
        let mut waited = 0u64;
        let mut looks = 0u32;
        while waited < 86_400_000 {
            waited += u64::from(clone_poll_ms(looks));
            looks += 1;
        }
        assert!(looks < 20_000, "{looks}");
    }

    /// 5.5.6: a clone stops at the fill ceiling of its own
    /// broker, whatever the source was filled under.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_5_6_clone_stops_at_the_result_ceiling() {
        let mut st = state().await;
        st.max_limit = 1;
        let sid = "urn:ngsi-ld:Snapshot:big";
        let from = seeded_snapshot(&st, sid, "success").await;
        for n in 0..=fill_cap(&st) {
            vehicle_in(&st, &from, n).await;
        }
        let cid = clone_of(&st, sid).await;
        assert_eq!(settled(&st, &cid).await["snapshotStatus"], "failure");
    }

    /// 5.16.4.4: a fill finishing with a document it read
    /// before an Update Snapshot keeps the update's expiresAt, and the
    /// update keeps the fill's status.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_4_4_finish_and_update_keep_each_others_members() {
        let st = state().await;
        let t = TenantId::default();
        let sid = "urn:ngsi-ld:Snapshot:race";
        seeded_snapshot(&st, sid, "preparing").await;
        let mut read_by_fill = snap_get(&st, &t, sid).await.expect("read").expect("meta");
        let (status, _, b) = send(
            &st,
            "PATCH",
            &format!("/ngsi-ld/v1/snapshots/{sid}"),
            Some((
                "application/json",
                json!({"snapshotLifetime": "PT1H"}).to_string(),
            )),
            &[],
        )
        .await;
        assert!(status.is_success(), "{status} {b}");
        let updated = stored(&st, sid).await["expiresAt"].clone();
        assert_ne!(updated, json!("2999-01-01T00:00:00Z"));
        read_by_fill["snapshotStatus"] = json!("success");
        snap_put(&st, &t, &read_by_fill, FINISH_MEMBERS).await;
        let meta = stored(&st, sid).await;
        assert_eq!(
            meta["expiresAt"], updated,
            "the fill wrote back a stale expiresAt"
        );
        assert_eq!(meta["snapshotStatus"], "success");
    }

    /// 5.16.1.4: a temporal snapshot query's attrs and window
    /// bound what the snapshot holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn clause_5_16_1_4_temporal_copy_keeps_the_query_attrs_and_window() {
        let st = state().await;
        let eid = "urn:ngsi-ld:Vehicle:tq";
        let inst = |v: i64, d: u8| {
            json!({"type": "Property", "value": v,
                                          "observedAt": format!("2026-01-0{d}T00:00:00Z")})
        };
        let ent = json!({"id": eid, "type": "Vehicle",
            "a": [inst(1, 1), inst(2, 3), inst(3, 5)], "b": [inst(9, 3)]});
        let (status, _, b) = post_json(&st, "/ngsi-ld/v1/temporal/entities", &ent).await;
        assert!(status.is_success(), "{status} {b}");
        let doc = json!({"type": "Snapshot", "snapshotTemporalQueries": [{
            "type": "Query", "entities": [{"type": "Vehicle"}], "attrs": ["a"],
            "temporalQ": {"timerel": "between", "timeAt": "2026-01-02T00:00:00Z",
                          "endTimeAt": "2026-01-04T00:00:00Z"}}]});
        let (status, headers, b) = post_json(&st, "/ngsi-ld/v1/snapshots", &doc).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{b}");
        let sid = header(&headers, "Location")
            .and_then(|l| l.rsplit('/').next())
            .expect("id")
            .to_owned();
        assert_eq!(settled(&st, &sid).await["snapshotStatus"], "success");
        let synth = synth_tenant(&stored(&st, &sid).await).expect("__tenant");
        let held = st
            .temporal
            .get(&synth, eid)
            .await
            .expect("store")
            .expect("copy");
        assert!(
            held.get(format!("{DEF}b")).is_none(),
            "b is outside attrs: {held}"
        );
        assert_eq!(
            held[format!("{DEF}a")].as_array().map(Vec::len),
            Some(1),
            "instances outside the window: {held}"
        );
    }
}
