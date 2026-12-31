// SPDX-License-Identifier: EUPL-1.2
//! Attribute-level operations (5.6.2–5.6.5, 5.6.19; resources 6.6/6.7).

use crate::federation::path_segment;
use crate::negotiate::*;
use crate::policy::Condition;
use crate::state::{now_iso, AppState};
use antares_jsonld::{expand_entity, ExpandOpts};
use antares_model::{check_attr_name, NgsiError};
use antares_store::CurrentStateDriverExt;
use antares_store::Kind;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};
use std::collections::HashMap;

use crate::negotiate::CleanParams;

/// The fully qualified name of the Entity `scope` member (core @context).
/// The stored document keeps it under the short name, so the attribute
/// operations that address it (5.6.4.4, 5.6.5.4, 5.6.19.4) compare against
/// both spellings.
const SCOPE_IRI: &str = "https://uri.etsi.org/ngsi-ld/scope";

/// Outcome of a multi-attribute write: 204 when everything applied, else 207
/// with an UpdateResult (5.2.18).
fn update_result(
    tenant: &antares_model::TenantId,
    updated: Vec<String>,
    not_updated: Vec<(String, String)>,
) -> Response {
    if not_updated.is_empty() {
        return no_content(tenant);
    }
    // Attribute names are the expanded IRIs the write worked on (5.5.7);
    // the Entity core members keep their reserved names `type` and `scope`.
    let payload = serde_json::json!({
        "updated": updated,
        "notUpdated": not_updated
            .iter()
            .map(|(a, r)| serde_json::json!({
                "attributeName": a,
                "reason": r,
            }))
            .collect::<Vec<_>>(),
    });
    multi_status(payload, tenant)
}

// ---------- POST /entities/{id}/attrs/ — Append (5.6.3) ----------

pub async fn append_attrs(
    State(st): State<AppState>,
    Path(id): Path<String>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match append_attrs_inner(&st, &id, &params, &headers, &body).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

/// What separates 5.6.3 Append Attributes from 5.6.2 Update Attributes: the
/// body kind each accepts, whether NGSI-LD Null may appear in it (5.5.4:
/// only the update form carries deletions), and the operation name and
/// method a forward to a registered Context Source carries. Everything else
/// -- id and parameter validation, expansion, the registration plan, the
/// loop guard, which half is served locally, the multi-status assembly --
/// is one operation, written once in `write_attrs`.
struct AttrWrite {
    body_kind: BodyKind,
    allow_null: bool,
    op: &'static str,
    method: reqwest::Method,
    /// The clause the policy seam is asked about, since one function serves
    /// both of these operations.
    clause: &'static str,
}

const APPEND: AttrWrite = AttrWrite {
    body_kind: BodyKind::Standard,
    allow_null: false,
    op: "appendAttrs",
    method: reqwest::Method::POST,
    clause: "5.6.3",
};

const UPDATE: AttrWrite = AttrWrite {
    body_kind: BodyKind::MergePatch,
    allow_null: true,
    op: "updateEntity",
    method: reqwest::Method::PATCH,
    clause: "5.6.2",
};

/// Why an attribute write never reached the store. `Untouched` is not a
/// failure: 5.6.3.4 leaves an Attribute that may not be overwritten
/// "untouched", and a write that applied nothing modified nothing -- there is
/// no `modifiedAt` to move (4.8) and no change to hand to the store.
enum Unwritten {
    Failed(NgsiError),
    Untouched,
}

impl From<NgsiError> for Unwritten {
    fn from(e: NgsiError) -> Self {
        Self::Failed(e)
    }
}

/// One entity-level attribute write. `merge` is the clause's own algorithm
/// for the Entity Fragment's `scope` and its Attributes; the Entity Type
/// union above it is the same rule in both clauses ("added to the list of
/// Entity Type names of the target Entity").
async fn write_attrs(
    st: &AppState,
    id: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
    mode: &AttrWrite,
    merge: impl FnOnce(
            &mut Map<String, Value>,
            &Map<String, Value>,
            &str,
            &mut Vec<String>,
            &mut Vec<(String, String)>,
        ) + Send,
) -> ApiResult<Response> {
    let tenant = tenant_from(headers)?;
    antares_model::EntityId::new(id)?;
    check_params(params, &["options", "local", "type"])?;
    let parsed = parse_body(st, headers, body, mode.body_kind).await?;
    let obj = parsed.object(NgsiError::BadRequestData(
        "fragment must be a JSON object".into(),
    ))?;
    let fragment = expand_entity(
        obj,
        &parsed.ctx,
        ExpandOpts {
            fragment: true,
            allow_null: mode.allow_null,
            temporal: false,
            ..Default::default()
        },
    )?;
    let pre = crate::policy::pre_image(st, &tenant, id, Some(&fragment)).await?;
    let granted = gate!(
        st, &tenant, headers, mode.clause,
        ids: &[id],
        types: &pre.types,
        stored: pre.stored.as_ref(),
        attrs: &attr_iris_of(&fragment),
        body: Some(&fragment),
    )
    .await?;
    let cond = Condition::of(&granted);
    let (plan, all_attr_iris) =
        attr_fed_plan(st, &tenant, id, &fragment, &parsed.ctx, params, headers).await?;
    let regs = match plan {
        crate::federation::WritePlan::Answered(r) => return Ok(*r),
        crate::federation::WritePlan::Forward(regs) => regs,
    };
    Condition::unforwarded(cond.as_ref(), !regs.is_empty())?;
    let local_covered = proxies_cover_all(&regs, &all_attr_iris);
    let fragment = crate::federation::strip_covered_expanded(&fragment, &regs);
    let local_iris = attr_iris_of(&fragment);
    let ts = now_iso();
    let mut updated = Vec::new();
    let mut not_updated = Vec::new();
    // The Entity's change, judged and applied on the document it lands on:
    // inside the store's read-modify-write, or on a copy for a relay.
    let apply = |doc: &mut Value| {
        crate::history::restage(id);
        Condition::pre(cond.as_ref(), id, doc)?;
        // 5.6.2.4 / 5.6.3.4: the ?type selector narrows the target — a
        // mismatch means the entity is not known for this operation.
        if !matches_type_param(doc, params, &parsed.ctx) {
            return Err(NgsiError::ResourceNotFound(format!(
                "entity {id} does not match the type selector"
            ))
            .into());
        }
        let target = antares_store::stored_object(doc)?;
        let frag = antares_jsonld::expanded_object(&fragment)?;
        // 5.6.2.4 / 5.6.3.4: Entity Type names not yet in the target are
        // added to its list
        if let Some(new_types) = frag.get("type").and_then(Value::as_array) {
            let mut cur: Vec<Value> = target
                .get("type")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let known = cur.len();
            for t in new_types {
                if !cur.contains(t) {
                    cur.push(t.clone());
                }
            }
            if cur.len() > known {
                target.insert("type".into(), Value::Array(cur));
                updated.push("type".into());
            }
        }
        merge(target, frag, &ts, &mut updated, &mut not_updated);
        if updated.is_empty() {
            return Err(Unwritten::Untouched);
        }
        target.insert("modifiedAt".into(), Value::String(ts.clone()));
        Ok::<(), Unwritten>(())
    };
    let local_resp: Option<ApiResult<Response>> = if local_covered {
        None
    } else {
        let res = st.store.mutate(&tenant, Kind::Entity, id, apply).await?;
        crate::history::settle(id, matches!(res, Some(Ok(()))));
        Some(match res {
            None => Err(NgsiError::ResourceNotFound(format!("entity {id} not found")).into()),
            Some(Err(Unwritten::Failed(e))) => Err(e.into()),
            Some(Ok(())) | Some(Err(Unwritten::Untouched)) => {
                Ok(update_result(&tenant, updated.clone(), not_updated.clone()))
            }
        })
    };
    if regs.is_empty() {
        // the local half is skipped only while registrations cover the
        // attributes, so an empty list always leaves a local response
        return local_resp
            .unwrap_or_else(|| Err(NgsiError::InternalError("no local result".into()).into()));
    }
    let local_outcome = classify_local(&local_resp, false);
    let query = fwd_query(params, &["options", "type"]);
    let fed_parts = crate::federation::fed_attr_parts(
        st,
        headers,
        &tenant,
        &parsed.ctx,
        &regs,
        mode.op,
        mode.method.clone(),
        &format!("/entities/{}/attrs/", path_segment(id)),
        &query,
        Some(Value::Object(without_context_map(obj))),
        true,
    )
    .await;
    Ok(combine_attr_parts(
        &tenant,
        &all_attr_iris,
        &local_iris,
        local_outcome,
        updated,
        not_updated.into_iter().map(|(a, r)| (a, r, None)).collect(),
        &regs,
        &fed_parts,
    ))
}

/// 5.6.3.4 Append Attributes: an Attribute the target does not have is
/// appended; one it has is replaced datasetId-wise unless `noOverwrite` was
/// asked for, in which case it is reported in `notUpdated`.
async fn append_attrs_inner(
    st: &AppState,
    id: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<Response> {
    let no_overwrite = params
        .get("options")
        .is_some_and(|o| o.split(',').any(|s| s.trim() == "noOverwrite"));
    write_attrs(
        st,
        id,
        params,
        headers,
        body,
        &APPEND,
        |target, frag, ts, updated, not_updated| {
            // The Entity as a backfill names it.
            let shell = serde_json::json!({"id": target.get("id"), "type": target.get("type")});
            // appended scope: overwrite replaces; noOverwrite unions (010_07)
            if let Some(new_scope) = frag.get("scope") {
                if target.contains_key("scope") && no_overwrite {
                    let mut cur: Vec<Value> = target
                        .get("scope")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let known = cur.len();
                    for sc in new_scope.as_array().cloned().unwrap_or_default() {
                        if !cur.contains(&sc) {
                            cur.push(sc);
                        }
                    }
                    if cur.len() > known {
                        target.insert("scope".into(), Value::Array(cur));
                        updated.push("scope".into());
                    }
                } else {
                    target.insert("scope".into(), new_scope.clone());
                    updated.push("scope".into());
                }
            }
            // 4.22: an Entity member; noOverwrite keeps the one stored
            if let Some(v) = frag.get("expiresAt") {
                if no_overwrite && target.contains_key("expiresAt") {
                    not_updated.push((
                        "expiresAt".into(),
                        "expiresAt already set (noOverwrite)".into(),
                    ));
                } else {
                    crate::entities::set_expires_at(target, v);
                    updated.push("expiresAt".into());
                }
            }
            for (k, v) in frag {
                if antares_model::is_meta(k) {
                    continue;
                }
                let mut incoming = v.clone();
                crate::stamp::stamp_instances(&mut incoming, ts);
                match target.get_mut(k) {
                    None => {
                        target.insert(k.clone(), incoming);
                        updated.push(k.clone());
                    }
                    Some(existing) => {
                        let merged = merge_instance_sets(
                            existing,
                            &incoming,
                            no_overwrite,
                            Some((&shell, k)),
                        );
                        if merged {
                            updated.push(k.clone());
                        } else {
                            not_updated
                                .push((k.clone(), "attribute already exists (noOverwrite)".into()));
                        }
                    }
                }
            }
        },
    )
    .await
}

/// 5.6.2.4 Update Attributes: every Attribute of the Fragment is applied —
/// an unknown one is appended silently (011_01_03), an NGSI-LD Null deletes
/// the instance it matches (5.5.8), and an Attribute left with no instances
/// leaves the Entity.
async fn update_attrs_inner(
    st: &AppState,
    id: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<Response> {
    write_attrs(
        st,
        id,
        params,
        headers,
        body,
        &UPDATE,
        |target, frag, ts, updated, not_updated| {
            // The Entity as a backfill names it.
            let shell = serde_json::json!({"id": target.get("id"), "type": target.get("type")});
            // 5.6.2: scope updates only when the entity already has one
            if let Some(new_scope) = frag.get("scope") {
                if !target.contains_key("scope") {
                    not_updated.push(("scope".into(), "entity has no scope".into()));
                } else if antares_jsonld::is_ngsi_null_list(new_scope) {
                    // 5.5.12: the NGSI-LD Null removes the member, as on merge
                    target.remove("scope");
                    updated.push("scope".into());
                } else {
                    target.insert("scope".into(), new_scope.clone());
                    updated.push("scope".into());
                }
            }
            // 4.22: an Entity member, set or removed as merge sets it
            if let Some(v) = frag.get("expiresAt") {
                crate::entities::set_expires_at(target, v);
                updated.push("expiresAt".into());
            }
            for (k, v) in frag {
                if antares_model::is_meta(k) {
                    continue;
                }
                let mut incoming = v.clone();
                crate::stamp::stamp_instances(&mut incoming, ts);
                match target.get_mut(k) {
                    // 5.6.2 + 011_01_03: unknown attributes are appended silently
                    None => {
                        let live: Vec<Value> = incoming
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|i| !antares_jsonld::is_deletion_instance(i))
                            .collect();
                        if !live.is_empty() {
                            target.insert(k.clone(), Value::Array(live));
                        }
                        updated.push(k.clone());
                    }
                    Some(existing) => {
                        merge_instance_sets(existing, &incoming, false, Some((&shell, k)));
                        if existing.as_array().is_some_and(Vec::is_empty) {
                            target.remove(k);
                        }
                        updated.push(k.clone());
                    }
                }
            }
        },
    )
    .await
}

/// Shared federation plan for attribute writes: the matching non-aux
/// registrations, plus the touched attribute IRIs they were matched on.
async fn attr_fed_plan(
    st: &AppState,
    tenant: &antares_model::TenantId,
    id: &str,
    fragment: &Value,
    ctx: &antares_jsonld::Context,
    params: &HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Result<(crate::federation::WritePlan, Vec<String>), NgsiError> {
    let attr_iris = attr_iris_of(fragment);
    let plan = attr_fed_plan_iris(st, tenant, id, &attr_iris, ctx, params, headers).await?;
    Ok((plan, attr_iris))
}

async fn attr_fed_plan_iris(
    st: &AppState,
    tenant: &antares_model::TenantId,
    id: &str,
    attr_iris: &[String],
    ctx: &antares_jsonld::Context,
    params: &HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Result<crate::federation::WritePlan, NgsiError> {
    let spec = crate::registry::CsrSpec {
        ids: Some(vec![id.to_owned()]),
        attrs: (!attr_iris.is_empty()).then(|| attr_iris.to_vec()),
        ..Default::default()
    };
    crate::federation::write_plan(st, tenant, &spec, ctx, params, headers).await
}

/// The registrations an attribute-level operation has to consider, with the
/// 6.3.18 loop guard already applied. A returned response is the loop
/// chain's own answer (Table 6.3.18-2) and ends the operation before
/// anything local happens.
async fn attr_regs_or_loop(
    st: &AppState,
    tenant: &antares_model::TenantId,
    id: &str,
    attr_iri: &str,
    ctx: &antares_jsonld::Context,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<(Vec<crate::federation::FedReg>, Option<Response>), NgsiError> {
    Ok(
        match attr_fed_plan_iris(st, tenant, id, &[attr_iri.to_owned()], ctx, params, headers)
            .await?
        {
            crate::federation::WritePlan::Answered(r) => (Vec::new(), Some(*r)),
            crate::federation::WritePlan::Forward(regs) => (regs, None),
        },
    )
}

/// The local half of a distributed attribute write is skipped only when every
/// touched attribute is held by an exclusive/redirect registration (5.6.2.4
/// and siblings). The decision is taken AFTER 6.3.18 loop handling: a `Via`
/// chain naming this broker removes registrations from matching (Table
/// 6.3.18-2), and the operation then has to be served locally.
fn proxies_cover_all(regs: &[crate::federation::FedReg], attr_iris: &[String]) -> bool {
    !regs.is_empty()
        && !attr_iris.is_empty()
        && attr_iris
            .iter()
            .all(|a| regs.iter().any(|r| r.is_proxy() && r.covers_attr(a)))
}

/// The URL parameters that travel with a forwarded attribute operation.
/// `type` narrows the target Entity for the registered source exactly as it
/// does locally — 5.6.5.4 identifies the target by its "id (URI), and where
/// specified type", and the parameter is shall-support on each of these
/// resources (Tables 6.6.3.1-1, 6.6.3.2-1, 6.7.3.1-1, 6.7.3.2-1, 6.7.3.3-1).
/// `local` never travels: Table 6.3.18-1 scopes it to the receiving broker.
fn fwd_query(params: &HashMap<String, String>, keys: &[&str]) -> Vec<(String, String)> {
    keys.iter()
        .filter_map(|k| params.get(*k).map(|v| ((*k).to_owned(), v.clone())))
        .collect()
}

/// Attribute IRIs of an expanded fragment: every key but the Entity's own
/// members (5.2.4, [`antares_model::is_meta`]), so `expiresAt` (4.22) is no
/// Attribute name. A client `deletedAt` never reaches here: expansion drops
/// it (5.2.2 "shall ignore").
pub(crate) fn attr_iris_of(fragment: &Value) -> Vec<String> {
    fragment
        .as_object()
        .map(|o| {
            o.keys()
                .filter(|k| !antares_model::is_meta(k))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Fold the buffered local response into a `LocalOutcome` without losing the
/// ProblemDetails reason.
/// `held`: the Entity is here, so a 404 names the Attribute.
fn classify_local(resp: &Option<ApiResult<Response>>, held: bool) -> LocalOutcome {
    match resp {
        None => LocalOutcome::Skipped,
        Some(Ok(_)) => LocalOutcome::Ok,
        Some(Err(ApiError::Ngsi(e))) => {
            let pd = e.to_problem_details();
            if pd.status == 404 {
                LocalOutcome::NotFound(pd.detail, held)
            } else {
                LocalOutcome::Failed(pd.detail)
            }
        }
        Some(Err(_)) => LocalOutcome::Failed("local operation failed".into()),
    }
}

/// How the LOCAL half of a distributed /attrs operation ended.
enum LocalOutcome {
    /// proxies cover every touched attribute — no local write attempted
    Skipped,
    /// entity unknown locally, or (`true`) held without the addressed
    /// attribute
    NotFound(String, bool),
    /// local write failed for another reason
    Failed(String),
    Ok,
}

/// 6.3.17: a distributed /attrs operation answers 204, 404, or **207 with an
/// UpdateResult** (Tables 6.6.3.1-2, 6.6.3.2-2, 6.7.3.1-2, 6.7.3.2-2,
/// 6.7.3.3-2; 5.2.18 applies "regardless of whether local or distributed")
/// — never the batch {success, errors} shape. Per-registration failures are
/// listed per covered attribute with `registrationId` (5.2.19).
#[allow(clippy::too_many_arguments)] // one param per input of the 6.3.17 answer
fn combine_attr_parts(
    tenant: &antares_model::TenantId,
    attr_iris: &[String],
    local_iris: &[String],
    local: LocalOutcome,
    mut updated: Vec<String>,
    mut not_updated: Vec<(String, String, Option<String>)>,
    regs: &[crate::federation::FedReg],
    fed_parts: &[crate::federation::Part],
) -> Response {
    if let LocalOutcome::Failed(d) = &local {
        for a in local_iris {
            not_updated.push((a.clone(), d.clone(), None));
        }
    }
    let mut any_fed_ok = false;
    for (reg, part) in regs.iter().zip(fed_parts) {
        // status 0: inclusive registration skipped for lack of operation
        // support (5.6.2.4) — neither a success nor a failure branch.
        if part.status == 0 {
            continue;
        }
        let covered: Vec<&String> = attr_iris.iter().filter(|a| reg.covers_attr(a)).collect();
        // 5.2.18: a source's own 207 UpdateResult names what it "appended
        // or updated"; only the Attributes this registration covers count
        // (4.3.6.1), each listed once.
        if let Some(u) = &part.update {
            for a in covered {
                if u.updated.contains(a) {
                    any_fed_ok = true;
                    if !updated.contains(a) {
                        updated.push(a.clone());
                    }
                } else {
                    let reason = u
                        .not_updated
                        .iter()
                        .find(|(n, _)| n == a)
                        .map_or_else(|| part.detail.clone(), |(_, r)| r.clone());
                    not_updated.push((a.clone(), reason, Some(reg.reg_id.clone())));
                }
            }
            continue;
        }
        if part.ok() {
            any_fed_ok = true;
            for a in covered {
                if !updated.iter().any(|u| u == a.as_str()) {
                    updated.push(a.clone());
                }
            }
        } else {
            for a in covered {
                not_updated.push((a.clone(), part.detail.clone(), Some(reg.reg_id.clone())));
            }
        }
    }
    // An Entity this broker does not hold is no failure of an Attribute a
    // source wrote: a matching registration is enough (TS 104 175 10.2.3.4).
    // One held here without the Attribute is a partial success (10.2.11.4).
    if let LocalOutcome::NotFound(d, held) = &local {
        for a in local_iris.iter().filter(|a| *held || !updated.contains(a)) {
            not_updated.push((a.clone(), d.clone(), None));
        }
    }
    // 6.3.17: "In the case of an exclusive or redirect registration, where
    // all of the data is held outside of the Context Broker and held in a
    // single registered source ... 508 Loop Detected" — a proxy part's loop
    // verdict passes through instead of dissolving into 207/404.
    if updated.is_empty()
        && !any_fed_ok
        && !matches!(local, LocalOutcome::Ok)
        && regs
            .iter()
            .zip(fed_parts)
            .any(|(r, p)| r.is_proxy() && p.status == 508)
    {
        return crate::federation::loop_508(tenant);
    }
    // nothing was found anywhere → 404 ProblemDetails (6.6/6.7 tables)
    if matches!(&local, LocalOutcome::NotFound(..)) && !any_fed_ok && updated.is_empty() {
        if let LocalOutcome::NotFound(d, _) = local {
            return ApiError::from(NgsiError::ResourceNotFound(d)).into_response();
        }
    }
    // 5.6.2.4: unsupported operation on a proxy registration is "an error of
    // type Conflict if the complete update failed" — nothing updated
    // anywhere and at least one registration refused the operation.
    if updated.is_empty()
        && !matches!(local, LocalOutcome::Ok)
        && !any_fed_ok
        && fed_parts.iter().any(|p| p.conflict)
    {
        let mut resp = ApiError::from(NgsiError::Conflict(
            "registration does not accept the operation".into(),
        ))
        .into_response();
        crate::negotiate::echo_tenant(tenant, &mut resp);
        return resp;
    }
    // 6.3.17: "In the case of an exclusive or redirect registration, where all
    // of the data is held outside of the Context Broker and held in a single
    // registered source, the following errors shall be returned: 508 Loop
    // Detected … 504 Gateway Timeout … 404 Not Found … 502 Bad Gateway."
    // 207 Multi Status is the answer for an entity distributed over multiple
    // endpoints, so a lone proxied source's failure passes through as itself.
    if let ([reg], [part]) = (regs, fed_parts) {
        if reg.is_proxy()
            && !part.ok()
            && part.update.is_none()
            && matches!(local, LocalOutcome::Skipped)
        {
            return crate::federation::part_error(part, tenant);
        }
    }
    if not_updated.is_empty() {
        return no_content(tenant);
    }
    let nu: Vec<Value> = not_updated
        .into_iter()
        .map(|(a, r, reg_id)| {
            let mut m = Map::new();
            m.insert("attributeName".into(), Value::String(a));
            m.insert("reason".into(), Value::String(r));
            if let Some(rid) = reg_id.filter(|r| !r.is_empty()) {
                m.insert("registrationId".into(), Value::String(rid));
            }
            Value::Object(m)
        })
        .collect();
    multi_status(
        serde_json::json!({"updated": updated, "notUpdated": nu}),
        tenant,
    )
}

/// The local half's answer for an operation that addresses exactly ONE
/// Attribute (5.6.4 Partial Update, 5.6.5 Delete, 5.6.19 Replace): per
/// Table 6.3.2-1 the Entity may be absent (404 naming the Entity), present
/// without the addressed Attribute (404 naming the Attribute), or edited
/// (204). `found` is what the edit itself reports.
fn single_attr_local(
    res: Option<Result<(), NgsiError>>,
    found: bool,
    id: &str,
    attr: &str,
    tenant: &antares_model::TenantId,
) -> ApiResult<Response> {
    match res {
        None => Err(NgsiError::ResourceNotFound(format!("entity {id} not found")).into()),
        Some(Err(e)) => Err(e.into()),
        Some(Ok(())) if found => Ok(no_content(tenant)),
        Some(Ok(())) => {
            Err(NgsiError::ResourceNotFound(format!("attribute {attr} not found")).into())
        }
    }
}

/// The multi-status assembly for the same three operations: one Attribute is
/// addressed, so the local and distributed halves are combined over a
/// one-element attribute list, and the Attribute counts as updated only when
/// the local half actually applied it. `local_covered` means an
/// exclusive/redirect registration holds it and there was no local half.
fn combine_single_attr(
    tenant: &antares_model::TenantId,
    attr_iri: &str,
    local_covered: bool,
    held: bool,
    local_resp: &Option<ApiResult<Response>>,
    regs: &[crate::federation::FedReg],
    fed_parts: &[crate::federation::Part],
) -> Response {
    let local_outcome = classify_local(local_resp, held);
    let all_attr_iris = vec![attr_iri.to_owned()];
    let local_iris = if local_covered {
        Vec::new()
    } else {
        all_attr_iris.clone()
    };
    let updated = if matches!(local_outcome, LocalOutcome::Ok) {
        all_attr_iris.clone()
    } else {
        Vec::new()
    };
    combine_attr_parts(
        tenant,
        &all_attr_iris,
        &local_iris,
        local_outcome,
        updated,
        Vec::new(),
        regs,
        fed_parts,
    )
}

/// Merge incoming instances into an existing instance array by datasetId.
/// Deletion-marker instances (urn:ngsi-ld:null) remove the matched instance.
/// Returns false when nothing was applied (noOverwrite and all existed).
///
/// `backfill` names the Entity (its id and type) and the attribute: an
/// instance older than the one it would replace goes to history only then
/// ([`crate::history::backfilled`]).
fn merge_instance_sets(
    existing: &mut Value,
    incoming: &Value,
    no_overwrite: bool,
    backfill: Option<(&Value, &str)>,
) -> bool {
    let (Some(cur), Some(inc)) = (existing.as_array_mut(), incoming.as_array()) else {
        return false;
    };
    let mut any = false;
    for ni in inc {
        let ds = ni.get("datasetId").and_then(Value::as_str);
        let pos = cur
            .iter()
            .position(|ci| ci.get("datasetId").and_then(Value::as_str) == ds);
        if antares_jsonld::is_deletion_instance(ni) {
            if let Some(p) = pos {
                cur.remove(p);
                any = true;
            }
            continue;
        }
        match pos {
            Some(p) => {
                let older = backfill
                    .zip(cur.get(p))
                    .is_some_and(|((doc, attr), current)| {
                        crate::history::backfilled(doc, attr, current, ni)
                    });
                if older {
                    any = true;
                } else if !no_overwrite {
                    // keep original createdAt
                    if let Some(slot) = cur.get_mut(p) {
                        let created = slot.get("createdAt").cloned();
                        *slot = ni.clone();
                        if let (Some(o), Some(c)) = (slot.as_object_mut(), created) {
                            o.insert("createdAt".into(), c);
                        }
                        any = true;
                    }
                }
            }
            None => {
                cur.push(ni.clone());
                any = true;
            }
        }
    }
    any
}

// ---------- PATCH /entities/{id}/attrs/ — Update (5.6.2) ----------

pub async fn update_attrs(
    State(st): State<AppState>,
    Path(id): Path<String>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match update_attrs_inner(&st, &id, &params, &headers, &body).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

// ---------- PATCH /entities/{id}/attrs/{attrId} — Partial update (5.6.4) ----------

pub async fn partial_update_attr(
    State(st): State<AppState>,
    Path((id, attr)): Path<(String, String)>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match partial_update_inner(&st, &id, &attr, &params, &headers, &body).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn partial_update_inner(
    st: &AppState,
    id: &str,
    attr: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<Response> {
    let tenant = tenant_from(headers)?;
    antares_model::EntityId::new(id)?;
    check_attr_name(attr)?;
    check_params(params, &["local", "type"])?;
    let parsed = parse_body(st, headers, body, BodyKind::MergePatch).await?;
    let obj = parsed.object(NgsiError::BadRequestData(
        "fragment must be a JSON object".into(),
    ))?;
    let obj = unwrapped(obj, attr, &parsed.ctx);
    let frag_inst = antares_jsonld::expand_attr_fragment(obj, &parsed.ctx)?;
    // 5.6.4.4: "Apply term expansion as mandated by clause 5.5.7, so that
    // the fully qualified name (URI) associated to the target Attribute is
    // properly obtained" — a path name with no fully qualified name is not a
    // valid Attribute name, and lands on a member of the stored document
    // that is not an Attribute.
    let attr_iri = antares_jsonld::expand_attr_name(attr, &parsed.ctx)?;
    let pre = crate::policy::pre_image(st, &tenant, id, None).await?;
    let granted = gate!(
        st, &tenant, headers, "5.6.4",
        ids: &[id],
        types: &pre.types,
        stored: pre.stored.as_ref(),
        attrs: std::slice::from_ref(&attr_iri),
        body: Some(&frag_inst),
    )
    .await?;
    let cond = Condition::of(&granted);
    // 5.6.4.4: "If the target Attribute is scope, then an error of type
    // BadRequestData shall be raised."
    if attr == "scope" || attr_iri == SCOPE_IRI {
        return Err(NgsiError::BadRequestData(
            "scope cannot be the target of a partial attribute update (5.6.4)".into(),
        )
        .into());
    }
    let (regs, loop_answer) =
        attr_regs_or_loop(st, &tenant, id, &attr_iri, &parsed.ctx, params, headers).await?;
    if let Some(r) = loop_answer {
        return Ok(r);
    }
    Condition::unforwarded(cond.as_ref(), !regs.is_empty())?;
    let local_covered = proxies_cover_all(&regs, std::slice::from_ref(&attr_iri));
    let want_ds = frag_inst
        .get("datasetId")
        .and_then(Value::as_str)
        .map(String::from);
    let is_deletion = antares_jsonld::is_deletion_instance(&frag_inst);
    let ts = now_iso();
    let mut found = false;
    let mut held = false;
    let local_resp: Option<ApiResult<Response>> = if local_covered {
        None
    } else {
        let res = st
            .store
            .mutate(&tenant, Kind::Entity, id, |doc| {
                Condition::pre(cond.as_ref(), id, doc)?;
                // 5.6.4.4: the ?type selector narrows the target entity
                if !matches_type_param(doc, params, &parsed.ctx) {
                    return Err(NgsiError::ResourceNotFound(format!(
                        "entity {id} does not match the type selector"
                    )));
                }
                let target = antares_store::stored_object(doc)?;
                if let Some(existing) = target.get_mut(&attr_iri).and_then(Value::as_array_mut) {
                    let pos = existing.iter().position(|ci| {
                        ci.get("datasetId").and_then(Value::as_str) == want_ds.as_deref()
                    });
                    if let Some(p) = pos {
                        found = true;
                        if is_deletion {
                            existing.remove(p);
                        } else if let Some(slot) = existing.get_mut(p) {
                            // 5.6.4.4: the fragment may not change the Attribute type
                            if let (Some(ft), Some(et)) = (
                                frag_inst.get("type").and_then(Value::as_str),
                                slot.get("type").and_then(Value::as_str),
                            ) {
                                if ft != et {
                                    return Err(NgsiError::BadRequestData(format!(
                                        "attribute type mismatch: {ft} != {et} (5.6.4)"
                                    )));
                                }
                            }
                            let t = antares_store::stored_object(slot)?;
                            for (k, v) in antares_jsonld::expanded_object(&frag_inst)? {
                                if matches!(k.as_str(), "createdAt" | "modifiedAt") {
                                    continue;
                                }
                                // a member set to the Null, or a sub-Attribute whose every
                                // instance is a deletion, leaves the instance (10.2.5.4)
                                if antares_jsonld::removes_member(v) {
                                    t.remove(k);
                                } else {
                                    t.insert(k.clone(), v.clone());
                                }
                            }
                            // 4.7.1: a GeoProperty's Value "shall be a GeoJSON
                            // Geometry"; the fragment carries no type, so its value
                            // is checked here, against the type it lands on.
                            if t.get("type").and_then(Value::as_str) == Some("GeoProperty") {
                                if let Some(g) = t.get("value") {
                                    antares_jsonld::expand::validate_geojson(attr, g)?;
                                }
                            }
                            t.insert("modifiedAt".into(), Value::String(ts.clone()));
                        }
                    }
                    if existing.is_empty() {
                        target.remove(&attr_iri);
                    }
                }
                if found {
                    target.insert("modifiedAt".into(), Value::String(ts.clone()));
                }
                Ok::<(), NgsiError>(())
            })
            .await?;
        held = matches!(res, Some(Ok(())));
        Some(single_attr_local(res, found, id, attr, &tenant))
    };
    if regs.is_empty() {
        // the local half is skipped only while registrations cover the
        // attributes, so an empty list always leaves a local response
        return local_resp
            .unwrap_or_else(|| Err(NgsiError::InternalError("no local result".into()).into()));
    }
    let fed_parts = crate::federation::fed_attr_parts(
        st,
        headers,
        &tenant,
        &parsed.ctx,
        &regs,
        "updateAttrs",
        reqwest::Method::PATCH,
        &format!(
            "/entities/{}/attrs/{}",
            path_segment(id),
            path_segment(attr)
        ),
        &fwd_query(params, &["type"]),
        Some(Value::Object(without_context_map(obj))),
        false,
    )
    .await;
    Ok(combine_single_attr(
        &tenant,
        &attr_iri,
        local_covered,
        held,
        &local_resp,
        &regs,
        &fed_parts,
    ))
}

/// The Attribute of a fragment that names its target again,
/// `{"speed": {"type": "Property", "value": 99}}` sent to `/attrs/speed`
/// (ETSI D005_02_inc): what the member holds is the fragment. Only a lone
/// member (`@context` apart) that is a typed Attribute is read so; every
/// other body is the fragment itself.
fn unwrapped<'a>(
    obj: &'a Map<String, Value>,
    attr: &str,
    ctx: &antares_jsonld::Context,
) -> &'a Map<String, Value> {
    let mut members = obj.iter().filter(|(k, _)| *k != "@context");
    match (members.next(), members.next()) {
        (Some((k, Value::Object(inner))), None)
            if inner.contains_key("type") && ctx.expand_key(k) == ctx.expand_key(attr) =>
        {
            inner
        }
        _ => obj,
    }
}

fn without_context_map(o: &Map<String, Value>) -> Map<String, Value> {
    let mut o = o.clone();
    o.remove("@context");
    o
}

// ---------- PUT /entities/{id}/attrs/{attrId} — Replace attribute (5.6.19) ----------

pub async fn replace_attr(
    State(st): State<AppState>,
    Path((id, attr)): Path<(String, String)>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let go = async {
        let tenant = tenant_from(&headers)?;
        antares_model::EntityId::new(&id)?;
        check_attr_name(&attr)?;
        check_params(&params, &["local", "type"])?;
        let parsed = parse_body(&st, &headers, &body, BodyKind::Standard).await?;
        // 5.5.7 term expansion first, then 5.6.19.4: "If the target Attribute
        // is scope, then an error of type BadRequestData shall be raised" —
        // the target is the expanded name, so the IRI spelling counts too.
        let attr_iri = antares_jsonld::expand_attr_name(&attr, &parsed.ctx)?;
        if attr == "scope" || attr_iri == SCOPE_IRI {
            return Err(NgsiError::BadRequestData(
                "scope cannot be the target of a replace attribute (5.6.19)".into(),
            )
            .into());
        }
        let obj = parsed.object(NgsiError::BadRequestData(
            "fragment must be a JSON object".into(),
        ))?;
        let mut wrapper = Map::new();
        wrapper.insert(attr.clone(), Value::Object(without_context_map(obj)));
        let fragment = expand_entity(
            &wrapper,
            &parsed.ctx,
            ExpandOpts {
                fragment: true,
                allow_null: false,
                temporal: false,
                ..Default::default()
            },
        )?;
        let pre = crate::policy::pre_image(&st, &tenant, &id, None).await?;
        let granted = gate!(
            st, &tenant, &headers, "5.6.19",
            ids: &[&id],
            types: &pre.types,
            stored: pre.stored.as_ref(),
            attrs: std::slice::from_ref(&attr_iri),
            body: Some(&fragment),
        )
        .await?;
        let cond = Condition::of(&granted);
        let incoming_arr = fragment
            .get(&attr_iri)
            .cloned()
            .ok_or_else(|| NgsiError::BadRequestData("invalid attribute fragment".into()))?;
        let new_inst = incoming_arr
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .ok_or_else(|| NgsiError::BadRequestData("invalid attribute fragment".into()))?;
        let want_ds = new_inst
            .get("datasetId")
            .and_then(Value::as_str)
            .map(String::from);
        let (regs, loop_answer) =
            attr_regs_or_loop(&st, &tenant, &id, &attr_iri, &parsed.ctx, &params, &headers).await?;
        if let Some(r) = loop_answer {
            return Ok(r);
        }
        Condition::unforwarded(cond.as_ref(), !regs.is_empty())?;
        let local_covered = proxies_cover_all(&regs, std::slice::from_ref(&attr_iri));
        let ts = now_iso();
        let mut found = false;
        let mut held = false;
        let local_resp: Option<ApiResult<Response>> = if local_covered {
            None
        } else {
            let res = st
                .store
                .mutate(&tenant, Kind::Entity, &id, |doc| {
                    Condition::pre(cond.as_ref(), &id, doc)?;
                    // 5.6.19.4: the ?type selector narrows the target entity
                    if !matches_type_param(doc, &params, &parsed.ctx) {
                        return Err(NgsiError::ResourceNotFound(format!(
                            "entity {id} does not match the type selector"
                        )));
                    }
                    let target = antares_store::stored_object(doc)?;
                    if let Some(existing) = target.get_mut(&attr_iri).and_then(Value::as_array_mut)
                    {
                        // 5.6.19: only the instance with the matching datasetId is
                        // replaced; its createdAt survives (055_01/055_02)
                        if let Some(slot) = existing.iter_mut().find(|ci| {
                            ci.get("datasetId").and_then(Value::as_str) == want_ds.as_deref()
                        }) {
                            found = true;
                            let created = slot.get("createdAt").cloned();
                            // stamped as every write stamps an instance, its
                            // sub-Attributes included
                            let mut stamped = Value::Array(vec![new_inst.clone()]);
                            crate::stamp::stamp_instances(&mut stamped, &ts);
                            let mut ni = match stamped {
                                Value::Array(mut one) => one.pop().unwrap_or(Value::Null),
                                other => other,
                            };
                            if let (Some(o), Some(c)) = (ni.as_object_mut(), created) {
                                o.insert("createdAt".into(), c);
                            }
                            *slot = ni;
                        }
                    }
                    if found {
                        target.insert("modifiedAt".into(), Value::String(ts.clone()));
                    }
                    Ok::<(), NgsiError>(())
                })
                .await?;
            held = matches!(res, Some(Ok(())));
            Some(single_attr_local(res, found, &id, &attr, &tenant))
        };
        if regs.is_empty() {
            // the local half is skipped only while registrations cover the
            // attributes, so an empty list always leaves a local response
            return local_resp
                .unwrap_or_else(|| Err(NgsiError::InternalError("no local result".into()).into()));
        }
        let fed_parts = crate::federation::fed_attr_parts(
            &st,
            &headers,
            &tenant,
            &parsed.ctx,
            &regs,
            "replaceAttrs",
            reqwest::Method::PUT,
            &format!(
                "/entities/{}/attrs/{}",
                path_segment(&id),
                path_segment(&attr)
            ),
            &fwd_query(&params, &["type"]),
            Some(Value::Object(without_context_map(obj))),
            false,
        )
        .await;
        Ok(combine_single_attr(
            &tenant,
            &attr_iri,
            local_covered,
            held,
            &local_resp,
            &regs,
            &fed_parts,
        ))
    };
    go.await.unwrap_or_else(|e: ApiError| e.into_response())
}

// ---------- PUT /entities/{id}/attrs/{attrId}/value (TS 104 175 10.2.6) ----------

/// Set Attribute Value (TS 104 175 10.2.6, TS 104 176 7.6.3.2): the body
/// is the bare value. The stored instance keeps its type and every other
/// sub-Attribute; only the member that type carries its value in changes.
/// The policy engine judges it as Replace Attribute (5.6.19), the write it
/// is, so no rule written for that clause can be stepped around here.
pub async fn set_attr_value(
    State(st): State<AppState>,
    Path((id, attr)): Path<(String, String)>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    set_attr_value_inner(&st, &id, &attr, &params, &headers, &body)
        .await
        .unwrap_or_else(|e: ApiError| e.into_response())
}

async fn set_attr_value_inner(
    st: &AppState,
    id: &str,
    attr: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &Bytes,
) -> ApiResult<Response> {
    let tenant = tenant_from(headers)?;
    antares_model::EntityId::new(id)?;
    check_attr_name(attr)?;
    check_params(params, &["datasetId", "observedAt", "local", "type"])?;
    // 6.3.4: the body is application/json or application/ld+json, as on
    // every other write; an absent header reads as JSON (039_05)
    match crate::negotiate::content_type(headers)?.as_str() {
        "application/json" | "application/ld+json" => {}
        "" if !headers.contains_key(axum::http::header::CONTENT_TYPE) => {}
        _ => {
            return Err(ApiError::Bare(
                axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ))
        }
    }
    let ctx = request_context(&st.loader, headers).await?;
    let attr_iri = antares_jsonld::expand_attr_name(attr, &ctx)?;
    if attr == "scope" || attr_iri == SCOPE_IRI {
        return Err(NgsiError::BadRequestData(
            "scope cannot be the target of Set Attribute Value (10.2.6)".into(),
        )
        .into());
    }
    let observed = params.get("observedAt").map(String::as_str);
    if observed.is_some_and(|t| !antares_jsonld::parse_datetime(t)) {
        return Err(NgsiError::BadRequestData("observedAt must be a DateTime (4.8)".into()).into());
    }
    let want_ds = crate::repr::target_dataset_id(params).map(String::from);
    if let Some(ds) = &want_ds {
        antares_model::EntityId::new(ds)
            .map_err(|_| NgsiError::BadRequestData(format!("datasetId {ds:?} is not a URI")))?;
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| NgsiError::InvalidRequest(format!("the body is not a JSON value: {e}")))?;
    // 10.2.6.4: null and the NGSI-LD Null are refused except in a
    // JsonProperty; without a local instance the type is unknown, so a
    // null is refused before it can be forwarded
    let stored = st.store.get(&tenant, Kind::Entity, id).await?;
    let stored_inst = stored
        .as_ref()
        .and_then(|d| d.get(&attr_iri))
        .and_then(|a| instance_with_dataset(a, want_ds.as_deref()))
        .cloned();
    refuse_null(stored_inst.as_ref(), &value)?;
    // what the engine judges is the instance as it would be stored
    let judged = stored_inst
        .as_ref()
        .map(|si| with_value(si, attr, &attr_iri, &value, &ctx, observed))
        .transpose()?
        .map(|i| serde_json::json!({ attr_iri.clone(): [i] }));
    let pre = crate::policy::pre_image(st, &tenant, id, None).await?;
    let granted = gate!(
        st, &tenant, headers, "5.6.19",
        ids: &[id],
        types: &pre.types,
        stored: pre.stored.as_ref(),
        attrs: std::slice::from_ref(&attr_iri),
        body: judged.as_ref(),
    )
    .await?;
    let cond = Condition::of(&granted);
    let (regs, loop_answer) =
        attr_regs_or_loop(st, &tenant, id, &attr_iri, &ctx, params, headers).await?;
    if let Some(r) = loop_answer {
        return Ok(r);
    }
    Condition::unforwarded(cond.as_ref(), !regs.is_empty())?;
    let local_covered = proxies_cover_all(&regs, std::slice::from_ref(&attr_iri));
    let ts = now_iso();
    let mut found = false;
    let mut held = false;
    let local_resp: Option<ApiResult<Response>> = if local_covered {
        None
    } else {
        let res = st
            .store
            .mutate(&tenant, Kind::Entity, id, |doc| {
                Condition::pre(cond.as_ref(), id, doc)?;
                if !matches_type_param(doc, params, &ctx) {
                    return Err(NgsiError::ResourceNotFound(format!(
                        "entity {id} does not match the type selector"
                    )));
                }
                let target = antares_store::stored_object(doc)?;
                let Some(existing) = target.get_mut(&attr_iri).and_then(Value::as_array_mut) else {
                    return Ok(());
                };
                let Some(slot) = existing
                    .iter_mut()
                    .find(|ci| ci.get("datasetId").and_then(Value::as_str) == want_ds.as_deref())
                else {
                    return Ok(());
                };
                // from the instance under the lock, not the read above: a
                // write in between must not be lost
                refuse_null(Some(slot), &value)?;
                let mut ni = with_value(slot, attr, &attr_iri, &value, &ctx, observed)?;
                if let Some(o) = ni.as_object_mut() {
                    o.insert("modifiedAt".into(), Value::String(ts.clone()));
                }
                *slot = ni;
                found = true;
                target.insert("modifiedAt".into(), Value::String(ts.clone()));
                Ok::<(), NgsiError>(())
            })
            .await?;
        held = matches!(res, Some(Ok(())));
        Some(single_attr_local(res, found, id, attr, &tenant))
    };
    if regs.is_empty() {
        return local_resp
            .unwrap_or_else(|| Err(NgsiError::InternalError("no local result".into()).into()));
    }
    // Decided: 9.2 names no operation for 10.2.6, so a source is
    // asked when it supports replaceAttrs, and on its own value resource
    let fed_parts = crate::federation::fed_attr_parts(
        st,
        headers,
        &tenant,
        &ctx,
        &regs,
        "replaceAttrs",
        reqwest::Method::PUT,
        &format!(
            "/entities/{}/attrs/{}/value",
            path_segment(id),
            path_segment(attr)
        ),
        &fwd_query(params, &["type", "datasetId", "observedAt"]),
        Some(value),
        false,
    )
    .await;
    Ok(combine_single_attr(
        &tenant,
        &attr_iri,
        local_covered,
        held,
        &local_resp,
        &regs,
        &fed_parts,
    ))
}

/// The instance of a stored Attribute with this datasetId (`None` = the
/// default instance).
fn instance_with_dataset<'a>(attr: &'a Value, ds: Option<&str>) -> Option<&'a Value> {
    attr.as_array()?
        .iter()
        .find(|i| i.get("datasetId").and_then(Value::as_str) == ds)
}

/// 10.2.6.4: "the payload body contains "urn:ngsi-ld:null" or contains null
/// (excepting for Attribute fragments representing a JsonProperty)" is
/// InvalidRequest, wherever in the value it sits.
fn refuse_null(stored: Option<&Value>, value: &Value) -> Result<(), NgsiError> {
    fn holds_null(v: &Value) -> bool {
        match v {
            Value::Null => true,
            Value::String(s) => s == "urn:ngsi-ld:null",
            Value::Array(a) => a.iter().any(holds_null),
            Value::Object(o) => o.values().any(holds_null),
            _ => false,
        }
    }
    let json_property = stored.is_some_and(|i| i.get("type") == Some(&Value::from("JsonProperty")));
    if !json_property && holds_null(value) {
        return Err(NgsiError::InvalidRequest(
            "a value may hold no null and no urn:ngsi-ld:null (10.2.6.4)".into(),
        ));
    }
    Ok(())
}

/// The stored instance `si` with its value replaced: the member its type
/// carries the value in, expanded and validated as that type would be in a
/// fragment (8.2.4); observedAt follows the request when the instance had
/// one, and goes otherwise (10.2.6.4).
fn with_value(
    si: &Value,
    attr: &str,
    attr_iri: &str,
    value: &Value,
    ctx: &antares_jsonld::Context,
    observed: Option<&str>,
) -> Result<Value, NgsiError> {
    let ty = si.get("type").and_then(Value::as_str).unwrap_or("Property");
    let member = crate::repr::value_member(ty);
    let mut wrapper = Map::new();
    wrapper.insert(
        attr.to_owned(),
        serde_json::json!({ "type": ty, member: value }),
    );
    let expanded = expand_entity(
        &wrapper,
        ctx,
        ExpandOpts {
            fragment: true,
            allow_null: false,
            temporal: false,
            ..Default::default()
        },
    )?;
    let new_value = expanded
        .get(attr_iri)
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|i| i.get(member))
        .cloned()
        .ok_or_else(|| NgsiError::BadRequestData(format!("not a {ty} value")))?;
    let mut out = si.clone();
    if let Some(o) = out.as_object_mut() {
        o.insert(member.into(), new_value);
        if o.contains_key("observedAt") {
            match observed {
                Some(t) => o.insert("observedAt".into(), Value::String(t.to_owned())),
                None => o.remove("observedAt"),
            };
        }
    }
    Ok(out)
}

// ---------- DELETE /entities/{id}/attrs/{attrId} (5.6.5) ----------

pub async fn delete_attr(
    State(st): State<AppState>,
    Path((id, attr)): Path<(String, String)>,
    CleanParams(params): CleanParams,
    headers: HeaderMap,
) -> Response {
    match delete_attr_inner(&st, &id, &attr, &params, &headers).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn delete_attr_inner(
    st: &AppState,
    id: &str,
    attr: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let tenant = tenant_from(headers)?;
    antares_model::EntityId::new(id)?;
    check_attr_name(attr)?;
    check_params(params, &["datasetId", "deleteAll", "local", "type"])?;
    let ctx = request_context(&st.loader, headers).await?;
    // 5.6.5.4 expands the path name the same way 5.6.4.4 does, and then
    // addresses `scope` as itself rather than as an Attribute. The target is
    // what the name expands to, so both spellings — the reserved short name
    // and the fully qualified one a client @context can map a term to —
    // address the member the document stores under its short name.
    let attr_iri = if attr == "scope" {
        "scope".to_owned()
    } else {
        match antares_jsonld::expand_attr_name(attr, &ctx)? {
            iri if iri == SCOPE_IRI => "scope".to_owned(),
            iri => iri,
        }
    };
    let pre = crate::policy::pre_image(st, &tenant, id, None).await?;
    let granted = gate!(
        st, &tenant, headers, "5.6.5",
        ids: &[id],
        types: &pre.types,
        stored: pre.stored.as_ref(),
        attrs: std::slice::from_ref(&attr_iri),
    )
    .await?;
    let cond = Condition::of(&granted);
    let delete_all = params.get("deleteAll").map(String::as_str) == Some("true");
    let want_ds = crate::repr::target_dataset_id(params).map(String::from);
    let (regs, loop_answer) =
        attr_regs_or_loop(st, &tenant, id, &attr_iri, &ctx, params, headers).await?;
    if let Some(r) = loop_answer {
        return Ok(r);
    }
    Condition::unforwarded(cond.as_ref(), !regs.is_empty())?;
    let local_covered = proxies_cover_all(&regs, std::slice::from_ref(&attr_iri));
    let ts = now_iso();
    let mut found = false;
    let mut held = false;
    let local_resp: Option<ApiResult<Response>> = if local_covered {
        None
    } else {
        let res = st
            .store
            .mutate(&tenant, Kind::Entity, id, |doc| {
                Condition::pre(cond.as_ref(), id, doc)?;
                // 5.6.5.4: the ?type selector narrows the target entity
                if !matches_type_param(doc, params, &ctx) {
                    return Err(NgsiError::ResourceNotFound(format!(
                        "entity {id} does not match the type selector"
                    )));
                }
                if attr_iri == "scope" {
                    let target = antares_store::stored_object(doc)?;
                    found = target.remove("scope").is_some();
                    if found {
                        target.insert("modifiedAt".into(), Value::String(ts.clone()));
                    }
                    return Ok(());
                }
                let target = antares_store::stored_object(doc)?;
                if let Some(existing) = target.get_mut(&attr_iri).and_then(Value::as_array_mut) {
                    if delete_all {
                        found = !existing.is_empty();
                        existing.clear();
                    } else {
                        let pos = existing.iter().position(|ci| {
                            ci.get("datasetId").and_then(Value::as_str) == want_ds.as_deref()
                        });
                        if let Some(p) = pos {
                            existing.remove(p);
                            found = true;
                        }
                    }
                    if existing.is_empty() {
                        target.remove(&attr_iri);
                    }
                }
                if found {
                    target.insert("modifiedAt".into(), Value::String(ts.clone()));
                }
                Ok::<(), NgsiError>(())
            })
            .await?;
        // The store's change hook records the deletion (4.8 deletedAt,
        // notify::record_temporal_change). Only what the Entity held is
        // deleted (5.6.5.4: "If the target Entity does not contain the target
        // Attribute then an error of type ResourceNotFound shall be raised"),
        // so an Entity held only temporally, an Attribute already deleted and
        // a refused delete (the type selector did not match) write nothing
        // and leave the history untouched.
        held = matches!(res, Some(Ok(())));
        Some(single_attr_local(res, found, id, attr, &tenant))
    };
    if regs.is_empty() {
        // the local half is skipped only while registrations cover the
        // attributes, so an empty list always leaves a local response
        return local_resp
            .unwrap_or_else(|| Err(NgsiError::InternalError("no local result".into()).into()));
    }
    let query = fwd_query(params, &["datasetId", "deleteAll", "type"]);
    let fed_parts = crate::federation::fed_attr_parts(
        st,
        headers,
        &tenant,
        &ctx,
        &regs,
        "deleteAttrs",
        reqwest::Method::DELETE,
        &format!(
            "/entities/{}/attrs/{}",
            path_segment(id),
            path_segment(attr)
        ),
        &query,
        None,
        false,
    )
    .await;
    Ok(combine_single_attr(
        &tenant,
        &attr_iri,
        local_covered,
        held,
        &local_resp,
        &regs,
        &fed_parts,
    ))
}

#[cfg(test)]
mod attr_name_and_via_paths {
    use crate::AppState;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    const ALIAS: &str = "antares1";

    /// A Context Source answering 204 to everything, counting the hits and
    /// recording the request-target of each one (the wire truth a forwarded
    /// operation is judged on).
    fn mock_source() -> (u16, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits: Arc<AtomicUsize> = Arc::default();
        let seen = hits.clone();
        let targets: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen_targets = targets.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                seen.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = head.lines().next().unwrap_or_default().to_owned();
                if let Some(t) = line.split_whitespace().nth(1) {
                    seen_targets.lock().expect("targets").push(t.to_owned());
                }
                let _ = s.write_all(
                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
            }
        });
        (port, hits, targets)
    }

    /// The request-targets the mock has seen so far, in arrival order.
    fn seen(targets: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        targets.lock().expect("targets").clone()
    }

    fn state() -> AppState {
        // the mock source is loopback, denied by the egress policy by default
        crate::allow_private();
        AppState::new(ALIAS.into())
    }

    async fn send(st: &AppState, req: Request<Body>) -> axum::http::Response<Body> {
        crate::router(st.clone())
            .oneshot(req)
            .await
            .expect("response")
    }

    async fn post(st: &AppState, uri: &str, body: String) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Content-Type", "application/json")
            .header("Content-Length", body.len())
            .body(Body::from(body))
            .expect("request");
        send(st, req).await.status()
    }

    /// One registration for `entity` covering every attribute. The store is
    /// process-wide, so every test uses its own ids. `mode` is a parameter
    /// because 5.9.2 forbids two proxied (exclusive or redirect)
    /// registrations from overlapping — a test that needs two matching
    /// registrations has to register them inclusive.
    async fn register(st: &AppState, port: u16, id: &str, entity: &str, mode: &str) {
        let doc = serde_json::json!({
            "id": format!("urn:ngsi-ld:ContextSourceRegistration:{id}"),
            "type": "ContextSourceRegistration",
            "mode": mode,
            "operations": ["updateEntity", "updateAttrs", "replaceAttrs", "deleteAttrs", "appendAttrs"],
            "information": [{"entities": [{"type": "Vehicle", "id": entity}]}],
            "endpoint": format!("http://127.0.0.1:{port}"),
        });
        assert_eq!(
            post(st, "/ngsi-ld/v1/csourceRegistrations", doc.to_string()).await,
            StatusCode::CREATED,
            "registration create"
        );
    }

    async fn create_entity(st: &AppState, entity: &str) {
        let doc = serde_json::json!({
            "id": entity, "type": "Vehicle",
            "speed": {"type": "Property", "value": 1},
        });
        assert_eq!(
            post(st, "/ngsi-ld/v1/entities", doc.to_string()).await,
            StatusCode::CREATED,
            "entity create"
        );
    }

    /// Antares serves the form it forwards: Append and Update
    /// Entity Attributes (5.6.2, 5.6.3) go out as `…/attrs/`, the form the
    /// ETSI mock sources expect, and the router itself answers that path,
    /// not only the binary's layer. So a registration whose endpoint is
    /// another Antares, or this one through the router in process or in the
    /// browser build, lands. The peer is a second broker (its own alias, or
    /// the Via chain reads the forward as a loop) served by the bare router
    /// over HTTP; the Entity lives in its tenant `t3701` only.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forward_between_two_antares_tenants_lands() {
        if std::env::var_os("ANTARES_TEST_SANITIZER").is_some() {
            return;
        }
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-slash";
        let st = state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let peer = AppState::new("antares-peer".into());
        let served = crate::router(peer.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, served).await;
        });
        let call = |method: &str, uri: String, tenant: Option<&str>, body: Option<String>| {
            let mut req = Request::builder().method(method).uri(uri);
            if let Some(t) = tenant {
                req = req.header("NGSILD-Tenant", t);
            }
            if let Some(b) = &body {
                req = req
                    .header("Content-Type", "application/json")
                    .header("Content-Length", b.len());
            }
            req.body(body.map_or_else(Body::empty, Body::from))
                .expect("request")
        };
        let entity = serde_json::json!({"id": ENTITY, "type": "Vehicle",
                                        "speed": {"type": "Property", "value": 1}});
        let req = call(
            "POST",
            "/ngsi-ld/v1/entities".into(),
            Some("t3701"),
            Some(entity.to_string()),
        );
        assert_eq!(send(&peer, req).await.status(), StatusCode::CREATED);
        let reg = serde_json::json!({
            "id": "urn:ngsi-ld:ContextSourceRegistration:attrs-slash",
            "type": "ContextSourceRegistration", "mode": "redirect", "tenant": "t3701",
            "operations": ["updateEntity", "updateAttrs", "replaceAttrs", "deleteAttrs", "appendAttrs"],
            "information": [{"entities": [{"type": "Vehicle", "id": ENTITY}]}],
            "endpoint": format!("http://127.0.0.1:{port}"),
        });
        assert_eq!(
            post(&st, "/ngsi-ld/v1/csourceRegistrations", reg.to_string()).await,
            StatusCode::CREATED
        );
        let attrs = format!("/ngsi-ld/v1/entities/{ENTITY}/attrs");
        let update = r#"{"speed":{"type":"Property","value":2}}"#.to_owned();
        let append = r#"{"colour":{"type":"Property","value":"red"}}"#.to_owned();
        for (method, body) in [("PATCH", update), ("POST", append)] {
            let resp = send(&st, call(method, attrs.clone(), None, Some(body))).await;
            let status = resp.status();
            let bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .expect("body")
                .to_bytes();
            assert_eq!(
                status,
                StatusCode::NO_CONTENT,
                "{method} forwarded: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        let req = call(
            "GET",
            format!("/ngsi-ld/v1/entities/{ENTITY}?options=keyValues"),
            Some("t3701"),
            None,
        );
        let resp = send(&peer, req).await;
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .expect("body")
            .to_bytes();
        let got: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            (&got["speed"], &got["colour"]),
            (&serde_json::json!(2), &serde_json::json!("red")),
            "{got}"
        );
        // and the router answers the slash form itself, whoever sends it
        let direct = r#"{"speed":{"type":"Property","value":3}}"#.to_owned();
        let req = call("PATCH", format!("{attrs}/"), Some("t3701"), Some(direct));
        assert_eq!(send(&peer, req).await.status(), StatusCode::NO_CONTENT);
    }

    /// 4.6.2: a name starts with a letter, so no valid Attribute name is a
    /// relative-path dot segment (RFC 3986 clause 5.2.4). Such a name reaching
    /// a forwarded request URL re-targets the registration endpoint —
    /// `DELETE /entities/{id}/attrs/..` becomes a Delete Entity on the peer —
    /// so it is refused with BadRequestData before anything is forwarded.
    #[tokio::test(flavor = "multi_thread")]
    async fn dot_segment_attribute_name_is_refused_and_never_forwarded() {
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-traversal";
        let st = state();
        let (port, hits, targets) = mock_source();
        register(&st, port, "csr-traversal", ENTITY, "redirect").await;
        let frag = r#"{"type":"Property","value":1}"#;
        // raw, decoded once by this broker, and decoded once more by the peer
        for attr in ["..", "%2e%2e", "%252e%252e", "."] {
            for (method, body) in [("DELETE", None), ("PATCH", Some(frag)), ("PUT", Some(frag))] {
                let mut req = Request::builder()
                    .method(method)
                    .uri(format!("/ngsi-ld/v1/entities/{ENTITY}/attrs/{attr}"));
                if let Some(b) = body {
                    req = req
                        .header("Content-Type", "application/json")
                        .header("Content-Length", b.len());
                }
                let req = req
                    .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
                    .expect("request");
                assert_eq!(
                    send(&st, req).await.status(),
                    StatusCode::BAD_REQUEST,
                    "{method} attribute name {attr:?}"
                );
            }
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "a rejected attribute name must never reach a registration endpoint"
        );
        // an absolute IRI carries '/' and '.' legitimately: it passes the check
        // and is forwarded, so the guard rejects the shape, not the characters
        let req = Request::builder()
            .method("DELETE")
            .uri(format!(
                "/ngsi-ld/v1/entities/{ENTITY}/attrs/https%3A%2F%2Fexample.org%2Fv1.0%2Fspeed"
            ))
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            send(&st, req).await.status(),
            StatusCode::NO_CONTENT,
            "an absolute IRI is a valid attribute name"
        );
        // ':' is a legal path character (RFC 3986 clause 3.3 pchar), '/' is not
        assert_eq!(
            seen(&targets),
            vec![format!(
                "/ngsi-ld/v1/entities/{ENTITY}/attrs/https:%2F%2Fexample.org%2Fv1.0%2Fspeed"
            )],
            "the peer is asked for that attribute of that entity, nothing else"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a valid attribute name is still forwarded"
        );
    }

    /// Tables 6.6.3.1-1/6.6.3.2-1/6.7.3.1-1 make the entity id and the
    /// attribute name single URI path variables, so a forwarded attribute
    /// operation must address the SAME resource at the registered source.
    /// RFC 3986 clause 3.3 ends a path segment at `#`, `?` or `/`: spliced
    /// raw, an id carrying `#` truncates the forwarded path and Delete
    /// Attribute (5.6.5) reaches the peer as Delete Entity (5.6.6).
    #[tokio::test(flavor = "multi_thread")]
    async fn forwarded_attribute_path_keeps_the_whole_id_and_name() {
        // five forwards through a blocking mock, each under the 8 s forward
        // cap; a sanitizer's slowdown turns them into 504s
        if std::env::var_os("ANTARES_TEST_SANITIZER").is_some() {
            return;
        }
        // both delimiters an id may legally carry (RFC 3986 clause 3.3)
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-frag#1?x";
        const ID: &str = "urn:ngsi-ld:Vehicle:attrs-frag%231%3Fx";
        // an absolute IRI is a legal Attribute name (4.6.2) and carries '/'
        const ATTR: &str = "https%3A%2F%2Fexample.org%2Fv1.0%2Fspeed";
        // ':' is a legal path character (RFC 3986 clause 3.3 pchar), '/' is not
        const SEG: &str = "https:%2F%2Fexample.org%2Fv1.0%2Fspeed";
        let st = state();
        let (port, hits, targets) = mock_source();
        register(&st, port, "csr-frag", ENTITY, "redirect").await;
        let multi = r#"{"speed":{"type":"Property","value":1}}"#;
        let single = r#"{"type":"Property","value":2}"#;
        let single_tail = format!("/attrs/{ATTR}");
        let cases = [
            ("POST", "/attrs".to_owned(), Some(multi), "/attrs/"),
            ("PATCH", "/attrs".to_owned(), Some(multi), "/attrs/"),
            ("PATCH", single_tail.clone(), Some(single), "single"),
            ("PUT", single_tail.clone(), Some(single), "single"),
            ("DELETE", single_tail.clone(), None, "single"),
        ];
        for (method, tail, body, want_tail) in cases {
            let mut req = Request::builder()
                .method(method)
                .uri(format!("/ngsi-ld/v1/entities/{ID}{tail}"));
            if let Some(b) = body {
                req = req
                    .header("Content-Type", "application/json")
                    .header("Content-Length", b.len());
            }
            let req = req
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
                .expect("request");
            assert_eq!(
                send(&st, req).await.status(),
                StatusCode::NO_CONTENT,
                "{method} {tail}"
            );
            let want = if want_tail == "single" {
                format!("/ngsi-ld/v1/entities/{ID}/attrs/{SEG}")
            } else {
                format!("/ngsi-ld/v1/entities/{ID}{want_tail}")
            };
            let got = seen(&targets).pop().unwrap_or_default();
            assert_eq!(got, want, "{method} {tail} forwarded target");
            // the id must not have been cut short at its '#' or '?', and no
            // delimiter may survive undecoded inside a segment
            assert!(
                !got.contains('#') && !got.contains('?'),
                "{method} {tail}: raw delimiter in the forwarded path {got}"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 5, "one forward per operation");
    }

    /// `type` is a shall-support URL parameter of every attribute write
    /// (Tables 6.6.3.1-1, 6.6.3.2-1, 6.7.3.1-1, 6.7.3.2-1, 6.7.3.3-1) and
    /// 5.6.5.4 identifies the target by its "id (URI), and where specified
    /// type" — so the selector has to travel with the forwarded operation,
    /// or the registered source writes on entities the client scoped out.
    #[tokio::test(flavor = "multi_thread")]
    async fn type_selector_travels_with_the_forwarded_attribute_write() {
        // five forwards through a blocking mock, each under the 8 s forward
        // cap; a sanitizer's slowdown turns them into 504s
        if std::env::var_os("ANTARES_TEST_SANITIZER").is_some() {
            return;
        }
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-typesel";
        let st = state();
        let (port, hits, targets) = mock_source();
        register(&st, port, "csr-typesel", ENTITY, "redirect").await;
        let multi = r#"{"speed":{"type":"Property","value":1}}"#;
        let single = r#"{"type":"Property","value":2}"#;
        let cases = [
            ("POST", "/attrs?type=Vehicle", Some(multi)),
            ("PATCH", "/attrs?type=Vehicle", Some(multi)),
            ("PATCH", "/attrs/speed?type=Vehicle", Some(single)),
            ("PUT", "/attrs/speed?type=Vehicle", Some(single)),
            ("DELETE", "/attrs/speed?type=Vehicle", None),
        ];
        for (method, tail, body) in cases {
            let mut req = Request::builder()
                .method(method)
                .uri(format!("/ngsi-ld/v1/entities/{ENTITY}{tail}"));
            if let Some(b) = body {
                req = req
                    .header("Content-Type", "application/json")
                    .header("Content-Length", b.len());
            }
            let req = req
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
                .expect("request");
            assert_eq!(
                send(&st, req).await.status(),
                StatusCode::NO_CONTENT,
                "{method} {tail}"
            );
            let got = seen(&targets).pop().unwrap_or_default();
            assert!(
                got.contains("type=Vehicle"),
                "{method} {tail} forwarded without the type selector: {got}"
            );
            assert!(
                !got.contains("local="),
                "{method} {tail}: local is never forwarded"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 5, "one forward per operation");
    }

    /// 5.6.5.4: with a `?type` selector that the target Entity does not
    /// match, the entity is "not known" for this operation and
    /// ResourceNotFound is raised — nothing is deleted, so the temporal
    /// representation must not gain a 4.8 `deletedAt` instance either.
    #[tokio::test(flavor = "multi_thread")]
    async fn refused_delete_writes_no_temporal_deletion() {
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-refused";
        let st = state();
        create_entity(&st, ENTITY).await;
        // 5.6.11: the temporal representation of the same entity
        let history = serde_json::json!({
            "id": ENTITY, "type": "Vehicle",
            "speed": [{"type": "Property", "value": 1,
                       "observedAt": "2026-01-01T00:00:00Z"}],
        });
        assert_eq!(
            post(&st, "/ngsi-ld/v1/temporal/entities", history.to_string()).await,
            StatusCode::CREATED,
            "temporal create"
        );
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let req = Request::builder()
            .method("DELETE")
            .uri(format!(
                "/ngsi-ld/v1/entities/{ENTITY}/attrs/speed?type=Building"
            ))
            .body(Body::empty())
            .expect("request");
        assert_eq!(send(&st, req).await.status(), StatusCode::NOT_FOUND);
        let doc = st
            .store
            .get(&tenant, antares_store::Kind::Temporal, ENTITY)
            .await
            .expect("store read")
            .expect("temporal doc");
        assert!(
            !doc.to_string().contains("deletedAt"),
            "a refused delete must not tombstone the attribute history: {doc}"
        );
        assert!(
            !doc.to_string().contains("urn:ngsi-ld:null"),
            "nor write a deletion instance"
        );
    }

    /// 5.6.19.4: "If the target Attribute is scope, then an error of type
    /// BadRequestData shall be raised" — the target is the expanded name
    /// (5.5.7), so the IRI spelling of scope is refused just like the term.
    #[tokio::test(flavor = "multi_thread")]
    async fn replace_attr_refuses_the_scope_iri_spelling() {
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-scope-iri";
        let st = state();
        create_entity(&st, ENTITY).await;
        let frag = r#"{"type":"Property","value":"/Madrid"}"#;
        for attr in ["scope", "https%3A%2F%2Furi.etsi.org%2Fngsi-ld%2Fscope"] {
            let req = Request::builder()
                .method("PUT")
                .uri(format!("/ngsi-ld/v1/entities/{ENTITY}/attrs/{attr}"))
                .header("Content-Type", "application/json")
                .header("Content-Length", frag.len())
                .body(Body::from(frag))
                .expect("request");
            let resp = send(&st, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "scope target {attr}"
            );
            let bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .expect("body")
                .to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            assert_eq!(
                body["type"], "https://uri.etsi.org/ngsi-ld/errors/BadRequestData",
                "scope target {attr}"
            );
            // the 5.6.19.4 guard, not an incidental fragment-shape rejection
            assert!(
                body["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("scope cannot be the target")),
                "scope target {attr}: {body}"
            );
        }
    }

    /// TS 104 175 9.7: a write whose Via chain names this broker is
    /// a detected loop, 508 whatever its registrations, neither forwarded nor
    /// applied locally; two registrations change nothing about that.
    #[tokio::test(flavor = "multi_thread")]
    async fn self_via_with_two_registrations_is_a_detected_loop() {
        const ENTITY: &str = "urn:ngsi-ld:Vehicle:attrs-via";
        let st = state();
        create_entity(&st, ENTITY).await;
        let (port, hits, _targets) = mock_source();
        register(&st, port, "csr-via-a", ENTITY, "inclusive").await;
        register(&st, port, "csr-via-b", ENTITY, "inclusive").await;
        let via = format!("1.1 {ALIAS}");

        // 5.6.2 Update Attributes — the multi-attribute fragment plan
        let body = r#"{"speed":{"type":"Property","value":9}}"#;
        let req = Request::builder()
            .method("PATCH")
            .uri(format!("/ngsi-ld/v1/entities/{ENTITY}/attrs"))
            .header("Content-Type", "application/json")
            .header("Content-Length", body.len())
            .header("Via", via.as_str())
            .body(Body::from(body))
            .expect("request");
        assert_eq!(send(&st, req).await.status(), StatusCode::LOOP_DETECTED);

        // 5.6.5 Delete Attribute — the single-attribute plan
        let req = Request::builder()
            .method("DELETE")
            .uri(format!("/ngsi-ld/v1/entities/{ENTITY}/attrs/speed"))
            .header("Via", via.as_str())
            .body(Body::empty())
            .expect("request");
        assert_eq!(send(&st, req).await.status(), StatusCode::LOOP_DETECTED);

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "registrations dropped by the Via chain must not be contacted"
        );
        // a read with the same chain is served locally: the write never landed
        let req = Request::builder()
            .uri(format!("/ngsi-ld/v1/entities/{ENTITY}"))
            .header("Via", via.as_str())
            .body(Body::empty())
            .expect("request");
        let resp = send(&st, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let entity: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(entity["speed"]["value"], 1, "{entity}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod clause_4_8 {
    use serde_json::{json, Value};

    const TS: &str = "2026-08-30T10:00:00.000Z";

    /// 4.8: createdAt and modifiedAt are the times at which "the Entity,
    /// Property or Relationship" entered and was last modified in an NGSI-LD
    /// system. A sub-Property is a Property, so an Attribute arriving through
    /// 5.6.2/5.6.3 is stamped to the same depth as one arriving through
    /// 5.6.1 — the served representation cannot depend on which operation
    /// wrote the Attribute.
    #[test]
    fn an_appended_attribute_is_stamped_to_the_same_depth_as_a_created_one() {
        let attr = json!([{
            "type": "Property",
            "value": 21,
            "unitCode": "CEL",
            "https://example.org/accuracy": [{
                "type": "Property",
                "value": 0.5,
                "https://example.org/basis": [{"type": "Property", "value": "spec"}]
            }],
            "https://example.org/provider": [{
                "type": "Relationship",
                "object": "urn:ngsi-ld:Sensor:1"
            }]
        }]);
        let mut appended = attr.clone();
        crate::stamp::stamp_instances(&mut appended, TS);

        // what 5.6.1 Create Entity produces for the same attribute
        let mut created = json!({
            "id": "urn:ngsi-ld:Room:1",
            "type": "Room",
            "https://example.org/temperature": attr
        });
        crate::stamp::stamp_new(&mut created, TS);
        assert_eq!(
            appended, created["https://example.org/temperature"],
            "an appended attribute must carry the timestamps a created one carries"
        );

        // and spelled out, so the shape is not merely equal to a wrong shape
        let inst = &appended[0];
        assert_eq!(inst["createdAt"], TS);
        assert_eq!(inst["modifiedAt"], TS);
        let acc = &inst["https://example.org/accuracy"][0];
        assert_eq!(acc["createdAt"], TS, "sub-Property createdAt");
        assert_eq!(acc["modifiedAt"], TS, "sub-Property modifiedAt");
        assert_eq!(
            acc["https://example.org/basis"][0]["createdAt"], TS,
            "sub-Property of a sub-Property"
        );
        assert_eq!(
            appended[0]["https://example.org/provider"][0]["createdAt"], TS,
            "sub-Relationship createdAt"
        );
        // 4.8 NOTE 1: a TemporalProperty is not reified — the members that
        // carry the Attribute's own value are left exactly as they arrived
        assert_eq!(inst["value"], 21);
        assert_eq!(inst["unitCode"], "CEL");
        assert!(
            !matches!(inst["unitCode"], Value::Array(_)),
            "a reserved member is never walked as an instance array"
        );
    }
}

#[cfg(test)]
mod clause_5_5_8 {
    use super::merge_instance_sets;
    use serde_json::{json, Value};

    /// 5.5.8 update algorithm: a Fragment member replaces the WHOLE matching
    /// instance (unmapped sub-members are dropped — EXAMPLE 2), a different
    /// datasetId is added as a new instance, an NGSI-LD Null deletes the
    /// matching instance (EXAMPLE 3), and createdAt survives the replace.
    #[test]
    fn update_replaces_whole_instances_dataset_id_wise() {
        let mut existing = json!([
            {"type": "Property", "value": 25, "unitCode": "CEL",
             "observedAt": "2022-03-14T01:59:26.535Z",
             "createdAt": "2022-01-01T00:00:00Z"},
            {"type": "Property", "value": 7, "datasetId": "urn:ngsi-ld:Dataset:a",
             "createdAt": "2022-01-01T00:00:00Z"}
        ]);
        // default instance replaced wholesale; new datasetId appended
        let incoming = json!([
            {"type": "Property", "value": 100,
             "observedAt": "2022-03-14T13:00:00.000Z"},
            {"type": "Property", "value": 8, "datasetId": "urn:ngsi-ld:Dataset:b"}
        ]);
        assert!(merge_instance_sets(&mut existing, &incoming, false, None));
        let arr = existing.as_array().unwrap();
        assert_eq!(arr.len(), 3, "default replaced + a kept + b added");
        let default = arr
            .iter()
            .find(|i| i.get("datasetId").is_none())
            .expect("default instance");
        assert_eq!(default["value"], 100);
        assert!(
            default.get("unitCode").is_none(),
            "EXAMPLE 2: whole-attribute replace drops unitCode"
        );
        assert_eq!(
            default["createdAt"], "2022-01-01T00:00:00Z",
            "createdAt survives the replace"
        );
        // NGSI-LD Null deletes exactly the matching datasetId instance
        let deletion = json!([
            {"type": "Property", "value": "urn:ngsi-ld:null",
             "datasetId": "urn:ngsi-ld:Dataset:a"}
        ]);
        assert!(merge_instance_sets(&mut existing, &deletion, false, None));
        let arr = existing.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert!(
            !arr.iter().any(|i| {
                i.get("datasetId").and_then(Value::as_str) == Some("urn:ngsi-ld:Dataset:a")
            }),
            "EXAMPLE 3: null deletes the instance"
        );
        assert!(
            !existing.to_string().contains("urn:ngsi-ld:null"),
            "the sentinel never persists"
        );
    }

    /// 5.5.8 (noOverwrite append, 5.6.3): an existing instance is NOT
    /// replaced, an absent one is still added.
    #[test]
    fn no_overwrite_keeps_existing_instances() {
        let mut existing = json!([{"type": "Property", "value": 1}]);
        let incoming = json!([
            {"type": "Property", "value": 2},
            {"type": "Property", "value": 3, "datasetId": "urn:ngsi-ld:Dataset:n"}
        ]);
        assert!(merge_instance_sets(&mut existing, &incoming, true, None));
        let arr = existing.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(
            arr[0]["value"], 1,
            "noOverwrite leaves the existing default instance"
        );
        assert_eq!(arr[1]["value"], 3);
    }
}

#[cfg(test)]
mod update_result_tests {
    use super::*;
    use crate::federation::{FedReg, Part};
    use http_body_util::BodyExt;

    fn reg(reg_id: &str, attrs: Option<Vec<String>>) -> FedReg {
        FedReg {
            reg_id: reg_id.into(),
            endpoint: "http://peer:9090".into(),
            mode: "inclusive".into(),
            attrs,
            ..Default::default()
        }
    }

    async fn body_of(resp: Response) -> Value {
        let bytes = resp.into_body().collect().await.expect("body").to_bytes();
        serde_json::from_slice(&bytes).expect("json")
    }

    /// Tables 6.6.3.1-2 / 6.7.3.1-2 — the /attrs 207 body is an
    /// UpdateResult (updated: String[], notUpdated: NotUpdatedDetails[] with
    /// mandatory attributeName+reason, optional registrationId), never the
    /// batch {success, errors} shape.
    #[tokio::test]
    async fn distributed_attr_207_is_an_update_result() {
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let speed = "https://uri.etsi.org/ngsi-ld/default-context/speed".to_owned();
        let brand = "https://uri.etsi.org/ngsi-ld/default-context/brandName".to_owned();
        let all = vec![speed.clone(), brand.clone()];
        let regs = vec![reg(
            "urn:ngsi-ld:ContextSourceRegistration:csr1",
            Some(vec![brand.clone()]),
        )];
        let parts = vec![Part::local(504, "distributed operation timed out")];
        let resp = combine_attr_parts(
            &tenant,
            &all,
            std::slice::from_ref(&speed),
            LocalOutcome::Ok,
            vec![speed.clone()],
            Vec::new(),
            &regs,
            &parts,
        );
        assert_eq!(resp.status().as_u16(), 207);
        let body = body_of(resp).await;
        assert_eq!(body["updated"], serde_json::json!([speed]));
        assert_eq!(body["notUpdated"][0]["attributeName"], brand);
        assert_eq!(
            body["notUpdated"][0]["registrationId"],
            "urn:ngsi-ld:ContextSourceRegistration:csr1"
        );
        assert!(body["notUpdated"][0]["reason"].is_string());
        assert!(body.get("success").is_none(), "not the batch shape");
        assert!(body.get("errors").is_none(), "not the batch shape");
    }

    /// 6.3.17: "In the case of an exclusive or redirect registration, where
    /// all of the data is held outside of the Context Broker and held in a
    /// single registered source, the following errors shall be returned: 508
    /// Loop Detected … 504 Gateway Timeout … 404 Not Found … 502 Bad
    /// Gateway." 207 Multi-Status is reserved for an entity distributed over
    /// multiple endpoints, so a single proxied source's failure passes
    /// through as itself.
    #[tokio::test]
    async fn single_proxied_source_error_passes_through_instead_of_207() {
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let speed = "https://uri.etsi.org/ngsi-ld/default-context/speed".to_owned();
        for mode in ["exclusive", "redirect"] {
            for (status, etype) in [
                (404u16, "ResourceNotFound"),
                (504, "InternalError"),
                (502, "InternalError"),
            ] {
                let regs = vec![FedReg {
                    mode: mode.into(),
                    ..reg("urn:ngsi-ld:ContextSourceRegistration:csr1", None)
                }];
                let parts = vec![Part::local(
                    status,
                    "distributed operation to registration csr1 failed",
                )];
                let resp = combine_attr_parts(
                    &tenant,
                    std::slice::from_ref(&speed),
                    &[],
                    // every attribute is held by the proxy: no local half ran
                    LocalOutcome::Skipped,
                    Vec::new(),
                    Vec::new(),
                    &regs,
                    &parts,
                );
                assert_eq!(resp.status().as_u16(), status, "{mode} part {status}");
                let body = body_of(resp).await;
                assert_eq!(
                    body["type"],
                    format!("https://uri.etsi.org/ngsi-ld/errors/{etype}"),
                    "{mode} part {status}"
                );
                assert_eq!(body["status"], status);
                assert!(
                    body.get("updated").is_none() && body.get("notUpdated").is_none(),
                    "a single-source failure is ProblemDetails, not an UpdateResult"
                );
            }
        }
    }

    /// The same single-source rule must not swallow a MULTI-endpoint failure:
    /// two inclusive registrations over one entity stay 207 (6.3.17).
    #[tokio::test]
    async fn two_registrations_still_answer_207() {
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let speed = "https://uri.etsi.org/ngsi-ld/default-context/speed".to_owned();
        let regs = vec![
            reg("urn:ngsi-ld:ContextSourceRegistration:csr1", None),
            reg("urn:ngsi-ld:ContextSourceRegistration:csr2", None),
        ];
        let parts = vec![Part::local(204, "ok"), Part::local(404, "not found")];
        let resp = combine_attr_parts(
            &tenant,
            std::slice::from_ref(&speed),
            &[],
            LocalOutcome::Skipped,
            Vec::new(),
            Vec::new(),
            &regs,
            &parts,
        );
        assert_eq!(resp.status().as_u16(), 207);
    }

    /// All halves succeeded → 204; everything missing → 404.
    #[tokio::test]
    async fn distributed_attr_success_and_not_found_edges() {
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let speed = "https://uri.etsi.org/ngsi-ld/default-context/speed".to_owned();
        let regs = vec![reg("urn:ngsi-ld:ContextSourceRegistration:csr1", None)];
        let ok_parts = vec![Part::local(204, "ok")];
        let resp = combine_attr_parts(
            &tenant,
            std::slice::from_ref(&speed),
            std::slice::from_ref(&speed),
            LocalOutcome::Ok,
            vec![speed.clone()],
            Vec::new(),
            &regs,
            &ok_parts,
        );
        assert_eq!(resp.status().as_u16(), 204);
        // entity unknown locally AND every forward failed → 404 ProblemDetails
        let bad_parts = vec![Part::local(404, "not found")];
        let resp = combine_attr_parts(
            &tenant,
            std::slice::from_ref(&speed),
            std::slice::from_ref(&speed),
            LocalOutcome::NotFound("entity urn:x not found".into(), false),
            Vec::new(),
            Vec::new(),
            &regs,
            &bad_parts,
        );
        assert_eq!(resp.status().as_u16(), 404);
    }
}

#[cfg(test)]
mod wrapped_fragment {
    use super::*;
    use serde_json::json;

    /// ETSI D005_02_inc: a fragment that names its own target is read as what
    /// the member holds; a sub-Attribute update stays as it is.
    #[test]
    fn only_a_lone_member_named_as_the_target_is_unwrapped() {
        let ctx = crate::repr::policy_context();
        let read =
            |v: Value| Value::Object(unwrapped(v.as_object().expect("o"), "speed", ctx).clone());
        let inner = json!({"type": "Property", "value": 99});
        assert_eq!(read(json!({"speed": inner, "@context": "http://c"})), inner);
        for kept in [
            json!({"value": 99}),
            json!({"speed": {"value": 99}}),
            json!({"source": {"type": "Property", "value": "x"}}),
            json!({"speed": inner, "unitCode": "KMH"}),
        ] {
            assert_eq!(read(kept.clone()), kept);
        }
    }
}
