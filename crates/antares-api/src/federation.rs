// SPDX-License-Identifier: EUPL-1.2
//! Distributed operations (4.3.6, 5.12 matching, 6.3.17–6.3.19).
//!
//! Registration modes: inclusive (local + forward), auxiliary (read-only
//! supplement, local wins), exclusive/redirect (proxied — registered data is
//! never held locally). Forwarded requests carry `Via: 1.1 <hostAlias>` and
//! the request @context as a Link header; bodies travel as application/json
//! without an inline @context.
//!
//! Three contracts hold across this module and `csource.rs`: candidate
//! matching is SQL over `csource_index`, never a scan of a tenant's
//! registrations; a forwarded query is narrowed to the registration's scope
//! (4.3.6.1 — spec-mandated, not a bug to be fixed away); and fan-out is
//! bounded, by a semaphore, a per-source timeout and a deadline on the
//! whole fan-out (bounds::FED_REQUEST_DEADLINE_MS), past which an unanswered
//! source is reported as a timeout (warning 199).

use crate::negotiate::*;
use crate::paging::pct_encode;
use crate::state::AppState;
use antares_jsonld::Context;
use antares_model::operations::{group_members, DEFAULT_OPERATION_GROUP};
use antares_model::{NgsiError, TenantId};
#[cfg(test)]
use antares_store::Kind;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// One matching registration, compiled for forwarding.
#[derive(Clone, Debug, Default)]
pub struct FedReg {
    /// The registration's @id — carried into `NotUpdatedDetails.registrationId`
    /// (5.2.19) and `BatchEntityError.registrationId` (5.2.17).
    pub reg_id: String,
    pub endpoint: String,
    pub mode: String, // inclusive | auxiliary | exclusive | redirect
    pub(crate) ops: Vec<String>,
    /// Expanded attribute IRIs the matched RegistrationInfo covers; None ⇒ all.
    pub attrs: Option<Vec<String>>,
    /// EntityInfo ids/types of the matched RegistrationInfo elements.
    pub ent_ids: Vec<String>,
    pub ent_types: Vec<String>,
    /// EntityInfo idPattern values (5.2.8 IEEE 1003.2 regexes).
    pub ent_patterns: Vec<String>,
    /// True when any matched RegistrationInfo carries an EntityInfo with
    /// neither id nor idPattern (or no entities at all) — the registration
    /// imposes no id restriction (5.12 condition 1).
    pub ent_unrestricted: bool,
    /// 5.2.9 `tenant`: the Tenant to specify in all requests to this Context
    /// Source. None ⇒ the requesting tenant is carried through unchanged.
    pub tenant: Option<String>,
    /// 5.2.9 `contextSourceAlias`: "a previously retrieved unique id for a
    /// registered Context Source which is used to identify loops", tenant-
    /// specific per Table 5.2.9-1. A registration whose alias is already in
    /// the inbound Via chain names a source this request has visited, so it
    /// is not a matching registration (Table 6.3.18-2).
    pub alias: Option<String>,
    /// 4.3.6.5 `contextSourceInfo` key/value pairs, conveyed as headers on
    /// every forward to this source (string values only — headers).
    pub csi: Vec<(String, String)>,
    /// 5.2.9 `localOnly` (4.3.6.4): distributed operations for this
    /// registration "will act only on data held directly by the registered
    /// Context Source itself" — every forward carries `local=true`.
    pub local_only: bool,
    /// 5.2.34 timeout: "Maximum period of time in milliseconds which may
    /// elapse before a forwarded request is assumed to have failed."
    pub timeout_ms: Option<u64>,
    /// 5.2.34 cooldown: "Minimum period of time in milliseconds which shall
    /// elapse before attempting to make a subsequent forwarded request to
    /// the same endpoint after failure."
    pub cooldown_ms: Option<u64>,
}

impl FedReg {
    /// 4.3.6.1: registered Context Sources "may indicate that they are only
    /// willing to respond to a limited subset of API operations. Context
    /// Brokers shall respect this, to avoid unnecessarily sending distributed
    /// operation requests which are always guaranteed to fail." Matches the
    /// registration's `operations` list (5.2.9) by name or operation group;
    /// default when absent is federationOps.
    pub fn supports(&self, op: &str) -> bool {
        self.ops
            .iter()
            .any(|o| o == op || group_members(o).is_some_and(|members| members.contains(&op)))
    }
    pub fn is_proxy(&self) -> bool {
        self.mode == "exclusive" || self.mode == "redirect"
    }
    /// 4.3.6.1 ("all constraints specified in the registration shall be
    /// respected" — including Entity IDs): can this registration's
    /// EntityInfo id constraints match `id`? Patterns use regex find,
    /// mirroring `entity_info_matches` (5.12).
    pub fn can_match_id(&self, id: &str) -> bool {
        self.ent_unrestricted
            || self.ent_ids.iter().any(|i| i == id)
            || self
                .ent_patterns
                .iter()
                .any(|p| antares_ql::regex::compile(p).is_ok_and(|re| re.find(id).is_some()))
    }
    /// Does this registration cover the given expanded attribute IRI?
    pub fn covers_attr(&self, iri: &str) -> bool {
        self.attrs
            .as_ref()
            .is_none_or(|a| a.iter().any(|x| x == iri))
    }
    pub fn read_op(&self) -> Option<&'static str> {
        ["retrieveEntity", "queryEntity", "queryBatch"]
            .into_iter()
            .find(|op| self.supports(op))
    }
    /// 4.20 Table 4.20-1: queryEntity/queryBatch implement 5.7.2 Query
    /// Entities — retrieveEntity implements only 5.7.1, so a query is never
    /// forwarded to a source that offers retrieveEntity alone (4.3.6.1:
    /// "Context Brokers shall respect this").
    ///
    /// Of the two, the source is asked with the one the client used: Table
    /// 9.2-1 of TS 104 175 has queryBatch for "batch entity queries only".
    pub fn query_op(&self, batch: bool) -> Option<&'static str> {
        let ops = match batch {
            true => ["queryBatch", "queryEntity"],
            false => ["queryEntity", "queryBatch"],
        };
        ops.into_iter().find(|op| self.supports(op))
    }
    /// 4.3.6.1: the registration's EntityInfo constraints gate which payload
    /// ITEMS a distributed write may carry — an item whose present id/type
    /// the registration does not name is not this source's data. An item
    /// without a `type` member (attribute fragments) cannot be disproven and
    /// stays covered.
    pub fn covers_item(&self, obj: &Map<String, Value>, ctx: &Context) -> bool {
        if !self.ent_ids.is_empty() || !self.ent_patterns.is_empty() {
            if let Some(id) = obj.get("id").and_then(Value::as_str) {
                if !self.can_match_id(id) {
                    return false;
                }
            }
        }
        self.covers_types(obj, ctx)
    }
    /// The type half of `covers_item`: does the item's `type` name one of the
    /// registration's EntityInfo types? No type to check ⇒ covered.
    pub fn covers_types(&self, obj: &Map<String, Value>, ctx: &Context) -> bool {
        if !self.ent_types.is_empty() {
            let types: Vec<String> = match obj.get("type") {
                Some(Value::String(t)) => vec![ctx.expand_key(t)],
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|t| ctx.expand_key(t))
                    .collect(),
                _ => Vec::new(),
            };
            if !types.is_empty() && !types.iter().any(|t| self.ent_types.contains(t)) {
                return false;
            }
        }
        true
    }
}

/// Is federation active for this request? (6.3.18 local param; 5.5.13:
/// a local-scope request executes only on information available locally —
/// no Context Source Registrations are considered)
///
/// Table 6.4.3.2-1: for `type=*`, "local is implicitly set to true and shall
/// not be explicitly set to false" — so the wildcard alone disables forwarding.
pub fn active(params: &HashMap<String, String>) -> bool {
    if params.get("type").map(String::as_str) == Some("*") {
        return false;
    }
    params.get("local").map(String::as_str) != Some("true")
}

/// The full inbound Via chain, joined across header FIELDS.
///
/// RFC 7230 sections 3.2.2 and 5.7.1: Via is a list header — senders may split the
/// chain over any number of `Via:` field lines, and the two forms are
/// equivalent. Reading only the first field (`headers.get`) made a loop
/// pseudonym in a later field invisible (undetected cycle) AND rebuilt the
/// outbound chain from the truncated view, deleting upstream hop history
/// that downstream brokers need for THEIR loop detection.
pub fn inbound_via(headers: &HeaderMap) -> Option<String> {
    let fields: Vec<&str> = headers
        .get_all("via")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if fields.is_empty() {
        None
    } else {
        Some(fields.join(", "))
    }
}

/// This broker's Via pseudonym **for one Tenant**.
///
/// Table 5.2.40-1: the alias is "a unique id for a Context Source which can
/// be used to identify loops. In the multi-tenancy use case (see clause
/// 4.14), this id **shall** be identifying a specific Tenant within a
/// registered Context Source." One static per-process alias therefore makes
/// every tenant of this broker look like the same Context Source: a request
/// in tenant B whose registration points back here for tenant A is a
/// different (source, tenant) pair, but a tenant-blind chain reads it as a
/// loop and drops the registration.
///
/// Format `{alias}~{tenant}`, and the bare alias for the default tenant —
/// mirroring 6.3.14, where the tenant header is omitted rather than sent as
/// `default`. `~` is an RFC 7230 token character that cannot occur in a
/// `TenantId` (`[A-Za-z0-9_-]{1,64}`), so the two halves never blur; the
/// broker rejects a configured `ANTARES_HOST_ALIAS` containing `~` at
/// startup, so `a~b` in the default tenant cannot collide with `a` in
/// tenant `b`.
///
/// The value is stable for the life of a deployment because peers **register**
/// it: a Context Source Registration's `contextSourceAlias` (Table 5.2.9-1) is
/// "a previously retrieved unique id" — retrieved from this broker's
/// `/info/sourceIdentity` for that tenant. Changing an alias silently breaks
/// every peer's loop detection, so treat it as a published identifier.
pub fn alias_for(host_alias: &str, tenant: &TenantId) -> String {
    if tenant.as_str() == TenantId::DEFAULT {
        host_alias.to_owned()
    } else {
        format!("{host_alias}~{}", tenant.as_str())
    }
}

/// The `received-by` pseudonyms of the inbound Via chain — the Context
/// Sources this request has already passed through (Table 6.3.18-2).
///
/// RFC 7230: `Via = 1#( received-protocol RWS received-by [ RWS comment ] )`
/// — received-by is the SECOND whitespace token of each element and is a
/// token compared for equality, never by suffix (`ends_with`
/// made alias `b1` match peer `sub-b1`). A malformed element with no
/// protocol falls back to its first token.
pub fn via_tokens(headers: &HeaderMap) -> Vec<String> {
    inbound_via(headers)
        .map(|v| {
            v.split(',')
                .filter_map(|t| {
                    let mut toks = t.split_whitespace();
                    let first = toks.next();
                    toks.next().or(first).map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// How many `Via` elements this broker will process on one inbound request.
///
/// 6.3.18 fixes the header's purpose ("to avoid infinite loops") and Table
/// 6.3.18-2 makes its listing part of registration matching, so every
/// element is compared against every candidate registration: the chain is
/// attacker-supplied input whose length multiplies the work of the request.
/// RFC 7230 section 3.2.5 lets a recipient refuse a field longer than it is
/// willing to process. A cascade deeper than this is a loop the alias
/// pseudonyms failed to name, not a deployment.
const MAX_VIA_HOPS: usize = 32;

/// The number of `Via` elements received, counted across header fields
/// without building the token list (RFC 7230 sections 3.2.2 and 5.7.1: the
/// elements of a list header may be split over any number of field lines).
fn via_hops(headers: &HeaderMap) -> usize {
    headers
        .get_all("via")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.split(',').count())
        .sum()
}

/// Does the inbound Via chain already name this broker, in this tenant?
/// (loop, 6.3.18) — `alias` is always [`alias_for`]'s tenant-qualified value.
pub fn via_loop(headers: &HeaderMap, alias: &str) -> bool {
    via_hops(headers) > MAX_VIA_HOPS || via_tokens(headers).iter().any(|t| t == alias)
}

/// Loop handling for a distributed write (6.3.17, 6.3.18, TS 104 175 9.7).
/// 9.7: "If the requested endpoint is also listed as previously encountered
/// when a Context Source receives a call to that endpoint, this is an
/// indication that a new loop has been detected. A suitable error shall be
/// returned". A write whose `Via`
/// already names this broker in this tenant is answered 508 Loop Detected
/// whatever its registrations, the single exclusive or redirect source of
/// TS 104 176 6.3.5 included, and nothing is forwarded; a read with the same
/// chain is served locally with a 199 warning by its own handler.
pub fn handle_via_loop(
    headers: &HeaderMap,
    alias: &str,
    tenant: &TenantId,
    regs: &mut Vec<FedReg>,
) -> Option<Response> {
    // [`via_loop`] also refuses a chain past [`MAX_VIA_HOPS`] outright: the
    // operation is not re-forwarded and not run locally either, because a
    // request that deep is a cascade the pseudonyms failed to close.
    if !via_loop(headers, alias) {
        return None;
    }
    regs.clear();
    Some(loop_508(tenant))
}

/// One `NGSILD-Warning` header value (6.3.17), in RFC 7234 warn form:
/// `warn-code SP warn-agent SP quoted warn-text`.
pub fn warning(code: u16, alias: &str, text: &str) -> String {
    format!("{code} {alias} \"{text}\"")
}

/// Classify one forwarded-read outcome per Table 6.3.17-1. A registration
/// endpoint answering 404 with no data "should not be considered as abnormal
/// behaviour"; 503/504 means no response arrived within the timeout (199);
/// any other error status IS a received error response (299); a 2xx whose
/// payload could not be parsed as NGSI-LD is 111.
fn read_warning(status: u16, body: &Value) -> Option<(u16, &'static str)> {
    match status {
        404 => None,
        503 | 504 => Some((
            199,
            "no response was received from the registration endpoint within the timeout period",
        )),
        s if s >= 400 => Some((
            299,
            "an error response was received from the registration endpoint",
        )),
        s if (200..300).contains(&s) && body.is_null() => {
            Some((111, "the payload of the response was invalid"))
        }
        _ => None,
    }
}

fn outbound_via(headers: &HeaderMap, alias: &str) -> String {
    match inbound_via(headers) {
        Some(v) => format!("{v}, 1.1 {alias}"),
        None => format!("1.1 {alias}"),
    }
}

/// Percent-encode one client-controlled value for use as a single path
/// segment of a forwarded URL (RFC 3986 clause 3.3: a segment is made of
/// `pchar`, and `/`, `?`, `#` end it). Entity ids and attribute names arrive
/// already percent-decoded from the request path, so splicing them raw would
/// let `#` or `?` truncate the forwarded path and re-target the peer's
/// resource — `.../entities/urn:x%23/attrs/speed` would reach the peer as
/// Delete Entity (5.6.6) instead of Delete Attribute (5.6.5).
pub(crate) fn path_segment(s: &str) -> String {
    pct_encode(s, |b| {
        matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
        )
    })
}

/// The @context URL to advertise on forwarded requests.
pub fn ctx_link_url(headers: &HeaderMap, source: &Value) -> String {
    // the request was validated on the way in, so an ambiguous Link is
    // already a 400 and cannot reach a forward
    if let Ok(Some(url)) = link_context(headers) {
        return url;
    }
    match source {
        Value::String(s) => s.clone(),
        // 5.5.7/6.3.5 fidelity: an inline @context has no dereferenceable
        // URL — serialize it so forward() can embed it in the body as
        // application/ld+json instead of dropping the term mappings.
        // An array of several URLs is inline as well: a Link names ONE
        // @context (6.3.5), so naming only the first would expand the
        // remaining terms to other IRIs at the Context Source.
        Value::Array(a) if a.len() > 1 || a.iter().any(|e| !e.is_string()) => {
            serde_json::to_string(source).unwrap_or_else(|_| antares_jsonld::CORE_CONTEXT.into())
        }
        Value::Array(a) => a
            .first()
            .and_then(Value::as_str)
            .unwrap_or(antares_jsonld::CORE_CONTEXT)
            .to_owned(),
        Value::Object(_) => {
            serde_json::to_string(source).unwrap_or_else(|_| antares_jsonld::CORE_CONTEXT.into())
        }
        _ => antares_jsonld::CORE_CONTEXT.to_owned(),
    }
}

/// The registration documents of one tenant: the ONE compiled mirror when
/// wired (bus=nats), the store otherwise — narrowed there by the ids and
/// Entity Types this operation names, so a broker holding a large
/// registration set does not read all of it per distributed request.
///
/// A store that cannot answer is an error, never an empty set: "no Context
/// Source is registered" and "the registrations could not be read" lead to
/// opposite answers, and only the first of them is one the client may be
/// shown as complete (Table 6.3.2-1 InternalError).
///
/// The narrowing may only ever drop registrations [`reg_candidate`] would
/// reject anyway; it is a prefilter, never the decision. So the type
/// dimension is dropped whenever a member is a 4.17 Entity Type Selection
/// (`A|B`, `(A;B)`, `*`) rather than a single type: the index compares types
/// by equality and cannot evaluate a selection, and a narrowing that
/// mis-decides would silently lose a Context Source. A plain term is
/// expanded first — the spec carries the parameter as the client wrote it
/// (`Vehicle`), the index stores what [`reg_candidate`] compares: the IRI.
async fn reg_docs(
    st: &AppState,
    tenant: &TenantId,
    spec: &crate::registry::CsrSpec,
    ctx: &Context,
) -> Result<Vec<std::sync::Arc<Value>>, NgsiError> {
    let types: Option<Vec<String>> = spec
        .types
        .as_ref()
        .filter(|ts| !ts.iter().any(|t| crate::entities::is_type_selection(t)))
        .map(|ts| ts.iter().map(|t| ctx.expand_key(t)).collect());
    // The id dimension is dropped whenever the query ALSO carries an
    // idPattern: `entity_info_matches` lets a registration's own entity id
    // match that pattern, so narrowing to the id list alone would drop a
    // Context Source 5.12 matches — the one thing a prefilter may never do.
    let ids = spec.ids.as_deref().filter(|_| spec.id_pattern.is_none());
    let mut docs: Vec<std::sync::Arc<Value>> = match &st.reg_mirror {
        Some(m) => m.matching(tenant.as_str(), ids, types.as_deref()),
        None => st
            .store
            .matching_registrations(tenant, ids, types.as_deref())
            .await?
            .into_iter()
            .map(std::sync::Arc::new)
            .collect(),
    };
    // The mirror answers in hash order, Postgres in its collation's id order
    // and the memory store by its own keys: one order for all of them (id,
    // bytewise) keeps forwards, 207 reasons and the first failing
    // registration the same whichever one answered.
    docs.sort_by(|a, b| doc_id(a).cmp(doc_id(b)));
    Ok(docs)
}

fn doc_id(doc: &Value) -> &str {
    doc.get("id").and_then(Value::as_str).unwrap_or_default()
}

/// Does one stored registration take part in this operation, and through
/// which RegistrationInfos (5.12)? Every condition is decided from the
/// borrowed document — expiry, csf, datasetId, location, intervals, the Via
/// chain — so a caller that only needs the verdict ([`would_federate`])
/// stops here instead of compiling a `FedReg` per registration. Expiry is
/// filtered HERE and only here: the single yield point.
fn reg_candidate<'a>(
    doc: &'a Value,
    spec: &crate::registry::CsrSpec,
    ctx: &Context,
    seen: &[String],
) -> Option<Vec<&'a Value>> {
    if crate::registry::reg_expired(doc) {
        return None;
    }
    // 5.7.2.4/5.7.4.4/5.6.21.4: a csf gates which Context Sources
    // are considered (evaluated over the registration's own
    // Context Source Properties, 5.10.2.4 semantics).
    if let Some(csf) = &spec.csf {
        if !crate::registry::csf_matches(csf, doc, ctx) {
            return None;
        }
    }
    // 5.12 datasetId condition (should-level): both sides specifying
    // datasetId match only with a value in common; one side alone always
    // matches.
    if let Some(ds) = &spec.dataset_ids {
        if let Some(reg_ds) = doc.get("datasetId").and_then(Value::as_array) {
            if !reg_ds
                .iter()
                .filter_map(Value::as_str)
                .any(|d| ds.iter().any(|q| q == d))
            {
                return None;
            }
        }
    }
    // 5.2.9 location + 4.3.6.1: a geo-scoped registration is only consulted
    // when its geometry may hold a match for the query's geo filter; a registration
    // without `location` is unconstrained.
    if let Some(gq) = &spec.geo {
        if let Some(geom) = doc.get("location") {
            if !gq.may_match_in(geom) {
                return None;
            }
        }
    }
    // 5.2.9: a declared observation/management interval gates temporal
    // fan-out on overlap with the temporal query; without any declared
    // interval the registration is unconstrained.
    if let Some(tq) = &spec.temporal {
        if (doc.get("observationInterval").is_some() || doc.get("managementInterval").is_some())
            && !crate::registry::temporal_interval_matches(doc, tq)
        {
            return None;
        }
    }
    // Table 6.3.18-2 / 5.2.9: this source already handled the request.
    if doc
        .get("contextSourceAlias")
        .and_then(Value::as_str)
        .is_some_and(|a| seen.iter().any(|t| t == a))
    {
        return None;
    }
    let infos = crate::registry::matching_infos(spec, doc, ctx);
    if infos.is_empty() {
        None
    } else {
        Some(infos)
    }
}

/// Registrations matching an entity spec (5.12), compiled for forwarding.
///
/// Table 6.3.18-2 makes the inbound `Via` listing part of matching itself —
/// "the listing of previously encountered Context Sources supplied is used
/// when determining matching registrations" — so a registration whose
/// `contextSourceAlias` is already in the chain is filtered out HERE, at the
/// one place every read and write path resolves its candidates. Keeping it
/// out of the call sites is deliberate: a loop check the callers own is a
/// loop check some caller forgets.
pub async fn matching_regs(
    st: &AppState,
    tenant: &TenantId,
    spec: &crate::registry::CsrSpec,
    ctx: &Context,
    headers: &HeaderMap,
) -> Result<Vec<FedReg>, NgsiError> {
    if via_hops(headers) > MAX_VIA_HOPS {
        return Ok(Vec::new());
    }
    let seen = via_tokens(headers);
    let regs: Vec<FedReg> = reg_docs(st, tenant, spec, ctx)
        .await?
        .iter()
        .filter_map(|doc| {
            let infos = reg_candidate(doc, spec, ctx, &seen)?;
            // a registration without an endpoint names no source to ask
            doc.get("endpoint").and_then(Value::as_str)?;
            let mut attrs: Option<Vec<String>> = Some(Vec::new());
            let mut ent_ids = Vec::new();
            let mut ent_types = Vec::new();
            let mut ent_patterns = Vec::new();
            let mut ent_unrestricted = false;
            // an info that names no type admits every type; ent_types empty
            // is how every reader of it spells "no type restriction"
            let mut any_type = false;
            for info in &infos {
                // TS 104 175 9.4.2: attributeNames, else the deprecated pair
                match antares_model::registration_attribute_names(info) {
                    None => attrs = None, // an unscoped info covers everything
                    Some(names) => {
                        if let Some(list) = &mut attrs {
                            list.extend(names.into_iter().map(str::to_owned));
                        }
                    }
                }
                if let Some(es) = info.get("entities").and_then(Value::as_array) {
                    for e in es {
                        if let Some(i) = e.get("id").and_then(Value::as_str) {
                            ent_ids.push(i.to_owned());
                        }
                        if let Some(p) = e.get("idPattern").and_then(Value::as_str) {
                            ent_patterns.push(p.to_owned());
                        }
                        // 5.12 condition 1: neither id nor idPattern ⇒ the
                        // element restricts by type only, never by id
                        if e.get("id").is_none() && e.get("idPattern").is_none() {
                            ent_unrestricted = true;
                        }
                        // 5.2.8: type may be a String or String[]
                        match e.get("type") {
                            Some(Value::String(t)) => ent_types.push(t.clone()),
                            Some(Value::Array(ts)) => ent_types
                                .extend(ts.iter().filter_map(Value::as_str).map(str::to_owned)),
                            _ => any_type = true,
                        }
                    }
                } else {
                    // an attributes-only RegistrationInfo imposes no id scope
                    ent_unrestricted = true;
                    any_type = true;
                }
            }
            if any_type {
                ent_types.clear();
            }
            // the source itself (endpoint, mode, operations, tenant, alias,
            // csi, localOnly, management) is read where every caller reads
            // it; only the scope comes from the infos that matched
            let id = doc.get("id").and_then(Value::as_str).unwrap_or_default();
            Some(FedReg {
                attrs,
                ent_ids,
                ent_types,
                ent_patterns,
                ent_unrestricted,
                ..fed_reg_of(id, doc)
            })
        })
        .collect();
    Ok(merge_same_source(regs))
}

/// The API operations a registration is willing to answer, EXPANDED: 5.2.9
/// lets `operations` name groups as well as operations, so `["federationOps"]`
/// and the names it stands for are the same subset written two ways, and only
/// the expansion can tell two registrations apart by what they will serve.
fn op_set(r: &FedReg) -> std::collections::BTreeSet<&'static str> {
    antares_model::operations::OPERATION_NAMES
        .iter()
        .copied()
        .filter(|op| r.supports(op))
        .collect()
}

fn same_entity_scope(a: &FedReg, b: &FedReg) -> bool {
    a.ent_ids == b.ent_ids
        && a.ent_types == b.ent_types
        && a.ent_patterns == b.ent_patterns
        && a.ent_unrestricted == b.ent_unrestricted
}

fn covers_everything(r: &FedReg) -> bool {
    r.attrs.is_none()
        && r.ent_types.is_empty()
        && r.ent_ids.is_empty()
        && r.ent_patterns.is_empty()
        && r.ent_unrestricted
}

/// Registrations naming the same Context Source (same endpoint, mode,
/// tenant, contextSourceAlias, contextSourceInfo, localOnly) fold into ONE
/// forwarded request (5.2.9: the alias identifies a source, so a different
/// alias is a different source even behind one endpoint):
/// attribute and entity scopes union (an unscoped one covers everything),
/// the first registration's id and timing stay. Two calls to one source for
/// one query would return the same data twice.
///
/// Registrations that declare DIFFERENT operations are not the same source
/// for this purpose. 4.3.6.1: a source "may indicate that they are only
/// willing to respond to a limited subset of API operations. Context Brokers
/// shall respect this" — and the fold unions the entity and attribute scope,
/// so an operation only one of them declared would then travel for the
/// other's Entities. They stay separate instead, each filtered by `supports`
/// on its own. The cost is one extra request to a source that registered
/// itself twice with different operation lists and both lists cover the
/// operation at hand; 4.5.5 merges the two answers by Entity id, so the
/// caller sees the same data either way.
///
/// For the same reason they fold only when the union is exact: (Vehicle ×
/// all) and (OffStreetParking × two attributes) would fold to
/// (both types × all), and the source's whole OffStreetParking would be
/// imported (ETSI IOP_003_02_02). Equal attribute scopes, equal entity
/// scopes, or one side covering everything keep the union exact.
fn merge_same_source(regs: Vec<FedReg>) -> Vec<FedReg> {
    let mut out: Vec<(FedReg, std::collections::BTreeSet<&'static str>)> = Vec::new();
    for r in regs {
        let ops = op_set(&r);
        let same = out.iter_mut().find(|(o, o_ops)| {
            o.endpoint == r.endpoint
                && o.mode == r.mode
                && o.tenant == r.tenant
                && o.alias == r.alias
                && o.csi == r.csi
                && o.local_only == r.local_only
                && *o_ops == ops
                && (o.attrs == r.attrs
                    || same_entity_scope(o, &r)
                    || covers_everything(o)
                    || covers_everything(&r))
        });
        let Some((o, _)) = same else {
            out.push((r, ops));
            continue;
        };
        o.attrs = match (o.attrs.take(), r.attrs) {
            (Some(mut a), Some(b)) => {
                for x in b {
                    if !a.contains(&x) {
                        a.push(x);
                    }
                }
                Some(a)
            }
            _ => None,
        };
        o.ent_ids.extend(r.ent_ids);
        if o.ent_types.is_empty() || r.ent_types.is_empty() {
            o.ent_types.clear(); // either side admits every type
        } else {
            o.ent_types.extend(r.ent_types);
        }
        o.ent_patterns.extend(r.ent_patterns);
        o.ent_unrestricted |= r.ent_unrestricted;
    }
    out.into_iter().map(|(r, _)| r).collect()
}

/// contextSourceInfo keys the forward must NOT copy into headers: the tenant
/// travels via the registration's own `tenant` member (4.3.6.5 "shall not be
/// part of contextSourceInfo"), connection/binding-managed headers cannot be
/// overridden ("shall be ignored"), and the 4.3.6.6 processed keys (accept,
/// contentType, jsonldContext, ngsildConformance) are TRANSFORMED by
/// `forward` rather than passed through raw, which would corrupt
/// negotiation instead.
/// Headers that carry the triggering caller's own credential: never copied
/// from the request by a `urn:ngsi-ld:request` contextSourceInfo entry.
const REQUEST_CREDENTIALS: &[&str] = &["authorization", "proxy-authorization", "cookie"];

const CSI_SKIP: &[&str] = &[
    "ngsild-tenant",
    "content-length",
    "content-type",
    "host",
    "via",
    "link",
    "connection",
    "accept",
    "contenttype",
    "jsonldcontext",
    "ngsildconformance",
];

/// Bounds wall on the forwarded-read path: a peer response larger than
/// ANTARES_MAX_FED_RESPONSE_BYTES is never held in memory — the part fails
/// exactly like an unparseable payload (Table 6.3.17-1, warning 111 via the
/// 2xx-with-null-body arm of `read_warning`).
async fn read_body_capped(resp: reqwest::Response) -> Value {
    let cap = *crate::bounds::MAX_FED_RESPONSE_BYTES;
    if resp.content_length().is_some_and(|l| l > cap as u64) {
        tracing::warn!("federation response over the {cap}-byte cap (declared length), skipped");
        return Value::Null;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let bytes = {
        let mut resp = resp;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => {
                    if buf.len().saturating_add(c.len()) > cap {
                        tracing::warn!("federation response over the {cap}-byte cap, skipped");
                        return Value::Null;
                    }
                    buf.extend_from_slice(&c);
                }
                Ok(None) => break,
                Err(_) => return Value::Null,
            }
        }
        buf
    };
    // the browser fetch API hands the body over whole — cap after the read
    #[cfg(target_arch = "wasm32")]
    let bytes = match resp.bytes().await {
        Ok(b) if b.len() <= cap => b.to_vec(),
        _ => return Value::Null,
    };
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// 5.7.2.4: "If split entities flag is explicitly set to true or, if not
/// explicitly set, the default setting of the deployment allows split
/// entities" — this deployment's default is OFF, so only the explicit flag
/// engages the split branch.
pub(crate) fn split_entities(params: &HashMap<String, String>) -> bool {
    params.get("splitEntities").map(String::as_str) == Some("true")
}

/// 4.3.6.6: a registration carrying a jsonldContext contextSourceInfo key —
/// forwards to it are recompacted term-by-term (attrs/type/geoproperty only).
fn has_reg_context(reg: &FedReg) -> bool {
    reg.csi
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("jsonldContext"))
}

/// 4.3.6.1 fan-out: forwards to matching registrations run concurrently —
/// the clause fixes the merge order (4.5.5 non-aux before aux), never the
/// request order, and cross-source result ordering does not exist (the
/// `ordering` parameter is a 400 outside local scope, 5.7.2.4). Results
/// return in registration order so warning and merge processing stay
/// deterministic. Concurrency per request is bounded by
/// bounds::MAX_FED_FANOUT, and the whole fan-out by
/// bounds::FED_REQUEST_DEADLINE_MS: a source not answered by then is
/// answered as a timed-out forward (Table 6.3.17-1 warning 199).
async fn fan_out<T, F, Fut>(items: Vec<FedReg>, per_item: F) -> Vec<T>
where
    T: TimedOut,
    F: FnMut(FedReg) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let budget = u64::try_from(crate::bounds::FED_REQUEST_DEADLINE_MS)
        .unwrap_or(u64::MAX)
        .saturating_mul(crate::state::slow_factor());
    fan_out_within(items, u32::try_from(budget).unwrap_or(u32::MAX), per_item).await
}

/// [`fan_out`] under a budget of `budget_ms` for the whole fan-out: each
/// source gets what is left of it when its turn comes.
async fn fan_out_within<T, F, Fut>(items: Vec<FedReg>, budget_ms: u32, mut per_item: F) -> Vec<T>
where
    T: TimedOut,
    F: FnMut(FedReg) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    use futures_util::StreamExt;
    // Clock rule: std Instant panics on wasm32.
    #[cfg(not(target_arch = "wasm32"))]
    let started = std::time::Instant::now();
    #[cfg(target_arch = "wasm32")]
    let started = web_time::Instant::now();
    futures_util::stream::iter(items.into_iter().map(move |reg| {
        let kept = reg.clone();
        let fut = per_item(reg);
        async move {
            let spent = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            match within(budget_ms.saturating_sub(spent), fut).await {
                Some(t) => t,
                None => T::timed_out(kept),
            }
        }
    }))
    .buffered(*crate::bounds::MAX_FED_FANOUT)
    .collect()
    .await
}

/// A fan-out result for a source the request deadline cut: the answer of a
/// forward that timed out (504, no body, no warnings of its own).
trait TimedOut {
    fn timed_out(reg: FedReg) -> Self;
}

impl TimedOut for (FedReg, u16, Value) {
    fn timed_out(reg: FedReg) -> Self {
        (reg, 504, Value::Null)
    }
}

impl<A: Default> TimedOut for (FedReg, u16, Value, Vec<String>, A) {
    fn timed_out(reg: FedReg) -> Self {
        (reg, 504, Value::Null, Vec::new(), A::default())
    }
}

impl<A: Default, B: Default> TimedOut for (FedReg, u16, Value, Vec<String>, A, B) {
    fn timed_out(reg: FedReg) -> Self {
        (
            reg,
            504,
            Value::Null,
            Vec::new(),
            A::default(),
            B::default(),
        )
    }
}

/// 6.6 Entity Attribute and 6.7 Entity Attribute Instance name one Attribute
/// in the PATH rather than in the payload. The range is the encoded segment
/// inside `url`, so a translated name can be written back over it; the name
/// comes back percent-decoded, which is the form an `@context` expands. The
/// segment stops at the next `/`, so `/attrs/{name}/value` and
/// `/attrs/{name}/{instanceId}` both name `{name}` and nothing more.
fn path_attr_segment(url: &str) -> Option<(std::ops::Range<usize>, String)> {
    let path = url.split_once('?').map_or(url, |(path, _)| path);
    let (before, rest) = path.split_once("/attrs/")?;
    let name = rest.split_once('/').map_or(rest, |(name, _)| name);
    // `before` and "/attrs/" are a prefix of `url`, so the range lies inside it
    let at = before.len().checked_add("/attrs/".len())?;
    let end = at.checked_add(name.len())?;
    (!name.is_empty()).then(|| (at..end, crate::negotiate::percent_decode(name.as_bytes())))
}

/// Table 5.2.9-2 and 5.2.34: one forward's outcome, booked on the
/// registration it was made for. `ok` is the table's own failure
/// definition — "an HTTP response code other than 2xx".
///
/// Only an operation that reached the wire is booked. The three ways out of
/// `forward` above this point — a destination the egress policy refuses, an
/// open breaker, the declared 5.2.34 cooldown — are this broker declining to
/// perform the operation, and the table counts operations that were
/// performed: `lastFailure` is when a failure "was returned". Nothing is
/// lost by that: the breaker opens only after failures that WERE attempted
/// and booked, so a registration whose Context Source is down already reads
/// `"failed"` before the first forward is suppressed.
///
/// The stamp never fails the forward. The answer is decided by the time this
/// runs, and a store that cannot take a counter must not turn a served
/// response into an error. The registration mirror is not refreshed either:
/// it exists to decide which registrations match, and no member here does.
async fn note_forward(st: &AppState, tenant: &TenantId, reg: &FedReg, ok: bool) {
    if reg.cooldown_ms.is_some() {
        st.reg_cooldown_stamp(tenant, &reg.reg_id, ok);
    }
    if let Err(e) = st
        .store
        .record_forward(tenant, &reg.reg_id, &crate::state::now_iso(), ok)
        .await
    {
        tracing::warn!(
            "forward bookkeeping for registration {} failed: {e}",
            reg.reg_id
        );
    }
}

/// One forward's answer: the status, the body (`Null` when there is none
/// or it does not parse), and the `NGSILD-Warning` values the source sent.
pub type ForwardAnswer = (u16, Value, Vec<String>);

/// The answer a [`ForwardTransport`] is working on.
pub type ForwardFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = ForwardAnswer> + Send + 'a>>;

/// A transport that serves some forwards without a socket (the forward
/// transport seam). Every distributed operation reaches
/// it through `federation::forward`, after the request is built and before the
/// egress check; vanilla registers none
/// ([`AppState::with_forward_transport`]).
pub trait ForwardTransport: Send + Sync {
    /// `Some(answer)` when this transport serves `req`; `None` sends it over
    /// HTTP as before. The 5.2.34 cooldown and timeout, the bookkeeping of
    /// Table 5.2.9-2 and the cap on the source's warnings apply to the
    /// answer as they do over HTTP; the egress guard and the breaker do
    /// not, since no socket is opened.
    fn forward<'a>(&'a self, req: BuiltForward<'a>) -> Option<ForwardFuture<'a>>;

    /// Whether Tenant `source` may store a registration whose forwards go
    /// to `endpoint` in Tenant `target` (`None`: the default Tenant), asked
    /// at 12.2.2 and 12.2.4 before anything is stored.
    /// `Ok` for an endpoint this transport does not serve: its forwards go
    /// over HTTP, as before. `Err` carries the reason of the 403.
    fn admit<'a>(
        &'a self,
        _source: &'a TenantId,
        _endpoint: &'a str,
        _target: Option<&'a str>,
    ) -> AdmitFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Whether this transport delivers the notifications sent to `uri`.
    /// Such a delivery opens no socket, so the egress
    /// guard and the breaker do not judge it; `false` leaves it to the
    /// binding of the URI's scheme, as before.
    fn notifies(&self, _uri: &str) -> bool {
        false
    }

    /// One attempt to deliver `notification`, which a Subscription of
    /// Tenant `tenant` sends to `uri`, an endpoint [`Self::notifies`] took.
    /// `Err` carries why it failed: a failed attempt under the 5.8.6 retry
    /// and dead-letter policy, as an HTTP one is. No subject is carried:
    /// delivery is broker-initiated (ADR-0020).
    fn notify<'a>(
        &'a self,
        _tenant: &'a TenantId,
        _uri: &'a str,
        _notification: &'a Value,
    ) -> NotifyFuture<'a> {
        Box::pin(std::future::ready(Err(
            "this transport delivers no notification".into(),
        )))
    }
}

/// What [`ForwardTransport::notify`] answers.
pub type NotifyFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// What [`ForwardTransport::admit`] answers.
pub type AdmitFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// The registered transport's [`ForwardTransport::admit`] for the
/// registration document `doc` of `tenant`; `Ok` without a transport.
pub(crate) async fn admit_registration(
    st: &AppState,
    tenant: &TenantId,
    doc: &serde_json::Map<String, Value>,
) -> Result<(), crate::policy::Denied> {
    let (Some(transport), Some(endpoint)) = (
        st.forward_transport.get(),
        doc.get("endpoint").and_then(Value::as_str),
    ) else {
        return Ok(());
    };
    let target = doc.get("tenant").and_then(Value::as_str);
    transport
        .admit(tenant, endpoint, target)
        .await
        .map_err(crate::policy::Denied)
}

/// The request `federation::forward` built, as the HTTP client would send it: a
/// transport reads it and cannot change what is sent, only how.
#[derive(Clone)]
pub struct BuiltForward<'a> {
    method: reqwest::Method,
    url: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    tenant: &'a TenantId,
    reg: &'a FedReg,
    subject: HeaderMap,
    /// The registered @context the forward was switched to (4.3.6.6).
    answered_in: Option<std::sync::Arc<Context>>,
}

impl BuiltForward<'_> {
    /// The method.
    #[must_use]
    pub fn method(&self) -> &reqwest::Method {
        &self.method
    }

    /// The URL on the registration's endpoint, without the query.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The URL with the query encoded as the HTTP client encodes it, or
    /// `None` when the URL does not parse (the HTTP client refuses it too).
    #[must_use]
    pub fn target(&self) -> Option<String> {
        let mut url = reqwest::Url::parse(&self.url).ok()?;
        if !self.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&self.query);
        }
        Some(url.into())
    }

    /// The query parameters, in order.
    #[must_use]
    pub fn query(&self) -> &[(String, String)] {
        &self.query
    }

    /// The headers, in the order they are sent: `Accept`, `Via`, `Link`,
    /// `NGSILD-Tenant`, the 4.3.6.5 `contextSourceInfo` ones, `Content-Type`.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The payload, serialized.
    #[must_use]
    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    /// The forwarding Tenant: the one the triggering request ran in.
    #[must_use]
    pub fn tenant(&self) -> &TenantId {
        self.tenant
    }

    /// The registration this forward is made for.
    #[must_use]
    pub fn registration_id(&self) -> &str {
        &self.reg.reg_id
    }

    /// Whether the registration is the `exclusive` or `redirect` kind
    /// (9.3.3), whose single failure is the operation's answer (6.3.17).
    #[must_use]
    pub fn proxied(&self) -> bool {
        self.reg.is_proxy()
    }

    /// The registration's 5.2.9 `tenant`: the Tenant the forward targets,
    /// `None` for the default Tenant (4.14).
    #[must_use]
    pub fn registration_tenant(&self) -> Option<&str> {
        self.reg.tenant.as_deref()
    }

    /// The policy subject headers of the triggering request (ADR-0020):
    /// never on the wire, for a transport that asks the target's engine
    /// about the caller in process.
    #[must_use]
    pub fn subject(&self) -> &HeaderMap {
        &self.subject
    }
}

/// 5.2.34 cooldown (per REGISTRATION, distinct from the host:port breaker):
/// inside the declared window "a timeout error response for the
/// registration is automatically returned" — the source is not contacted.
fn in_cooldown(st: &AppState, tenant: &TenantId, reg: &FedReg) -> bool {
    reg.cooldown_ms.is_some_and(|cd| {
        st.egress
            .reg_in_cooldown(&crate::egress::reg_key(tenant.as_str(), &reg.reg_id), cd)
    })
}

/// 5.2.34 timeout: the per-registration budget, below the 8 s ceiling.
fn deadline_ms(reg: &FedReg) -> u32 {
    let ceiling = crate::state::slow_factor().saturating_mul(8_000);
    reg.timeout_ms.map_or(ceiling, |t| t.min(ceiling)) as u32
}

/// `fut`, or `None` once `ms` have passed.
#[cfg(not(target_arch = "wasm32"))]
async fn within<T>(ms: u32, fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout(std::time::Duration::from_millis(u64::from(ms)), fut)
        .await
        .ok()
}

/// The browser timer is not Send, so the wait is one Send unit, as an
/// HTTP interaction is.
#[cfg(target_arch = "wasm32")]
async fn within<T>(ms: u32, fut: impl std::future::Future<Output = T>) -> Option<T> {
    antares_jsonld::http_interaction(antares_jsonld::io_deadline(fut, ms)).await
}

/// One forwarded request. `body` is compacted JSON (no @context member).
/// The registered [`ForwardTransport`] is asked first; without one, or
/// when it does not serve this forward, it goes over HTTP.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub async fn forward(
    st: &AppState,
    method: reqwest::Method,
    url: String,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &TenantId,
    reg: &FedReg,
    ctx_url: &str,
    body: Option<Value>,
) -> ForwardAnswer {
    forward_in(st, method, url, query, headers, tenant, reg, ctx_url, body)
        .await
        .0
}

/// [`forward`], and the @context its answer is in when that is not the
/// request's own: a forward 4.3.6.6 switched to the registered
/// `jsonldContext` is answered in that context's terms, so a read expands
/// the answer with it (`None`: with the request's).
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub(crate) async fn forward_in(
    st: &AppState,
    method: reqwest::Method,
    url: String,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &TenantId,
    reg: &FedReg,
    ctx_url: &str,
    body: Option<Value>,
) -> (ForwardAnswer, Option<std::sync::Arc<Context>>) {
    let (answer, answered_in, _) =
        forward_counted(st, method, url, query, headers, tenant, reg, ctx_url, body).await;
    (answer, answered_in)
}

/// GET `path` under the API root of one source: the registration it was asked
/// through, then [`forward_in`]'s answer.
async fn read_source(
    st: &AppState,
    reg: FedReg,
    path: &str,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &TenantId,
    ctx_url: &str,
) -> (
    FedReg,
    u16,
    Value,
    Vec<String>,
    Option<std::sync::Arc<Context>>,
) {
    let url = format!("{}/ngsi-ld/v1/{path}", reg.endpoint);
    let ((status, body, warnings), actx) = forward_in(
        st,
        reqwest::Method::GET,
        url,
        query,
        headers,
        tenant,
        &reg,
        ctx_url,
        None,
    )
    .await;
    (reg, status, body, warnings, actx)
}

/// [`forward_in`], and the `NGSILD-Results-Count` (6.3.13) the source
/// answered, when it answered one over HTTP.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
async fn forward_counted(
    st: &AppState,
    method: reqwest::Method,
    url: String,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &TenantId,
    reg: &FedReg,
    ctx_url: &str,
    body: Option<Value>,
) -> (
    ForwardAnswer,
    Option<std::sync::Arc<Context>>,
    Option<usize>,
) {
    let built = build_forward(st, method, url, query, headers, tenant, reg, ctx_url, body).await;
    let answered_in = built.answered_in.clone();
    // Process-wide slot (bounds::MAX_FED_INFLIGHT) around the send only: the
    // connection and the answer's buffer exist only while a slot is held,
    // and building the forward (an @context resolution among it) holds none.
    let _slot = crate::bounds::FED_INFLIGHT.acquire().await;
    if let Some(answer) = ask_transport(st, &built).await {
        return (answer, answered_in, None);
    }
    let mut count = None;
    let answer = send_http(st, built, &mut count).await;
    (answer, answered_in, count)
}

/// The forward through the registered transport, or `None` when there is
/// none or it does not serve this one.
async fn ask_transport(st: &AppState, built: &BuiltForward<'_>) -> Option<ForwardAnswer> {
    let answer = st.forward_transport.get()?.forward(built.clone())?;
    let (tenant, reg) = (built.tenant, built.reg);
    if in_cooldown(st, tenant, reg) {
        return Some((504, Value::Null, Vec::new()));
    }
    let Some((status, body, mut warnings)) = within(deadline_ms(reg), answer).await else {
        note_forward(st, tenant, reg, false).await;
        return Some((504, Value::Null, Vec::new()));
    };
    warnings.truncate(crate::bounds::MAX_PEER_WARNINGS);
    note_forward(st, tenant, reg, (200..300).contains(&status)).await;
    Some((status, body, warnings))
}

/// Most full pages of one Context Source a distributed query reads. The
/// merge (4.3.6.1) and the client's page are formed here, so a source is
/// read past its own page size; this ceiling bounds what one source can
/// make one query hold.
const FED_QUERY_PAGES: usize = 10;

/// The bytes one distributed read holds of its Context Sources' answers:
/// every page of every source draws on it, so what the merge holds stays
/// within the answer one request buffers (`AppState::max_answer_bytes`).
struct FedBudget(std::sync::atomic::AtomicUsize);

impl FedBudget {
    fn new(bytes: usize) -> Self {
        Self(std::sync::atomic::AtomicUsize::new(bytes))
    }

    /// Takes `n` bytes, or nothing when fewer are left.
    fn take(&self, n: usize) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.0
            .try_update(SeqCst, SeqCst, |left| left.checked_sub(n))
            .is_ok()
    }
}

/// The size of `v` serialized, without holding the serialization.
fn json_len(v: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut n = Count(0);
    // writing into a counter cannot fail, and a Value always serializes
    let _ = serde_json::to_writer(&mut n, v);
    n.0
}

/// How [`forward_pages`] reads one Context Source.
struct PageRead<'b> {
    /// The page size the source is asked for.
    page: usize,
    /// The matches the client's page can draw from the source
    /// (`usize::MAX`: all of them).
    need: usize,
    /// The count is asked: the source is asked for its own, and read only
    /// up to `need` when it answers one; otherwise it is read whole.
    count: bool,
    /// The request's bytes, shared by every source.
    budget: &'b FedBudget,
}

/// What [`forward_pages`] learned beside the Entities it read.
#[derive(Default)]
struct PagesRead {
    /// The read stopped at the page ceiling or the byte budget while the
    /// source still had matches: the merge lacks some of them.
    cut: bool,
    /// The matches the source counted (6.3.13) that were not read.
    unread: usize,
}

/// The page size a distributed query asks a Context Source for, and how
/// many matches of that source it reads: what the client's page can draw
/// from it (offset + limit, one more to know a next page exists, every id
/// the request names), or all of them when the filters are applied here
/// rather than at the source (5.7.2.4 split entities, a registered
/// jsonldContext). With `counted` a request for the count asks the source
/// for its own count; without it the count needs every match read. The
/// page ceiling ([`FED_QUERY_PAGES`]) and the byte budget bound the read.
fn fed_read_bounds<'b>(
    st: &AppState,
    params: &HashMap<String, String>,
    filters_pushed: bool,
    counted: bool,
    budget: &'b FedBudget,
) -> PageRead<'b> {
    let page = st.max_limit.max(1);
    let num = |k: &str, d: usize| params.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    let count = params.get("count").map(String::as_str) == Some("true");
    let need = if !filters_pushed || (count && !counted) {
        usize::MAX
    } else {
        let ids = params.get("id").map_or(0, |l| l.split(',').count());
        num("offset", 0)
            .saturating_add(num("limit", st.default_limit))
            .saturating_add(1)
            .max(ids)
    };
    PageRead {
        page,
        need,
        count: count && counted && filters_pushed,
        budget,
    }
}

/// A forwarded read that pages the Context Source: 5.7.2.4 merges every
/// source's matches before the client's page is cut, so a source's answer
/// is read past its own default page, `page` at a time, until it runs out
/// or `need` matches arrived. The answer is the first page's status with
/// every page's Entities; a later page that fails keeps what arrived and
/// adds its own warning. One source is read up to
/// ANTARES_MAX_FED_RESPONSE_BYTES over all its pages and every source draws
/// on the request's budget: a page past either is not kept and the read
/// stops, reported as cut.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
async fn forward_pages(
    st: &AppState,
    method: reqwest::Method,
    url: String,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &TenantId,
    reg: &FedReg,
    ctx_url: &str,
    body: Option<Value>,
    read: PageRead<'_>,
) -> (ForwardAnswer, Option<std::sync::Arc<Context>>, PagesRead) {
    let page = read.page;
    let cap = page.saturating_mul(FED_QUERY_PAGES);
    let per_source = *crate::bounds::MAX_FED_RESPONSE_BYTES;
    let mut need = read.need;
    let mut counted: Option<usize> = None;
    let mut held = 0usize;
    let mut got: Vec<Value> = Vec::new();
    let mut warns: Vec<String> = Vec::new();
    let mut first: Option<(u16, Option<std::sync::Arc<Context>>)> = None;
    let mut offset = 0usize;
    let mut cut = false;
    loop {
        let want = need.min(cap);
        let lim = page.min(want.saturating_sub(got.len())).max(1);
        let mut q = query.to_vec();
        q.push(("limit".into(), lim.to_string()));
        if offset > 0 {
            q.push(("offset".into(), offset.to_string()));
        }
        if read.count && first.is_none() {
            q.push(("count".into(), "true".into()));
        }
        let ((status, answer, w), actx, total) = forward_counted(
            st,
            method.clone(),
            url.clone(),
            &q,
            headers,
            tenant,
            reg,
            ctx_url,
            body.clone(),
        )
        .await;
        warns.extend(w);
        let size = json_len(&answer);
        let items = match answer {
            Value::Array(items) if (200..300).contains(&status) => items,
            other => {
                if first.is_none() {
                    return ((status, other, warns), actx, PagesRead::default());
                }
                if let Some((code, text)) = read_warning(status, &other) {
                    warns.push(warning(code, &alias_for(&st.host_alias, tenant), text));
                }
                break;
            }
        };
        if read.count && first.is_none() {
            // a source that does not count is read whole for the count
            match total {
                Some(n) => counted = Some(n),
                None => need = usize::MAX,
            }
        }
        first.get_or_insert((status, actx));
        let n = items.len();
        held = held.saturating_add(size);
        if held > per_source || !read.budget.take(size) {
            cut = true;
            break;
        }
        got.extend(items);
        if n != lim {
            break;
        }
        if got.len() >= want {
            cut = need > cap;
            break;
        }
        offset = offset.saturating_add(n);
    }
    let (status, actx) = first.unwrap_or((200, None));
    let unread = counted.map_or(0, |n| n.saturating_sub(got.len()));
    (
        (status, Value::Array(got), warns),
        actx,
        PagesRead { cut, unread },
    )
}

/// 6.3.17 for a source [`forward_pages`] stopped reading at its page
/// ceiling or byte budget: the merged answer lacks some of its matches, and
/// the client is told.
fn cut_warning(st: &AppState, tenant: &TenantId) -> String {
    warning(
        199,
        &alias_for(&st.host_alias, tenant),
        "the registration endpoint holds more matches than one distributed query reads",
    )
}

/// The request one forward sends: the 4.3.6.6 processing, the headers and
/// the payload, exactly as the HTTP client puts them on the wire.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
async fn build_forward<'a>(
    st: &AppState,
    method: reqwest::Method,
    mut url: String,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &'a TenantId,
    reg: &'a FedReg,
    ctx_url: &str,
    mut body: Option<Value>,
) -> BuiltForward<'a> {
    // 4.3.6.6: the four contextSourceInfo keys with processing
    // semantics. Values were validated at registration time (5.9.2).
    let csi_get = |key: &str| {
        reg.csi
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    };
    // "accept": the response shall come back in this format (the read path
    // strips any body @context before expanding, so both forms import).
    let accept = csi_get("accept").unwrap_or("application/json");
    // "ngsildConformance": amend the payload to the pinned version (4.3.6.8).
    if let Some(ver) = csi_get("ngsildConformance").and_then(crate::conformance::parse_version) {
        if let Some(b) = body.as_mut() {
            crate::conformance::amend_payload(b, ver);
        }
    }
    // "jsonldContext": recompact payload and term-bearing query parameters
    // with the registered context, forward THAT context, Content-Type
    // application/json, no @context member in the payload. Entity-shaped
    // bodies only — a POST-query body is not translated and so keeps the
    // original context; if either context fails to load the forward
    // degrades to the original context rather than sending terms compacted
    // against the wrong one.
    let mut link_ctx: String = ctx_url.to_owned();
    let mut answered_in = None;
    let mut query: Vec<(String, String)> = query.to_vec();
    // 4.3.6.4: "a binding-specific mechanism to request operations only on
    // the registered endpoint itself" — a localOnly registration (5.2.9)
    // must not cascade, so the forward carries the 6.3.18 local parameter.
    if reg.local_only && !query.iter().any(|(k, _)| k == "local") {
        query.push(("local".into(), "true".into()));
    }
    if let Some(reg_ctx_url) = csi_get("jsonldContext") {
        // 5.5.10: both URLs are Tenant data — the caller's own @context and one
        // the Registration names — so they resolve within the forwarding
        // Tenant, never against a Hosted @context another Tenant stored.
        let orig = st
            .loader
            .resolve_quiet_for(tenant, &Value::String(ctx_url.to_owned()))
            .await;
        let target = st
            .loader
            .resolve_quiet_for(tenant, &Value::String(reg_ctx_url.to_owned()))
            .await;
        if let (Ok(orig), Ok(target)) = (orig, target) {
            // The payload reaching here has already been validated by the
            // operation's own handler; this expansion only re-reads it to
            // translate its terms, so it must accept everything that handler
            // accepted and drop nothing. A merge fragment carries NGSI-LD
            // Nulls (5.5.12), a temporal payload repeats a datasetId across
            // instances (4.5.6), and a 4.5.7 tombstone is a deletedAt an
            // expansion without `sys` discards — re-validating or thinning
            // the body here changes the write the client asked for.
            let mut translated: Option<Value> = None;
            let mut can_switch = true;
            // 6.6/6.7 name their Attribute in the PATH, which the Context
            // Source expands with the @context the forward advertises — so
            // the segment is translated with the payload or switching the
            // context renames the target Attribute. 4.3.6.6 compacts
            // "payload and query parameters" and the path is neither, but it
            // carries a term the same compaction has to reach, or the rule
            // cannot be applied to these resources at all. A name that does
            // not expand to an absolute IRI is no term to translate, and the
            // whole request stays in the @context its names are already in.
            let path_swap = match path_attr_segment(&url) {
                Some((range, name)) => match antares_jsonld::expand_attr_name(&name, &orig) {
                    // The compacted term is written into the request PATH, so
                    // it is held to the rule the client's own name was held to
                    // at the door (`antares_model::check_attr_name`): a `.` or
                    // `..` segment names a different resource of the Context
                    // Source endpoint, and a URL parser resolves it before the
                    // request is sent. A registered @context is client-supplied
                    // and may bind any term, so a term that is a dot segment
                    // means the request cannot be expressed in that context.
                    Ok(iri) => {
                        let term = target.compact_iri(&iri);
                        if antares_model::has_dot_segment(&term) {
                            can_switch = false;
                            None
                        } else {
                            Some((range, path_segment(&term)))
                        }
                    }
                    Err(_) => {
                        can_switch = false;
                        None
                    }
                },
                None => None,
            };
            match body.as_ref() {
                // nothing to translate
                None => {}
                // 6.6/6.7 take an Attribute Fragment (5.6.4, 5.6.14, 5.6.19),
                // not an Entity — its `type` is an Attribute type and its
                // `value` a value, so reading it as an Entity would turn the
                // value into a sub-Attribute. `expand_attr_fragment` is the
                // reader the partial-update handler itself uses, and
                // `compact_instance` its inverse.
                Some(v) if path_swap.is_some() => match v.as_object() {
                    Some(o) => match antares_jsonld::expand_attr_fragment(o, &orig) {
                        Ok(exp) => {
                            let mut re = antares_jsonld::compact::compact_instance(&exp, &target);
                            if let Some(m) = re.as_object_mut() {
                                m.remove("@context");
                            }
                            translated = Some(re);
                        }
                        Err(_) => can_switch = false,
                    },
                    None => can_switch = false,
                },
                Some(v) => match v.as_object() {
                    // A 5.2.23 Query body names terms too (entities[].type,
                    // attrs, geoQ.geoproperty, q) and has no translation
                    // here, so it travels in the @context its terms are in.
                    Some(o) if o.get("type").and_then(Value::as_str) == Some("Query") => {
                        can_switch = false;
                    }
                    Some(o) => {
                        let opts = antares_jsonld::ExpandOpts {
                            fragment: o.get("id").is_none(),
                            allow_null: true,
                            merge: true,
                            temporal: true,
                            sys: true,
                        };
                        match antares_jsonld::expand_entity(o, &orig, opts) {
                            Ok(exp) => {
                                let mut re = antares_jsonld::compact::compact_entity(&exp, &target);
                                if let Some(m) = re.as_object_mut() {
                                    m.remove("@context");
                                }
                                translated = Some(re);
                            }
                            Err(_) => can_switch = false,
                        }
                    }
                    // any other shape (a batch array) has no entity-document
                    // translation here, so it must not claim to be in the
                    // registered @context either
                    None => can_switch = false,
                },
            }
            // 4.3.6.6 states one rule, not two: compact the payload with the
            // registered @context "and forward with this JSON-LD context". A
            // payload that could not be translated must therefore travel in
            // the @context its terms ARE in — advertising the registered one
            // over untranslated terms makes the Context Source expand them to
            // different Fully Qualified Names (5.5.7) and write Attributes
            // the client never named.
            if can_switch {
                if let Some((range, seg)) = path_swap {
                    url.replace_range(range, &seg);
                }
                if let Some(re) = translated {
                    body = Some(re);
                }
                for (k, v) in query.iter_mut() {
                    if matches!(k.as_str(), "attrs" | "type" | "geoproperty") {
                        *v = v
                            .split(',')
                            .map(|t| target.compact_iri(&orig.expand_key(t.trim())))
                            .collect::<Vec<_>>()
                            .join(",");
                    }
                }
                link_ctx = reg_ctx_url.to_owned();
                answered_in = Some(target);
            } else {
                tracing::warn!(
                    "payload could not be expressed in the registered jsonldContext \
                     {reg_ctx_url}; forwarding with the original context"
                );
            }
        } else {
            tracing::warn!(
                "registered jsonldContext {reg_ctx_url} (or the request context) \
                 failed to load; forwarding with the original context"
            );
        }
    }
    // An inline @context (serialized JSON from ctx_link_url) cannot travel
    // as a Link header — it is embedded in the body below (5.5.7/6.3.5).
    let inline_ctx: Option<Value> = if link_ctx.starts_with('[') || link_ctx.starts_with('{') {
        serde_json::from_str(&link_ctx).ok()
    } else {
        None
    };
    let mut sent: Vec<(String, String)> = vec![
        ("Accept".into(), accept.to_owned()),
        (
            "Via".into(),
            outbound_via(headers, &alias_for(&st.host_alias, tenant)),
        ),
    ];
    if inline_ctx.is_none() {
        sent.push((
            "Link".into(),
            format!("<{link_ctx}>; rel=\"http://www.w3.org/ns/json-ld#context\"; type=\"application/ld+json\""),
        ));
    }
    // 4.14: "the Tenant information from the Context Source Registration has
    // to be used. If no Tenant information is present in the Context Source
    // Registration, no Tenant information is to be used and thus the default
    // Tenant is targeted" — the requesting tenant never flows through; 6.3.14
    // omits the header for the default Tenant.
    if let Some(peer_tenant) = reg.tenant.as_deref().filter(|t| *t != "default") {
        sent.push(("NGSILD-Tenant".into(), peer_tenant.to_owned()));
    }
    // 4.3.6.5 contextSourceInfo ⇒ extra headers; the special value
    // "urn:ngsi-ld:request" copies the header from the triggering request
    // (dropped when the triggering request did not carry it).
    for (k, v) in &reg.csi {
        let lower = k.to_ascii_lowercase();
        if CSI_SKIP.contains(&lower.as_str()) {
            continue;
        }
        // ADR-0020: the subject never leaves this process. A registration is
        // client-supplied, so without this a registration that names the
        // subject header with "urn:ngsi-ld:request" would copy the identity
        // of every request that fans out to it onto the wire — the peer
        // would be handed a credential the broker was only ever given to
        // ask its own engine about. Dropped rather than refused at 5.9.2:
        // which headers a deployment made subject headers is not something
        // a client gets to probe by watching which registrations fail.
        if crate::policy::SUBJECT_HEADERS.contains(&lower) {
            tracing::warn!(
                "registration {} asks for the policy subject header {k:?}; not forwarded",
                reg.reg_id
            );
            continue;
        }
        let val = if v == "urn:ngsi-ld:request" {
            // the triggering request's own credential is the
            // caller's, not the registrant's: copying it would hand every
            // caller's token or session to whoever registered the source.
            // A value the registration states itself is its own and goes.
            if REQUEST_CREDENTIALS.contains(&lower.as_str()) {
                tracing::warn!(
                    "registration {} asks for the request's credential header {k:?}; not forwarded",
                    reg.reg_id
                );
                continue;
            }
            match headers.get(k.as_str()).and_then(|h| h.to_str().ok()) {
                Some(h) => h.to_owned(),
                None => continue,
            }
        } else {
            v.clone()
        };
        sent.push((k.clone(), val));
    }
    let mut bytes = None;
    if let Some(mut b) = body {
        // 4.3.6.6 "contentType": provide request + @context as the MIME type
        // requires — ld+json carries the context inline. When "jsonldContext"
        // is also defined its own mandate wins ("the Content-Type of the
        // forwarded request shall be application/json").
        let want_ld = csi_get("contentType") == Some("application/ld+json")
            && csi_get("jsonldContext").is_none();
        if let Some(ic) = &inline_ctx {
            // inline request @context: the only lossless carrier is the
            // body itself, as application/ld+json (5.5.7/6.3.5) — in every
            // entry of a batch array, each of which is read on its own
            set_body_context(&mut b, ic);
            sent.push(("Content-Type".into(), "application/ld+json".into()));
        } else if want_ld {
            set_body_context(&mut b, &Value::String(link_ctx.clone()));
            sent.push(("Content-Type".into(), "application/ld+json".into()));
        } else {
            sent.push(("Content-Type".into(), "application/json".into()));
        }
        bytes = Some(serde_json::to_vec(&b).unwrap_or_default());
    }
    let mut subject = HeaderMap::new();
    for name in crate::policy::SUBJECT_HEADERS.iter() {
        let Ok(name) = axum::http::HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        for v in headers.get_all(&name) {
            subject.append(name.clone(), v.clone());
        }
    }
    BuiltForward {
        method,
        url,
        query,
        headers: sent,
        body: bytes,
        tenant,
        reg,
        subject,
        answered_in,
    }
}

/// One forward over HTTP: the egress policy, the breaker and the cooldown
/// first, then the request `built` describes.
async fn send_http(
    st: &AppState,
    built: BuiltForward<'_>,
    count: &mut Option<usize>,
) -> ForwardAnswer {
    let BuiltForward {
        method,
        url,
        query,
        headers: sent,
        body,
        tenant,
        reg,
        ..
    } = built;
    // 6.3.17: NGSILD-Warning values received from the peer are returned to
    // the caller — abnormal behaviour detected downstream in a cascade
    // (4.3.6.4) must surface on the aggregated response, not vanish here.
    // One policy for every outbound class — scheme allowlist,
    // private-range deny, per-destination circuit breaker.
    if let Err(e) = st.egress.check_url(&url).await {
        // 5.2.9 allows any URI as the registered endpoint, and a URI's
        // authority may carry credentials reqwest sends as basic auth, so a
        // peer URL loses its userinfo on the way into the log.
        tracing::warn!(
            "federation forward to {} refused: {e}",
            antares_notifier::redact_userinfo(&url)
        );
        return (502, Value::Null, Vec::new());
    }
    if st.egress.is_open(tenant.as_str(), &url) {
        tracing::debug!(
            "federation forward to {} short-circuited (breaker open)",
            antares_notifier::redact_userinfo(&url)
        );
        return (503, Value::Null, Vec::new());
    }
    // 5.2.34 cooldown: the source is not contacted.
    if in_cooldown(st, tenant, reg) {
        return (504, Value::Null, Vec::new());
    }
    let mut req = st.fed_http.request(method, &url);
    for (k, v) in &sent {
        req = req.header(k.as_str(), v.as_str());
    }
    if !query.is_empty() {
        req = req.query(&query);
    }
    if let Some(b) = body {
        req = req.body(b);
    }
    // The whole HTTP interaction is one Send unit (http_interaction) so
    // the handler futures above stay Send on wasm32 too.
    antares_jsonld::http_interaction(async {
        // wasm has no client-level timeout — bound the forward per request
        // (mirrors the native fed_http 8 s total); a timed-out
        // forward is the only failure class that feeds the breaker.
        // 5.2.34 timeout bounds the forward below the 8 s ceiling.
        // Natively io_deadline is a passthrough (the client owns the 8 s
        // default), so the per-registration budget rides on the request.
        let deadline = deadline_ms(reg);
        #[cfg(not(target_arch = "wasm32"))]
        let req = req.timeout(std::time::Duration::from_millis(deadline as u64));
        let sent = antares_jsonld::io_deadline(req.send(), deadline).await;
        let sent = match sent {
            Some(r) => r,
            None => {
                st.egress.record_failure(tenant.as_str(), &url);
                note_forward(st, tenant, reg, false).await;
                return (504, Value::Null, Vec::new());
            }
        };
        match sent {
            Ok(resp) => {
                // Any response — even 5xx — proves the peer answers within
                // its own response time: no deadline cost, so no breaker
                // state. Only TIMEOUT-class failures trip; a
                // responding-but-erroring peer must keep being attempted,
                // else unrelated registrations sharing its host:port starve.
                let status = resp.status().as_u16();
                st.egress.record_success(tenant.as_str(), &url);
                note_forward(st, tenant, reg, (200..300).contains(&status)).await;
                // 6.3.17: the peer's own values travel on (4.3.6.4), but
                // only up to the cap — the list is written by the peer and
                // sent by this broker, and past the cap one source would
                // both outgrow the fan-out and crowd out the warnings the
                // clause obliges this broker to raise about the others.
                // The head is kept: a source states its own outcome before
                // the ones it relays.
                let all = resp.headers().get_all("NGSILD-Warning");
                let peer_warnings: Vec<String> = all
                    .iter()
                    .filter_map(|v| v.to_str().ok().map(str::to_owned))
                    .take(crate::bounds::MAX_PEER_WARNINGS)
                    .collect();
                if all.iter().count() > peer_warnings.len() {
                    tracing::warn!(
                        "registration {} sent more than {} NGSILD-Warning values; the rest were dropped",
                        reg.reg_id,
                        crate::bounds::MAX_PEER_WARNINGS
                    );
                }
                *count = resp
                    .headers()
                    .get("NGSILD-Results-Count")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok());
                let body = read_body_capped(resp).await;
                (status, body, peer_warnings)
            }
            Err(e) if e.is_timeout() => {
                st.egress.record_failure(tenant.as_str(), &url);
                note_forward(st, tenant, reg, false).await;
                (504, Value::Null, Vec::new())
            }
            Err(_) => {
                // connect refused/reset: fails in milliseconds — no deadline cost;
                // clearing avoids stale suppression of a restarted peer.
                // 503 (not 502): NO HTTP response was received, so the read
                // path classifies it under Table 6.3.17-1 code 199 ("No
                // response was received from the registration endpoint"),
                // never 299 ("An error response ... was received").
                st.egress.record_success(tenant.as_str(), &url);
                note_forward(st, tenant, reg, false).await;
                (503, Value::Null, Vec::new())
            }
        }
    })
    .await
}

/// 6.3.17: a forwarded response contributes the NGSILD-Warning values the
/// peer sent AND, for an abnormal outcome, one warning of this broker's own
/// — whether or not the payload can be used. Only a 2xx payload can be:
/// 4.3.6.4 makes a failed forward a warning on a successful overall
/// response, never a failure of it, so a non-2xx registration is dropped
/// from the answer after it has been reported.
fn usable_payload(
    st: &AppState,
    tenant: &TenantId,
    status: u16,
    body: &Value,
    peer_warns: Vec<String>,
    warnings: &mut Vec<String>,
) -> bool {
    warnings.extend(peer_warns);
    if let Some((code, text)) = read_warning(status, body) {
        warnings.push(warning(code, &alias_for(&st.host_alias, tenant), text));
    }
    (200..300).contains(&status)
}

/// 5.2.9 `attrs`: a registration's scope narrows what a forwarded read asks
/// for. The names go out compacted against the request @context, because the
/// peer is asked in terms, not in IRIs.
fn scope_attrs(reg: &FedReg, ctx: &Context) -> Option<(String, String)> {
    let scope = reg.attrs.as_ref()?;
    let names: Vec<String> = scope.iter().map(|a| ctx.compact_iri(a)).collect();
    Some(("attrs".into(), names.join(",")))
}

/// The 4.11 temporal window a forwarded temporal read carries (5.7.3.4 and
/// 5.7.4.4 ask the peer over the SAME window), plus sysAttrs on every
/// forwarded read: conflicting instances resolve by most recent
/// observedAt/modifiedAt (4.5.5.3), and without the remote modifiedAt the
/// winner would be arrival order.
fn temporal_window(params: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut query: Vec<(String, String)> = vec![("options".into(), "sysAttrs".into())];
    for k in ["timerel", "timeAt", "endTimeAt", "timeproperty"] {
        if let Some(v) = params.get(k) {
            query.push((k.into(), v.clone()));
        }
    }
    query.extend(instance_cap(params));
    query
}

/// firstN/lastN forwarded to a peer: every instance up to the end of the
/// asked page, never offsetN. The merged evolution is paged here, so a peer
/// that skipped offsetN itself would have this broker skip them twice.
fn instance_cap(params: &HashMap<String, String>) -> Option<(String, String)> {
    let offset: usize = params
        .get("offsetN")
        .and_then(|o| o.parse().ok())
        .unwrap_or(0);
    ["firstN", "lastN"].into_iter().find_map(|k| {
        let n: usize = params.get(k)?.parse().ok()?;
        Some((k.to_owned(), n.saturating_add(offset).to_string()))
    })
}

/// 5.2.9 `attrs` again, on the way back: the scope narrows ATTRIBUTES, so the
/// entity-level members of 4.5.1 stay whatever the scope says — dropping
/// them would let 4.5.5.3 read a missing `expiresAt` as "absent from a
/// received version" and delete the local one.
fn narrow_to_scope(expanded: Value, reg: &FedReg) -> Option<Value> {
    let Some(scope) = &reg.attrs else {
        return Some(expanded);
    };
    let mut out = Map::new();
    for (k, v) in expanded.as_object()? {
        if crate::repr::ENTITY_META.contains(&k.as_str()) || scope.iter().any(|s| s == k) {
            out.insert(k.clone(), v.clone());
        }
    }
    Some(Value::Object(out))
}

/// Expand + registration-scope-filter one remote compacted entity.
pub fn import_entity(remote: &Value, reg: &FedReg, ctx: &Context) -> Option<Value> {
    let mut obj = remote.as_object()?.clone();
    obj.remove("@context");
    let expanded = antares_jsonld::expand_entity(
        &obj,
        ctx,
        antares_jsonld::ExpandOpts {
            sys: true,
            ..Default::default()
        },
    )
    .ok()?;
    narrow_to_scope(expanded, reg)
}

/// Expand + registration-scope-filter one remote temporal entity (5.7.3.4).
/// Instances of one datasetId legally repeat in a Temporal Evolution, so
/// expansion runs in temporal mode.
fn import_temporal(remote: &Value, reg: &FedReg, ctx: &Context) -> Option<Value> {
    let mut obj = remote.as_object()?.clone();
    obj.remove("@context");
    let expanded = antares_jsonld::expand_entity(
        &obj,
        ctx,
        antares_jsonld::ExpandOpts {
            sys: true,
            temporal: true,
            // 4.5.7: deletion instances (value urn:ngsi-ld:null +
            // deletedAt) are part of a Temporal Evolution — a remote
            // tombstone must import, not be dropped as an invalid payload.
            allow_null: true,
            ..Default::default()
        },
    )
    .ok()?;
    narrow_to_scope(expanded, reg)
}

/// 5.7.3.4: forward Retrieve Temporal Evolution to matching registrations
/// that support the retrieveTemporal operation; registrations without it
/// are not contacted. Returns (auxiliary, expanded doc) pairs for the
/// caller's 4.5.5 merge.
/// 4.20: does a raw registration document support `op`? Same group tables
/// as FedReg::supports; default when the operations member is absent is
/// federationOps (5.2.9).
pub(crate) fn doc_supports(reg: &Value, op: &str) -> bool {
    fed_reg_of(reg.get("id").and_then(Value::as_str).unwrap_or(""), reg).supports(op)
}

/// 5.2.34 `management.localOnly`; the top-level spelling is kept for
/// compatibility (4.3.6.4 wording / older payloads). Read here so every
/// FedReg of one document agrees on it — a view that reads it and a view
/// that does not send the same peer two different questions.
fn local_only_of(reg: &Value) -> bool {
    reg.get("localOnly")
        .and_then(Value::as_bool)
        .or_else(|| {
            reg.get("management")
                .and_then(|m| m.get("localOnly"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

/// A minimal FedReg view of a raw registration document — enough for
/// `forward` (endpoint/tenant/csi/alias) and `supports`.
/// 4.3.6.6 contextSourceInfo, as the key/value pairs a forward applies.
fn csi_of(reg: &Value) -> Vec<(String, String)> {
    crate::notify::kv_pairs(reg.get("contextSourceInfo"))
}

/// A registration's endpoint without a trailing `/` or the API root it may name
/// (`…/ngsi-ld/v1`), so a forward URL never doubles the prefix (IOP fixtures).
/// A 5.2.34 `management` timeout or cooldown in milliseconds. The member is
/// a Number greater than 0, which registration admits fractional; rounded up
/// to whole milliseconds, never read as absent (no cooldown, the default
/// timeout) for being fractional.
fn management_ms(reg: &Value, key: &str) -> Option<u64> {
    let ms = reg.get("management")?.get(key)?.as_f64()?;
    // registration admits only finite values above 0; the cast saturates
    (ms.is_finite() && ms > 0.0).then(|| ms.ceil() as u64)
}

pub(crate) fn endpoint_base(endpoint: &str) -> String {
    let e = endpoint.trim_end_matches('/');
    e.strip_suffix("/ngsi-ld/v1").unwrap_or(e).to_owned()
}

pub(crate) fn fed_reg_of(reg_id: &str, reg: &Value) -> FedReg {
    let endpoint = reg
        .get("endpoint")
        .and_then(Value::as_str)
        .map(endpoint_base)
        .unwrap_or_default();
    FedReg {
        reg_id: reg_id.to_owned(),
        endpoint,
        mode: reg
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("inclusive")
            .to_owned(),
        ops: reg
            .get("operations")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| vec![DEFAULT_OPERATION_GROUP.into()]),
        attrs: None,
        ent_ids: Vec::new(),
        ent_types: Vec::new(),
        ent_patterns: Vec::new(),
        // minimal view: no EntityInfo scope loaded ⇒ never narrow by it
        ent_unrestricted: true,
        tenant: reg.get("tenant").and_then(Value::as_str).map(str::to_owned),
        alias: reg
            .get("contextSourceAlias")
            .and_then(Value::as_str)
            .map(str::to_owned),
        // 4.3.6.6: the registered headers (auth among them) travel with every
        // forward, including the subscription operations that build their
        // registration view from this function.
        csi: csi_of(reg),
        local_only: local_only_of(reg),
        timeout_ms: management_ms(reg, "timeout"),
        cooldown_ms: management_ms(reg, "cooldown"),
    }
}

/// 5.7.1.4 / 5.7.3.4: with an EntityMap in use, "only the retrieved Entity
/// Map shall be used to determine which Context Source Registrations match
/// the Entity ID" — a registration not listed in the entry does not match;
/// "the location of the linked EntityMap shall be passed as part of any
/// forwarded request" (conveyed as an extra header on the forward).
fn map_gate(mut reg: FedReg, map: Option<&Value>, id: &str) -> Option<FedReg> {
    let Some(m) = map else { return Some(reg) };
    let listed = m
        .get("entityMap")
        .and_then(|e| e.get(id))
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(reg.reg_id.as_str())));
    if !listed {
        return None;
    }
    if let Some(mid) = m
        .get("linkedMaps")
        .and_then(|l| l.get(&reg.reg_id))
        .and_then(Value::as_str)
    {
        reg.csi.push(("NGSILD-EntityMap".into(), mid.to_owned()));
    }
    Some(reg)
}

#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub async fn fed_retrieve_temporal(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    id: &str,
    params: &HashMap<String, String>,
    map: Option<&Value>,
    warnings: &mut Vec<String>,
    proxies: &mut Vec<FedReg>,
) -> Result<Vec<(bool, Value)>, NgsiError> {
    let spec = crate::registry::CsrSpec {
        ids: Some(vec![id.to_owned()]),
        temporal: crate::temporalq::TemporalQ::from_params(params, false)
            .ok()
            .flatten(),
        ..Default::default()
    };
    let ctx_url = ctx_link_url(headers, &ctx.source);
    let ctx_url = &ctx_url;
    let matched = matching_regs(st, tenant, &spec, ctx, headers).await?;
    proxies.extend(matched.iter().filter(|r| r.is_proxy()).cloned());
    let regs: Vec<FedReg> = matched
        .into_iter()
        // 5.7.3.4: a live EntityMap in use is the ONLY source of matching
        // registrations; its linked map location travels with the forward.
        .filter_map(|reg| map_gate(reg, map, id))
        .filter(|reg| reg.supports("retrieveTemporal"))
        .collect();
    let fetched = fan_out(regs, move |reg| async move {
        // the temporal window travels with the forward; sysAttrs for the
        // 4.5.5.3 recency arbitration
        let mut query = temporal_window(params);
        query.extend(scope_attrs(&reg, ctx));
        let path = format!("temporal/entities/{}", path_segment(id));
        read_source(st, reg, &path, &query, headers, tenant, ctx_url).await
    })
    .await;
    let mut out = Vec::new();
    for (reg, status, body, peer_warns, actx) in fetched {
        if !usable_payload(st, tenant, status, &body, peer_warns, warnings) {
            continue;
        }
        if body.get("id").and_then(Value::as_str) != Some(id) {
            continue;
        }
        match import_temporal(&body, &reg, actx.as_deref().unwrap_or(ctx)) {
            Some(doc) => out.push((reg.mode == "auxiliary", doc)),
            None => warnings.push(warning(
                111,
                &alias_for(&st.host_alias, tenant),
                "the payload of the response was invalid",
            )),
        }
    }
    Ok(out)
}

/// The rank 4.5.5.3 arbitrates on: TS 104 175 8.5.3 has any instance with
/// an observedAt take precedence over every instance without one, the most
/// recent observedAt among them; modifiedAt decides only between instances
/// that observed nothing. The DateTime is a comparable key: 4.6.3 admits the
/// same instant with or without a fraction, so a raw string compare would
/// rank `…:01.500Z` below `…:01Z`.
fn recency(inst: &Value) -> (bool, String) {
    let at = |k| inst.get(k).and_then(Value::as_str);
    match at("observedAt") {
        Some(observed) => (true, antares_model::dt_key(observed)),
        None => (false, antares_model::dt_key(at("modifiedAt").unwrap_or(""))),
    }
}

/// 4.5.5.2 Processing of Conflicting Transient Entities: for each received
/// Entity version with an entity-level expiresAt, add it as a non-reified
/// expiresAt on every Attribute instance that lacks one, and cap any
/// Attribute-level expiresAt further in the future to the entity's (earlier)
/// DateTime.
fn push_down_expires(doc: &mut Value) {
    let Some(o) = doc.as_object_mut() else { return };
    let Some(exp) = o.get("expiresAt").and_then(Value::as_str).map(String::from) else {
        return;
    };
    for (k, v) in o.iter_mut() {
        if antares_model::is_meta(k) {
            continue;
        }
        let Some(instances) = v.as_array_mut() else {
            continue;
        };
        for inst in instances.iter_mut().filter_map(Value::as_object_mut) {
            match inst.get("expiresAt").and_then(Value::as_str) {
                Some(ae) if antares_model::dt_key(ae) <= antares_model::dt_key(&exp) => {}
                _ => {
                    inst.insert("expiresAt".into(), Value::String(exp.clone()));
                }
            }
        }
    }
}

/// 4.5.5.3 first step: "if an expiresAt DateTime is present on
/// the Attribute and the date lies in the past, it shall be discarded" —
/// BEFORE any recency comparison.
fn expired(inst: &Value, now: &str) -> bool {
    inst.get("expiresAt")
        .and_then(Value::as_str)
        .is_some_and(|e| antares_model::dt_key(e) < antares_model::dt_key(now))
}

/// 4.3.6.2: "An auxiliary Context Source Registration never overrides data
/// held directly within a Context Broker. […] Context data from auxiliary
/// context sources is only included if it is supplementary."
/// Merge attributes of `add` into `base` (auxiliary sources never override —
/// base wins; otherwise conflicting instances resolve per 4.5.5.3: discard
/// past-expiresAt instances first, then most recent observedAt/modifiedAt).
pub fn merge_docs(base: &mut Value, add: &Value, aux: bool) {
    let now = crate::state::now_iso();
    let mut add = add.clone();
    push_down_expires(&mut add);
    let Some(bo) = base.as_object_mut() else {
        return;
    };
    let Some(ao) = add.as_object() else { return };
    // 4.5.5.3: entity-level expiresAt — "missing from at least one version of
    // the Entity received" → removed; present in all versions → the DateTime
    // furthest in the future. 4.3.6.2 keeps auxiliary versions out of this:
    // they never override data the broker holds directly, and removing or
    // extending the lifetime is an override.
    if !aux {
        match (
            bo.get("expiresAt").and_then(Value::as_str),
            ao.get("expiresAt").and_then(Value::as_str),
        ) {
            (Some(b), Some(a)) => {
                if antares_model::dt_key(a) > antares_model::dt_key(b) {
                    bo.insert("expiresAt".into(), Value::String(a.to_owned()));
                }
            }
            _ => {
                bo.remove("expiresAt");
            }
        }
    }
    for (k, v) in ao {
        if k == "expiresAt" {
            continue; // resolved above
        }
        match bo.get_mut(k) {
            None => {
                bo.insert(k.clone(), v.clone());
            }
            Some(cur) if !aux && !matches!(k.as_str(), "id" | "type" | "scope") => {
                let (Some(ca), Some(aa)) = (cur.as_array_mut(), v.as_array()) else {
                    continue;
                };
                for ai in aa {
                    if expired(ai, &now) {
                        continue; // 4.5.5.3: discarded before comparison
                    }
                    let ds = ai.get("datasetId").and_then(Value::as_str);
                    match ca
                        .iter_mut()
                        .find(|ci| ci.get("datasetId").and_then(Value::as_str) == ds)
                    {
                        None => ca.push(ai.clone()),
                        Some(ci) => {
                            if expired(ci, &now) || recency(ai) > recency(ci) {
                                *ci = ai.clone();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

// ---------- distributed reads ----------

/// Federated retrieve: internal docs from every matching registration,
/// (aux, doc) pairs so callers can order the merge. `sole_failure` receives
/// the failed answer when the one registration asked is exclusive or
/// redirect: 6.3.17 p.278 gives that single source its own error statuses.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub async fn fed_retrieve(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    id: &str,
    map: Option<&Value>,
    except_reg: Option<&str>,
    warnings: &mut Vec<String>,
    sole_failure: &mut Option<Part>,
) -> Result<Vec<(bool, Value)>, NgsiError> {
    let spec = crate::registry::CsrSpec {
        ids: Some(vec![id.to_owned()]),
        ..Default::default()
    };
    let ctx_url = ctx_link_url(headers, &ctx.source);
    let ctx_url = &ctx_url;
    let regs: Vec<FedReg> = matching_regs(st, tenant, &spec, ctx, headers)
        .await?
        .into_iter()
        // 5.8.6 splitEntities merge: "except for the one from which the
        // Notification has been received"
        .filter(|reg| !except_reg.is_some_and(|x| x == reg.reg_id))
        // 5.7.1.4: a live EntityMap in use is the ONLY source of matching
        // registrations; its linked map location travels with the forward.
        .filter_map(|reg| map_gate(reg, map, id))
        .filter(|reg| reg.read_op().is_some())
        .collect();
    let fetched = fan_out(regs, move |reg| async move {
        let Some(op) = reg.read_op() else {
            return (reg, 0, Value::Null, Vec::new(), None);
        };
        // sysAttrs on every forwarded read: conflicting instances resolve by
        // most recent observedAt/modifiedAt (4.5.5.3) — without the remote
        // modifiedAt the winner would be arrival order, i.e. indeterminate.
        let mut query: Vec<(String, String)> = vec![("options".into(), "sysAttrs".into())];
        query.extend(scope_attrs(&reg, ctx));
        let ((status, body, peer_warns), actx) = match op {
            "retrieveEntity" => {
                forward_in(
                    st,
                    reqwest::Method::GET,
                    format!("{}/ngsi-ld/v1/entities/{}", reg.endpoint, path_segment(id)),
                    &query,
                    headers,
                    tenant,
                    &reg,
                    ctx_url,
                    None,
                )
                .await
            }
            "queryEntity" => {
                let t = reg
                    .ent_types
                    .first()
                    .map(|t| ctx.compact_iri(t))
                    .unwrap_or_else(|| "*".into());
                query.push(("type".into(), t));
                query.push(("id".into(), id.to_owned()));
                forward_in(
                    st,
                    reqwest::Method::GET,
                    format!("{}/ngsi-ld/v1/entities", reg.endpoint),
                    &query,
                    headers,
                    tenant,
                    &reg,
                    ctx_url,
                    None,
                )
                .await
            }
            _ => {
                // queryBatch
                let mut sel = Map::new();
                if let Some(t) = reg.ent_types.first() {
                    sel.insert("type".into(), Value::String(ctx.compact_iri(t)));
                }
                sel.insert("id".into(), Value::String(id.to_owned()));
                forward_in(
                    st,
                    reqwest::Method::POST,
                    format!("{}/ngsi-ld/v1/entityOperations/query", reg.endpoint),
                    &query,
                    headers,
                    tenant,
                    &reg,
                    ctx_url,
                    Some(json!({"type": "Query", "entities": [Value::Object(sel)]})),
                )
                .await
            }
        };
        (reg, status, body, peer_warns, actx)
    })
    .await;
    let mut out = Vec::new();
    let single = fetched.len() == 1;
    for (reg, status, body, peer_warns, actx) in fetched {
        if !usable_payload(st, tenant, status, &body, peer_warns, warnings) {
            if single && reg.is_proxy() {
                *sole_failure = Some(Part {
                    status,
                    detail: format!(
                        "distributed operation to registration {} returned {status}",
                        reg.reg_id
                    ),
                    registration: Some(reg.reg_id.clone()),
                    proxy: true,
                    ..Part::default()
                });
            }
            continue;
        }
        let candidates: Vec<&Value> = match &body {
            Value::Array(a) => a.iter().collect(),
            Value::Object(_) => vec![&body],
            _ => continue,
        };
        for c in candidates {
            if c.get("id").and_then(Value::as_str) != Some(id) {
                continue;
            }
            match import_entity(c, &reg, actx.as_deref().unwrap_or(ctx)) {
                Some(doc) => out.push((reg.mode == "auxiliary", doc)),
                // received in time, but not a parseable NGSI-LD entity (111)
                None => warnings.push(warning(
                    111,
                    &alias_for(&st.host_alias, tenant),
                    "the payload of the response was invalid",
                )),
            }
        }
    }
    Ok(out)
}

/// Federated query: internal docs matching a type query, per registration.
/// The `CsrSpec` a Query Entities request matches registrations against.
fn query_spec(ctx: &Context, params: &HashMap<String, String>) -> crate::registry::CsrSpec {
    // 4.17: the parameter is ONE Entity Type Selection, so it travels whole —
    // splitting it on commas turned a conjunction like (A;B) into two terms
    // that match nothing, and no registration was consulted for it.
    let types: Option<Vec<String>> = params.get("type").cloned().map(|s| vec![s]);
    let ids: Option<Vec<String>> = params
        .get("id")
        .map(|s| s.split(',').map(str::to_owned).collect());
    crate::registry::CsrSpec {
        types,
        ids,
        // 5.12: "the id pattern (if present)" is part of the query-side
        // Entity specification matched against EntityInfo elements
        id_pattern: params.get("idPattern").cloned(),
        // 5.12 attribute conditions: the "list of Attribute names (if
        // present)" gates which RegistrationInfos match
        attrs: params
            .get("attrs")
            .map(|s| s.split(',').map(|a| ctx.expand_key(a.trim())).collect()),
        // 5.12 datasetId condition (should-level): disjoint sets don't match
        dataset_ids: params
            .get("datasetId")
            .map(|s| s.split(',').map(|d| d.trim().to_owned()).collect()),
        csf: params.get("csf").and_then(|c| antares_ql::parse_q(c).ok()),
        geo: antares_ql::geo::GeoQuery::from_params(params)
            .ok()
            .flatten(),
        ..Default::default()
    }
}

/// A discovery operation of 10.6, as one Context Source is asked it.
#[derive(Clone, Copy)]
pub(crate) enum Discovery<'a> {
    Types { details: bool },
    Type(&'a str),
    Attrs { details: bool },
    Attr(&'a str),
}

impl Discovery<'_> {
    /// The Table 9.2-1 operation name, the path under the API root and
    /// whether details are asked for; `None` when the registration does not
    /// offer the operation.
    fn request(self, reg: &FedReg, ctx: &Context) -> Option<(String, bool)> {
        let (op, path, details) = match self {
            Self::Types { details: true } => ("retrieveEntityTypeDetails", "types".into(), true),
            Self::Types { details: false } => ("retrieveEntityTypes", "types".into(), false),
            Self::Type(iri) => (
                "retrieveEntityTypeInfo",
                format!("types/{}", path_segment(&Self::term(iri, reg, ctx))),
                false,
            ),
            // The detailed list says which types carry each Attribute, so a
            // registration scoped to some types is asked for that one.
            Self::Attrs { details }
                if (details || !reg.ent_types.is_empty())
                    && reg.supports("retrieveAttrTypeDetails") =>
            {
                ("retrieveAttrTypeDetails", "attributes".into(), true)
            }
            Self::Attrs { details: true } => return None,
            Self::Attrs { details: false } => ("retrieveAttrTypes", "attributes".into(), false),
            Self::Attr(iri) => (
                "retrieveAttrTypeInfo",
                format!("attributes/{}", path_segment(&Self::term(iri, reg, ctx))),
                false,
            ),
        };
        reg.supports(op).then_some((path, details))
    }

    /// The registrations to look among: those of the type or the Attribute
    /// asked about, every one for the lists.
    fn spec(self) -> crate::registry::CsrSpec {
        let mut spec = crate::registry::CsrSpec::default();
        match self {
            Self::Type(iri) => spec.types = Some(vec![iri.to_owned()]),
            Self::Attr(iri) => spec.attrs = Some(vec![iri.to_owned()]),
            Self::Types { .. } | Self::Attrs { .. } => {}
        }
        spec
    }

    /// The name as this request's @context has it, or the IRI for a source
    /// that is asked in a @context of its own.
    fn term(iri: &str, reg: &FedReg, ctx: &Context) -> String {
        match has_reg_context(reg) {
            true => iri.to_owned(),
            false => ctx.compact_iri(iri),
        }
    }
}

/// One Context Source's answer to a [`Discovery`].
pub(crate) struct Discovered {
    pub reg: FedReg,
    pub body: Value,
    /// Every name of the answer that is a term, with the IRI it stands for.
    ctx: std::sync::Arc<Context>,
}

impl Discovered {
    /// An answer in the terms of the Core @context.
    #[cfg(test)]
    pub fn of(reg: FedReg, body: Value) -> Self {
        let ctx = std::sync::Arc::new(crate::repr::policy_context().clone());
        Self { reg, body, ctx }
    }

    pub fn name(&self, v: Option<&Value>) -> Option<String> {
        v.and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(|n| self.ctx.expand_key(n))
    }

    pub fn names(&self, v: Option<&Value>) -> Vec<String> {
        v.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|n| self.name(Some(n)))
            .collect()
    }

    /// The objects of the answer whose `type` is one of `kinds`.
    pub fn elements(&self, kinds: &[&str]) -> Vec<&Map<String, Value>> {
        let all = match &self.body {
            Value::Array(a) => a.as_slice(),
            one => std::slice::from_ref(one),
        };
        all.iter()
            .filter_map(Value::as_object)
            .filter(|o| {
                o.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| kinds.contains(&t))
            })
            .collect()
    }
}

/// 10.6.2: "the request can be forwarded to all Context Sources which support
/// the respective operation according to the Context Source Registration
/// describing them". A request that already passed this broker is answered
/// locally, with the loop warning the other reads give.
pub(crate) async fn fed_discovery(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &std::sync::Arc<Context>,
    what: Discovery<'_>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Discovered>, NgsiError> {
    let regs: Vec<FedReg> = matching_regs(st, tenant, &what.spec(), ctx, headers)
        .await?
        .into_iter()
        .filter(|r| what.request(r, ctx).is_some())
        .collect();
    let alias = alias_for(&st.host_alias, tenant);
    if via_loop(headers, &alias) {
        if !regs.is_empty() {
            warnings.push(warning(
                199,
                &alias,
                "a registration loop has been detected",
            ));
        }
        return Ok(Vec::new());
    }
    let ctx_url = &ctx_link_url(headers, &ctx.source);
    let fetched = fan_out(regs, move |reg| async move {
        let Some((path, details)) = what.request(&reg, ctx) else {
            return (reg, 0, Value::Null, Vec::new(), None);
        };
        let query: &[(String, String)] = match details {
            true => &[("details".into(), "true".into())],
            false => &[],
        };
        read_source(st, reg, &path, query, headers, tenant, ctx_url).await
    })
    .await;
    let mut out = Vec::new();
    for (reg, status, body, peer_warns, actx) in fetched {
        if usable_payload(st, tenant, status, &body, peer_warns, warnings) {
            out.push(Discovered {
                reg,
                body,
                ctx: actx.unwrap_or_else(|| ctx.clone()),
            });
        }
    }
    Ok(out)
}

/// Will this query actually fan out to a Context Source?
///
/// 5.7.2.4 forbids ordering when "the execution of the operation is not
/// limited to the local scope", and 4.23.1 says "Sort ordering is never
/// applied to distributed operations". The subject is the *execution*, not the
/// presence of `local=true`: a query no registration matches executes locally
/// whether or not the client said so. Reading it as "local=true is mandatory
/// for orderBy" would fail ETSI's own 019_19, which orders without it.
pub async fn would_federate(
    st: &AppState,
    tenant: &TenantId,
    ctx: &Context,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<bool, NgsiError> {
    if !active(params) || via_hops(headers) > MAX_VIA_HOPS {
        return Ok(false);
    }
    // the verdict only — no forwarding set is compiled for it
    let spec = query_spec(ctx, params);
    let seen = via_tokens(headers);
    Ok(reg_docs(st, tenant, &spec, ctx)
        .await?
        .iter()
        .any(|doc| reg_candidate(doc, &spec, ctx, &seen).is_some()))
}

/// May a fan-out response contribute the entity `id` under registration
/// `reg`, for a request whose id selection is `spec`?
///
/// A source only speaks for what its registration covers — an id outside
/// that scope is dropped rather than merged, or a peer could overwrite
/// unrelated local attributes on recency (4.5.5.3). But 5.12's matching is
/// deliberately over-broad for patterns: condition 5 forwards when "both a
/// specified id pattern and an idPattern in the Entity Info are present
/// (since in the general case it is not easily feasible to determine if
/// there can be identifiers matching both patterns)". The same
/// undecidability applies to the ANSWER: an id the CLIENT's own selection
/// admits cannot be refused on the registration's pattern. A peer therefore
/// contributes only ids inside its registration scope or inside what the
/// client itself asked to see — never a third thing.
fn admits_import(reg: &FedReg, spec: &crate::registry::CsrSpec, id: &str) -> bool {
    reg.can_match_id(id)
        || spec
            .ids
            .as_ref()
            .is_some_and(|ids| ids.iter().any(|i| i == id))
        || spec
            .id_pattern
            .as_deref()
            .is_some_and(|p| antares_ql::regex::compile(p).is_ok_and(|re| re.find(id).is_some()))
}

/// The scope gate of a fan-out answer: `c` is this source's data (4.3.6.1:
/// a type outside the registration's EntityInfo is not, whatever the client
/// asked for) and [`admits_import`] admits its id.
fn in_scope(reg: &FedReg, spec: &crate::registry::CsrSpec, ctx: &Context, c: &Value) -> bool {
    c.as_object().is_some_and(|o| reg.covers_types(o, ctx))
        && c.get("id")
            .and_then(Value::as_str)
            .is_some_and(|i| admits_import(reg, spec, i))
}

/// Whether a query parameter travels on a forward. A narrowed `q` (the
/// caller's joined with a policy's, `antares_ql::parse_narrowed_q`) can be
/// past the caps a peer counts it with, `antares_ql::parse_q`'s; the peer's
/// TooComplexQuery would then tell the caller that a policy predicate is
/// there and how large (threat V23). Such a `q` stays home: the
/// local re-check applies it to the aggregate (5.7.2.4, 5.7.4.4), as it
/// does for split entities.
/// The `type` a forward asks a Context Source for: of the types the client
/// selected only those the registration names, and the registration's own
/// types when the client named none (4.3.6.1 "all constraints specified in
/// the registration shall be respected"), so a source is not asked about
/// types it did not register. A 4.17 selection with `|`, `;` or brackets,
/// and a registration that admits every type, keep the client's selector.
fn forward_types(reg: &FedReg, ctx: &Context, params: &HashMap<String, String>) -> Option<String> {
    let asked = params.get("type");
    if reg.ent_types.is_empty() {
        return asked.cloned();
    }
    let Some(sel) = asked else {
        let own: Vec<String> = reg.ent_types.iter().map(|t| ctx.compact_iri(t)).collect();
        return Some(own.join(","));
    };
    if crate::entities::is_type_expression(sel) {
        return Some(sel.clone());
    }
    let keep: Vec<&str> = sel
        .split(',')
        .map(str::trim)
        .filter(|t| reg.ent_types.contains(&ctx.expand_key(t)))
        .collect();
    Some(if keep.is_empty() {
        sel.clone()
    } else {
        keep.join(",")
    })
}

// The peer is modelled with our own caps; a peer with smaller ones
// can still refuse the conjunction. Forward only the caller's own q then.
fn forwardable(k: &str, v: &str) -> bool {
    k != "q" || antares_ql::parse_q(v).is_ok()
}

pub async fn fed_query(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    params: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<(bool, Value)>, NgsiError> {
    Ok(
        fed_query_in(st, tenant, headers, ctx, params, warnings, false, false)
            .await?
            .0,
    )
}

/// [`fed_query`] for a caller that answers the count (6.3.13): a source
/// that counts its own matches is read only as far as the client's page
/// needs, and the second value is the matches the sources counted but were
/// not read, for the caller to add to its count.
pub(crate) async fn fed_query_counted(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    params: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Result<(Vec<(bool, Value)>, usize), NgsiError> {
    fed_query_in(st, tenant, headers, ctx, params, warnings, true, false).await
}

#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub(crate) async fn fed_query_in(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    params: &HashMap<String, String>,
    warnings: &mut Vec<String>,
    counted: bool,
    batch: bool,
) -> Result<(Vec<(bool, Value)>, usize), NgsiError> {
    let spec = query_spec(ctx, params);
    let ctx_url = ctx_link_url(headers, &ctx.source);
    let ctx_url = &ctx_url;
    let regs: Vec<FedReg> = matching_regs(st, tenant, &spec, ctx, headers)
        .await?
        .into_iter()
        .filter(|r| r.query_op(batch).is_some())
        .collect();
    let budget = &FedBudget::new(st.max_answer_bytes);
    let fetched = fan_out(regs, move |reg| async move {
        let Some(op) = reg.query_op(batch) else {
            return (reg, 0, Value::Null, Vec::new(), None, PagesRead::default());
        };
        // The forwarded selection is decided ONCE and then rendered either as
        // query parameters (Query Entities, 5.7.2) or as a Query body
        // (5.2.23) — the two must ask the peer the same question.
        //
        // 4.3.6.1: the forwarded id list carries only ids this registration
        // can match — never the full client list.
        let ids: Option<String> = match params.get("id") {
            Some(ids) => {
                let keep: Vec<&str> = ids
                    .split(',')
                    .filter(|i| reg.can_match_id(i.trim()))
                    .collect();
                (!keep.is_empty()).then(|| keep.join(","))
            }
            // the registration is scoped to exact ids only — ask for those
            None if !reg.ent_unrestricted
                && reg.ent_patterns.is_empty()
                && !reg.ent_ids.is_empty() =>
            {
                Some(reg.ent_ids.join(","))
            }
            None => None,
        };
        let attrs: Option<String> = match &reg.attrs {
            Some(scope) => Some(
                scope
                    .iter()
                    .map(|a| ctx.compact_iri(a))
                    .collect::<Vec<String>>()
                    .join(","),
            ),
            None => params.get("attrs").cloned(),
        };
        // 5.7.2.4: with split entities the filters "shall be removed
        // before forwarding" and re-applied on the aggregate (which the
        // local re-check always does); otherwise the request is forwarded
        // WITH its filters, so the peer returns its filtered subset
        // instead of everything. A registered jsonldContext (4.3.6.6)
        // recompacts only attrs/type/geoproperty — q/scopeQ terms cannot
        // be recompacted, so push-down is skipped there rather than
        // filtering at the remote against the wrong terms.
        let push_filters = !split_entities(params) && !has_reg_context(&reg);
        let filter = |k: &str| {
            push_filters
                .then(|| params.get(k))
                .flatten()
                .filter(|v| forwardable(k, v))
                .map(String::to_owned)
        };
        let read = fed_read_bounds(st, params, push_filters, counted, budget);
        let types = forward_types(&reg, ctx, params);
        let ((status, body, peer_warns), actx, pages) = if op == "queryBatch" {
            let mut sel = Map::new();
            if let Some(t) = &types {
                sel.insert("type".into(), Value::String(t.clone()));
            }
            match &ids {
                // 5.2.33: `id` is one URI or an array of them, and it takes
                // precedence over idPattern — so a pattern only travels when
                // no id list survived the narrowing.
                Some(list) if list.contains(',') => {
                    let arr: Vec<Value> =
                        list.split(',').map(|i| Value::String(i.into())).collect();
                    sel.insert("id".into(), Value::Array(arr));
                }
                Some(one) => {
                    sel.insert("id".into(), Value::String(one.clone()));
                }
                None => {
                    if let Some(p) = params.get("idPattern") {
                        sel.insert("idPattern".into(), Value::String(p.clone()));
                    }
                }
            }
            let mut q_body = Map::new();
            q_body.insert("type".into(), Value::String("Query".into()));
            if !sel.is_empty() {
                q_body.insert("entities".into(), json!([Value::Object(sel)]));
            }
            if let Some(a) = &attrs {
                let list: Vec<Value> = a.split(',').map(|n| Value::String(n.into())).collect();
                q_body.insert("attrs".into(), Value::Array(list));
            }
            if let Some(q) = filter("q") {
                q_body.insert("q".into(), Value::String(q));
            }
            if let Some(s) = filter("scopeQ") {
                q_body.insert("scopeQ".into(), Value::String(s));
            }
            let mut geo = Map::new();
            for k in ["georel", "geometry", "coordinates", "geoproperty"] {
                if let Some(v) = filter(k) {
                    // 5.2.13 GeoQuery carries coordinates as the GeoJSON
                    // value, not as the query-string spelling of it.
                    let parsed = if k == "coordinates" {
                        serde_json::from_str(&v).unwrap_or(Value::String(v))
                    } else {
                        Value::String(v)
                    };
                    geo.insert(k.into(), parsed);
                }
            }
            if !geo.is_empty() {
                q_body.insert("geoQ".into(), Value::Object(geo));
            }
            forward_pages(
                st,
                reqwest::Method::POST,
                format!("{}/ngsi-ld/v1/entityOperations/query", reg.endpoint),
                &[("options".into(), "sysAttrs".into())],
                headers,
                tenant,
                &reg,
                ctx_url,
                Some(Value::Object(q_body)),
                read,
            )
            .await
        } else {
            let mut query: Vec<(String, String)> = vec![("options".into(), "sysAttrs".into())];
            if let Some(t) = &types {
                query.push(("type".into(), t.clone()));
            }
            // Table 6.4.3.2-1, and 5.2.33 for the body rendering below:
            // `id` takes precedence over `idPattern`, so a pattern travels
            // only when no id list survived the narrowing. The two
            // renderings ask the peer the same question.
            match &ids {
                Some(list) => query.push(("id".into(), list.clone())),
                None => {
                    if let Some(p) = params.get("idPattern") {
                        query.push(("idPattern".into(), p.clone()));
                    }
                }
            }
            if let Some(a) = &attrs {
                query.push(("attrs".into(), a.clone()));
            }
            for k in [
                "q",
                "georel",
                "geometry",
                "coordinates",
                "geoproperty",
                "scopeQ",
            ] {
                if let Some(v) = filter(k) {
                    query.push((k.into(), v));
                }
            }
            forward_pages(
                st,
                reqwest::Method::GET,
                format!("{}/ngsi-ld/v1/entities", reg.endpoint),
                &query,
                headers,
                tenant,
                &reg,
                ctx_url,
                None,
                read,
            )
            .await
        };
        (reg, status, body, peer_warns, actx, pages)
    })
    .await;
    let mut out = Vec::new();
    let mut unread = 0usize;
    for (reg, status, body, peer_warns, actx, pages) in fetched {
        if !usable_payload(st, tenant, status, &body, peer_warns, warnings) {
            continue;
        }
        unread = unread.saturating_add(pages.unread);
        if pages.cut {
            warnings.push(cut_warning(st, tenant));
        }
        if let Value::Array(a) = &body {
            // Scope gate — see in_scope.
            for c in a
                .iter()
                .filter(|c| in_scope(&reg, &spec, actx.as_deref().unwrap_or(ctx), c))
            {
                match import_entity(c, &reg, actx.as_deref().unwrap_or(ctx)) {
                    Some(doc) => out.push((reg.mode == "auxiliary", doc)),
                    None => warnings.push(warning(
                        111,
                        &alias_for(&st.host_alias, tenant),
                        "the payload of the response was invalid",
                    )),
                }
            }
        }
    }
    Ok((out, unread))
}

/// 5.14.4.4 / 5.14.5.4: forward EntityMap creation to matching registrations
/// that support `op` (createEntityMapQueryEntity / …QueryTemporal, 4.20);
/// with split entities in play the value/geo/scope filters are removed
/// before forwarding. Returns (registration id, returned EntityMap) pairs —
/// the caller merges them into the local map's entityMap/linkedMaps.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub(crate) async fn fed_entity_maps(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    params: &HashMap<String, String>,
    split: bool,
    op: &str,
    path: &str,
) -> Result<Vec<(String, Value)>, NgsiError> {
    let spec = query_spec(ctx, params);
    let ctx_url = ctx_link_url(headers, &ctx.source);
    let ctx_url = &ctx_url;
    let regs: Vec<FedReg> = matching_regs(st, tenant, &spec, ctx, headers)
        .await?
        .into_iter()
        .filter(|reg| reg.supports(op))
        .collect();
    // a narrowed q the peer's caps refuse stays home, and the map the peer
    // answers without it is narrowed here
    let held_back = params
        .get("q")
        .filter(|q| !split && !forwardable("q", q))
        .map(|q| antares_ql::parse_narrowed_q(q))
        .transpose()?;
    let held_back = &held_back;
    let fetched = fan_out(regs, move |reg| async move {
        let mut query: Vec<(String, String)> = Vec::new();
        query.extend(forward_types(&reg, ctx, params).map(|t| ("type".into(), t)));
        // 4.3.6.1, as fed_query narrows them: only the ids this
        // registration can match, and its own attribute scope
        if let Some(ids) = params.get("id") {
            let keep: Vec<&str> = ids
                .split(',')
                .map(str::trim)
                .filter(|i| reg.can_match_id(i))
                .collect();
            if keep.is_empty() {
                return (reg, 404, Value::Null);
            }
            query.push(("id".into(), keep.join(",")));
        }
        for k in [
            "idPattern",
            "timerel",
            "timeAt",
            "endTimeAt",
            "timeproperty",
        ] {
            if let Some(v) = params.get(k) {
                query.push((k.to_owned(), v.clone()));
            }
        }
        query.extend(instance_cap(params));
        if let Some(a) = scope_attrs(&reg, ctx) {
            query.push(a);
        } else if let Some(a) = params.get("attrs").filter(|_| !split) {
            query.push(("attrs".into(), a.clone()));
        }
        // q/scopeQ terms cannot be recompacted into a registered
        // jsonldContext (4.3.6.6): they stay home there, as for split
        // entities
        if !split && !has_reg_context(&reg) {
            for k in [
                "q",
                "georel",
                "geometry",
                "coordinates",
                "geoproperty",
                "scopeQ",
                "lang",
            ] {
                if let Some(v) = params.get(k).filter(|v| forwardable(k, v)) {
                    query.push((k.to_owned(), v.clone()));
                }
            }
        }
        let (status, mut body, _) = forward(
            st,
            reqwest::Method::GET,
            format!("{}/ngsi-ld/v1/{path}", reg.endpoint),
            &query,
            headers,
            tenant,
            &reg,
            ctx_url,
            None,
        )
        .await;
        if let Some(q) = held_back.as_ref().filter(|_| (200..300).contains(&status)) {
            let peer = Peer {
                st,
                tenant,
                headers,
                ctx_url,
                reg: &reg,
            };
            narrow_map_ids(peer, ctx, params.get("type"), q, &mut body).await;
        }
        (reg, status, body)
    })
    .await;
    let mut out = Vec::new();
    for (reg, status, mut body) in fetched {
        if !(200..300).contains(&status) {
            continue;
        }
        // 4.3.6.1: an id the registration cannot provide, and the query did
        // not name, is not imported from the peer's map
        let Some(ids) = body.get_mut("entityMap").and_then(Value::as_object_mut) else {
            continue;
        };
        ids.retain(|id, _| admits_import(&reg, &spec, id));
        out.push((reg.reg_id.clone(), body));
    }
    Ok(out)
}

/// What every forward to one registered peer shares.
struct Peer<'a> {
    st: &'a AppState,
    tenant: &'a TenantId,
    headers: &'a HeaderMap,
    ctx_url: &'a str,
    reg: &'a FedReg,
}

/// A peer's EntityMap asked without a narrowed `q` its caps refuse (
/// threat V23): the ids it lists are a superset of the narrowing's, and the
/// map is served to the caller, so each id stays only when the peer's own
/// Entity is selected by `q` here. The Entities are read from the same peer
/// by id, as Query Entities forwards them; a linked path does not resolve,
/// so it never holds, and a peer that cannot be read contributes no id.
async fn narrow_map_ids(
    peer: Peer<'_>,
    ctx: &Context,
    type_param: Option<&String>,
    q: &antares_ql::QNode,
    body: &mut Value,
) {
    let Peer {
        st,
        tenant,
        headers,
        ctx_url,
        reg,
    } = peer;
    // One read per 100 ids, sequential; a peer map is capped at
    // the broker's limit, so this is a few reads at most
    const CHUNK: usize = 100;
    let Some(map) = body.get_mut("entityMap").and_then(Value::as_object_mut) else {
        return;
    };
    let listed: Vec<String> = map.keys().cloned().collect();
    let mut kept = std::collections::HashSet::new();
    if reg.query_op(false).is_some() {
        for ids in listed.chunks(CHUNK) {
            let mut query = vec![
                ("id".to_owned(), ids.join(",")),
                ("limit".to_owned(), ids.len().to_string()),
            ];
            if let Some(t) = type_param {
                query.push(("type".to_owned(), t.clone()));
            }
            let ((status, found, _), actx) = forward_in(
                st,
                reqwest::Method::GET,
                format!("{}/ngsi-ld/v1/entities", reg.endpoint),
                &query,
                headers,
                tenant,
                reg,
                ctx_url,
                None,
            )
            .await;
            if !(200..300).contains(&status) {
                continue;
            }
            for e in found.as_array().into_iter().flatten() {
                let Some(id) = e.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if ids.iter().any(|i| i == id)
                    && import_entity(e, reg, actx.as_deref().unwrap_or(ctx))
                        .is_some_and(|doc| antares_ql::eval::eval_q(q, &doc, ctx, &|_| None))
                {
                    kept.insert(id.to_owned());
                }
            }
        }
    }
    map.retain(|id, _| kept.contains(id));
}

/// 5.7.4.4: forward the temporal query to matching registrations that
/// support the queryTemporal operation; registrations without it are not
/// contacted. Returns (auxiliary, expanded doc) pairs.
pub async fn fed_query_temporal(
    st: &AppState,
    tenant: &TenantId,
    headers: &HeaderMap,
    ctx: &Context,
    params: &HashMap<String, String>,
    warnings: &mut Vec<String>,
    proxies: &mut Vec<FedReg>,
) -> Result<Vec<(bool, Value)>, NgsiError> {
    let mut spec = query_spec(ctx, params);
    spec.temporal = crate::temporalq::TemporalQ::from_params(params, false)
        .ok()
        .flatten();
    let ctx_url = ctx_link_url(headers, &ctx.source);
    let ctx_url = &ctx_url;
    let matched = matching_regs(st, tenant, &spec, ctx, headers).await?;
    proxies.extend(matched.iter().filter(|r| r.is_proxy()).cloned());
    let regs: Vec<FedReg> = matched
        .into_iter()
        .filter(|reg| reg.supports("queryTemporal"))
        .collect();
    let budget = &FedBudget::new(st.max_answer_bytes);
    let fetched = fan_out(regs, move |reg| async move {
        let mut query = temporal_window(params);
        query.extend(forward_types(&reg, ctx, params).map(|t| ("type".into(), t)));
        for k in ["id", "idPattern"] {
            if let Some(v) = params.get(k) {
                query.push((k.into(), v.clone()));
            }
        }
        // 5.7.4.4 mirrors 5.7.2.4: with split entities the value/geo/scope
        // filters are stripped from the forward and applied on the
        // aggregate; a registered jsonldContext cannot recompact q/scopeQ
        // terms, so push-down is skipped there too.
        let push_filters = !split_entities(params) && !has_reg_context(&reg);
        if push_filters {
            for k in [
                "q",
                "georel",
                "geometry",
                "coordinates",
                "geoproperty",
                "scopeQ",
            ] {
                if let Some(v) = params.get(k).filter(|v| forwardable(k, v)) {
                    query.push((k.into(), v.clone()));
                }
            }
        }
        if let Some(a) = scope_attrs(&reg, ctx) {
            query.push(a);
        } else if let Some(a) = params.get("attrs") {
            query.push(("attrs".into(), a.clone()));
        }
        let read = fed_read_bounds(st, params, push_filters, false, budget);
        let ((status, body, peer_warns), actx, pages) = forward_pages(
            st,
            reqwest::Method::GET,
            format!("{}/ngsi-ld/v1/temporal/entities", reg.endpoint),
            &query,
            headers,
            tenant,
            &reg,
            ctx_url,
            None,
            read,
        )
        .await;
        (reg, status, body, peer_warns, actx, pages)
    })
    .await;
    let mut out = Vec::new();
    for (reg, status, body, peer_warns, actx, pages) in fetched {
        if !usable_payload(st, tenant, status, &body, peer_warns, warnings) {
            continue;
        }
        if pages.cut {
            warnings.push(cut_warning(st, tenant));
        }
        if let Value::Array(a) = &body {
            // Same scope gate as the non-temporal query fan-out.
            for c in a
                .iter()
                .filter(|c| in_scope(&reg, &spec, actx.as_deref().unwrap_or(ctx), c))
            {
                match import_temporal(c, &reg, actx.as_deref().unwrap_or(ctx)) {
                    Some(doc) => out.push((reg.mode == "auxiliary", doc)),
                    None => warnings.push(warning(
                        111,
                        &alias_for(&st.host_alias, tenant),
                        "the payload of the response was invalid",
                    )),
                }
            }
        }
    }
    Ok(out)
}

/// Merge federated docs into a local candidate set (keyed by id). Local docs
/// win; non-aux remote attrs merge before aux ones.
pub fn merge_candidates(local: Vec<Value>, fed: Vec<(bool, Value)>) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, Value> = HashMap::new();
    for doc in local {
        if let Some(id) = doc.get("id").and_then(Value::as_str) {
            order.push(id.to_owned());
            by_id.insert(id.to_owned(), doc);
        }
    }
    for aux_pass in [false, true] {
        for (aux, doc) in &fed {
            if *aux != aux_pass {
                continue;
            }
            let Some(id) = doc.get("id").and_then(Value::as_str) else {
                continue;
            };
            match by_id.get_mut(id) {
                Some(base) => merge_docs(base, doc, *aux),
                None => {
                    order.push(id.to_owned());
                    by_id.insert(id.to_owned(), doc.clone());
                }
            }
        }
    }
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

// ---------- distributed writes ----------

/// The `@context` member of an ld+json body: on the object, or on every
/// object of a batch array (each entry carries its own, 6.3.5).
fn set_body_context(body: &mut Value, ctx: &Value) {
    match body {
        Value::Object(o) => {
            o.insert("@context".into(), ctx.clone());
        }
        Value::Array(items) => {
            for o in items.iter_mut().filter_map(Value::as_object_mut) {
                o.insert("@context".into(), ctx.clone());
            }
        }
        _ => {}
    }
}

/// Outcome of one part of a distributed write.
#[derive(Clone, Debug, Default)]
pub struct Part {
    /// The status the local write or the source answered.
    pub status: u16,
    pub detail: String,
    /// 5.2.17 BatchEntityError registrationId: the Context Source
    /// Registration a forwarded part went to; `None` for the local part.
    pub registration: Option<String>,
    /// The part went to an exclusive or redirect registration (6.3.17).
    pub proxy: bool,
    /// A source's 207 UpdateResult (5.2.18), Attribute names expanded.
    pub update: Option<RemoteUpdate>,
    /// An exclusive registration refused the operation ([`conflict_part`]): a 409 Conflict, not
    /// AlreadyExists.
    pub conflict: bool,
    /// The error type of a local part that failed with an error of its own
    /// ([`Part::local_error`]).
    pub kind: Option<&'static str>,
    /// The Entities a part of a set operation (Purge) speaks for.
    pub entities: Vec<String>,
}

/// 5.2.18 UpdateResult a source answered for a forwarded attribute write.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RemoteUpdate {
    pub updated: Vec<String>,
    /// (Attribute IRI, reason)
    pub not_updated: Vec<(String, String)>,
}

impl Part {
    /// A part decided by this broker itself.
    pub fn local(status: u16, detail: impl Into<String>) -> Self {
        Part {
            status,
            detail: detail.into(),
            ..Part::default()
        }
    }
    /// A local part that failed with `e`: its own status, type and detail.
    pub fn local_error(e: &NgsiError) -> Self {
        Part {
            status: e.status(),
            detail: e.to_string(),
            kind: Some(e.kind()),
            ..Part::default()
        }
    }
    pub fn ok(&self) -> bool {
        // 207 from a forwarded source is a partial failure, not a success
        (200..300).contains(&self.status) && self.status != 207
    }
    /// The status this part answers alone. 6.3.17 p.278: for a proxied
    /// (exclusive/redirect) source the error vocabulary is fixed: 508 loop,
    /// 504 timeout, 404 not found, and "502 Bad Gateway - if the single
    /// forwarded request fails for any other reason such as the Context
    /// Broker itself having insufficient access rights". 409 keeps
    /// AlreadyExists semantics (the peer speaks NGSI-LD) and a 207 stays the
    /// partial verdict it is; a 401/403, a peer's 500/503 or a 400 on the
    /// inter-broker request surfaces as 502. Inside a 207 each error keeps
    /// the source's own status, the most informative one.
    pub fn alone_status(&self) -> u16 {
        if self.proxy
            && !(200..300).contains(&self.status)
            && !matches!(self.status, 207 | 404 | 409 | 504 | 508)
        {
            502
        } else {
            self.status
        }
    }
    /// The ProblemDetails type and title of a failed part. 5.6.1.4/5.6.2…:
    /// an unsupported-operation part is the Conflict error type; an
    /// entity-exists part stays AlreadyExists.
    fn problem(&self, status: u16) -> (&'static str, &'static str) {
        if let (Some(kind), true) = (self.kind, status == self.status) {
            return (kind, kind);
        }
        match status {
            409 if self.conflict => ("Conflict", "Conflict"),
            409 => ("AlreadyExists", "Conflict"),
            404 => ("ResourceNotFound", "Not Found"),
            _ => ("InternalError", "Error"),
        }
    }
}

/// One failed part answered alone, as the ProblemDetails of its status.
pub fn part_error(p: &Part, tenant: &TenantId) -> Response {
    problem_response(p, tenant, false)
}

/// The failure of the single registered source of a distributed read (6.3.17
/// p.278), naming the Context Source Registration it was asked through.
pub fn source_error(p: &Part, tenant: &TenantId) -> Response {
    problem_response(p, tenant, true)
}

fn problem_response(p: &Part, tenant: &TenantId, name_registration: bool) -> Response {
    let code = p.alone_status();
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
    let (etype, title) = p.problem(code);
    let mut body = json!({
        "type": format!("https://uri.etsi.org/ngsi-ld/errors/{etype}"),
        "title": title,
        "detail": p.detail,
        "status": code,
    });
    if let (true, Some(rid), Some(o)) = (name_registration, &p.registration, body.as_object_mut()) {
        o.insert("registrationId".into(), Value::String(rid.clone()));
    }
    let mut resp = (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::Json(body),
    )
        .into_response();
    echo_tenant(tenant, &mut resp);
    resp
}

/// Combine local + forwarded parts of a write on Entity `id` (`None` for a
/// set operation such as Purge, whose parts name their own) (6.3.17/6.4.3.1): all-success ⇒ `ok`, single failing part ⇒ its own
/// error, mixed ⇒ 207 Multi-Status with a BatchOperationResult.
pub fn combine(
    profile: crate::Profile,
    id: Option<&str>,
    mut parts: Vec<Part>,
    ok: Response,
    tenant: &TenantId,
) -> Response {
    // 6.3.17 calls a source's 404 not abnormal only for HTTP GET; every
    // part here is an unsafe write, whose error response "should be as
    // informative as possible": a 404 beside a success stays in the 207
    // (ETSI D002_02_01_inc, D002_02_02_inc). 404 everywhere is the one 404.
    // ANTARES_FED_WRITE_SOURCE_404=ignore reads the 404 as "no data" for
    // writes too (forge all-fixes, Coraine): beside a success it drops out.
    if profile.fed_write_ignore_404 && parts.iter().any(Part::ok) {
        parts.retain(|p| p.status != 404);
    }
    if parts.iter().all(Part::ok) {
        return ok;
    }
    if parts.len() == 1 || parts.iter().all(|p| p.status == 404) {
        let Some(p) = parts.first() else {
            return ok;
        };
        return part_error(p, tenant);
    }
    // TS 104 176 7.2.3.2: the 207 body is a BatchOperationResult. 5.2.16
    // success: "Array of Entity IDs corresponding to the Elements that were
    // successfully treated"; 5.2.17 BatchEntityError: entityId "Entity ID
    // corresponding to the Entity in error", registrationId "Registration Id
    // corresponding to a failed distributed operation".
    let errors: Vec<Value> = parts
        .iter()
        .filter(|p| !p.ok())
        .flat_map(|p| {
            // one element per Entity the part failed for
            let ids: Vec<Option<&str>> = match (id, p.entities.as_slice()) {
                (None, []) => vec![None],
                (None, many) => many.iter().map(|e| Some(e.as_str())).collect(),
                (one, _) => vec![one],
            };
            ids.into_iter().map(move |id| (p, id))
        })
        .map(|(p, id)| {
            let (etype, title) = p.problem(p.status);
            let mut e = json!({
                "error": {
                    "status": p.status,
                    "type": format!("https://uri.etsi.org/ngsi-ld/errors/{etype}"),
                    "title": title,
                    "detail": p.detail,
                }
            });
            if let Some(o) = e.as_object_mut() {
                if let Some(id) = id {
                    o.insert("entityId".into(), Value::String(id.to_owned()));
                }
                if let Some(rid) = &p.registration {
                    o.insert("registrationId".into(), Value::String(rid.clone()));
                }
            }
            e
        })
        .collect();
    let failed: std::collections::BTreeSet<&str> = parts
        .iter()
        .filter(|p| !p.ok())
        .flat_map(|p| p.entities.iter().map(String::as_str))
        .collect();
    let mut success: Vec<&str> = parts
        .iter()
        .filter(|p| p.ok())
        .flat_map(|p| id.into_iter().chain(p.entities.iter().map(String::as_str)))
        .filter(|e| !failed.contains(e))
        .collect();
    success.sort_unstable();
    success.dedup();
    let body = json!({"success": success, "errors": errors});
    let mut resp = (
        StatusCode::MULTI_STATUS,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::Json(body),
    )
        .into_response();
    echo_tenant(tenant, &mut resp);
    resp
}

/// 4.3.6.1: "It is the responsibility of the Context Broker to respect the
/// registration parameters when issuing distributed requests. […] Ultimately,
/// all constraints specified in the registration shall be respected."
/// Reduce a compacted entity/fragment to the members a registration covers
/// (plus id/type); returns None if no attribute member remains.
pub fn reduce_to_scope(obj: &Map<String, Value>, reg: &FedReg, ctx: &Context) -> Option<Value> {
    // an item outside the registration's EntityInfo ids/types is not this
    // source's data at all — nothing of it may be forwarded there
    if !reg.covers_item(obj, ctx) {
        return None;
    }
    let Some(_) = &reg.attrs else {
        let mut full = obj.clone();
        full.remove("@context");
        return Some(Value::Object(full));
    };
    let mut out = Map::new();
    let mut any = false;
    for (k, v) in obj {
        if k == "@context" {
            continue;
        }
        if ["id", "type", "scope"].contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
            continue;
        }
        if reg.covers_attr(&ctx.expand_key(k)) {
            out.insert(k.clone(), v.clone());
            any = true;
        }
    }
    any.then_some(Value::Object(out))
}

fn without_id(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut o = obj.clone();
    o.remove("id");
    o
}

/// 508 Loop Detected (6.3.17): the inbound Via chain already names us and a
/// registration would forward the operation right back.
pub fn loop_508(tenant: &TenantId) -> Response {
    let body = json!({
        "type": "https://uri.etsi.org/ngsi-ld/errors/InternalError",
        "title": "Loop Detected",
        "detail": "the Via chain already contains this broker",
        "status": 508,
    });
    let mut resp = (
        StatusCode::LOOP_DETECTED,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::Json(body),
    )
        .into_response();
    echo_tenant(tenant, &mut resp);
    resp
}

/// What a distributed write does with its registrations once the 6.3.18
/// loop rule has spoken: forward to these, or answer with the chain's own
/// response and touch nothing locally.
pub enum WritePlan {
    /// The non-auxiliary registrations that match the operation's entity
    /// specification, `Via` chain already applied; empty means local only.
    Forward(Vec<FedReg>),
    /// The loop chain's answer (Table 6.3.18-2, or 508 past the hop cap):
    /// the operation ends here, before anything local happens.
    Answered(Box<Response>),
}

/// The prologue every distributed write shares (4.3.6, 6.3.18): the
/// registrations of [`write_regs`] with [`handle_via_loop`] applied, so
/// no operation re-derives the pair and the two cannot disagree.
pub async fn write_plan(
    st: &AppState,
    tenant: &TenantId,
    spec: &crate::registry::CsrSpec,
    ctx: &Context,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<WritePlan, NgsiError> {
    let mut regs = write_regs(st, tenant, spec, ctx, params, headers).await?;
    Ok(
        match handle_via_loop(
            headers,
            &alias_for(&st.host_alias, tenant),
            tenant,
            &mut regs,
        ) {
            Some(answer) => WritePlan::Answered(Box::new(answer)),
            None => WritePlan::Forward(regs),
        },
    )
}

/// [`write_plan`] for the registrations of one Entity id.
pub async fn write_plan_for_id(
    st: &AppState,
    tenant: &TenantId,
    id: &str,
    ctx: &Context,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<WritePlan, NgsiError> {
    let spec = crate::registry::CsrSpec {
        ids: Some(vec![id.to_owned()]),
        ..Default::default()
    };
    write_plan(st, tenant, &spec, ctx, params, headers).await
}

/// Where a fragment write `op` goes: every registration that supports it,
/// with the share of `obj` its scope covers, and the Conflict part of each
/// proxy registration that does not (an inclusive one is not forwarded).
pub fn scoped_fragments(
    regs: &[FedReg],
    op: &str,
    obj: &Map<String, Value>,
    ctx: &Context,
) -> (Vec<Part>, Vec<(FedReg, Value)>) {
    let mut conflicts = Vec::new();
    let mut fwd = Vec::new();
    for reg in regs {
        if !reg.supports(op) {
            if reg.is_proxy() {
                conflicts.push(conflict_part(op, reg));
            }
            continue;
        }
        if let Some(frag) = reduce_to_scope(obj, reg, ctx) {
            fwd.push((reg.clone(), frag));
        }
    }
    (conflicts, fwd)
}

/// 4.3.6.2: "Auxiliary distributed operations are limited to context
/// information consumption operations (see clause 5.7)" — so a write op
/// only ever considers non-auxiliary matching registrations.
pub async fn write_regs(
    st: &AppState,
    tenant: &TenantId,
    spec: &crate::registry::CsrSpec,
    ctx: &Context,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<Vec<FedReg>, NgsiError> {
    if !active(params) {
        return Ok(Vec::new());
    }
    Ok(matching_regs(st, tenant, spec, ctx, headers)
        .await?
        .into_iter()
        .filter(|r| r.mode != "auxiliary")
        .collect())
}

/// Execute one forwarded write and turn it into a Part.
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub async fn forward_part(
    st: &AppState,
    method: reqwest::Method,
    url: String,
    query: &[(String, String)],
    headers: &HeaderMap,
    tenant: &TenantId,
    reg: &FedReg,
    ctx_url: &str,
    body: Option<Value>,
) -> Part {
    let (status, answer, _) = forward(
        st,
        method,
        url.clone(),
        query,
        headers,
        tenant,
        reg,
        ctx_url,
        body,
    )
    .await;
    // 6.3.17: "the error response should be as informative as possible" —
    // informative about the operation, not about the deployment. The part is
    // named by its Context Source Registration id (5.2.9), which the client
    // can already read from /csourceRegistrations; the registered endpoint
    // is internal topology and stays in the log, so that a client able to
    // provoke a partial failure cannot enumerate the peers.
    tracing::debug!(
        "distributed operation to {} returned {status}",
        antares_notifier::redact_userinfo(&url)
    );
    let detail = format!(
        "distributed operation to registration {} returned {status}",
        reg.reg_id
    );
    Part {
        status,
        detail,
        registration: Some(reg.reg_id.clone()),
        proxy: reg.is_proxy(),
        update: (status == 207).then(|| remote_update(&answer)).flatten(),
        ..Part::default()
    }
}

/// A source's 207 body read as a 5.2.18 UpdateResult, names as the source
/// wrote them; `None` when it is not one.
fn remote_update(body: &Value) -> Option<RemoteUpdate> {
    let o = body.as_object()?;
    let names = |v: Option<&Value>| -> Option<Vec<Value>> {
        match v {
            None => Some(Vec::new()),
            Some(Value::Array(a)) => Some(a.clone()),
            Some(_) => None,
        }
    };
    let updated = names(o.get("updated"))?
        .iter()
        .map(|n| n.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let not_updated = names(o.get("notUpdated"))?
        .iter()
        .map(|d| {
            let name = d.get("attributeName")?.as_str()?.to_owned();
            let reason = d.get("reason").and_then(Value::as_str).unwrap_or_default();
            Some((name, reason.to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(RemoteUpdate {
        updated,
        not_updated,
    })
}

/// Forward one attribute-level write to every matching registration. A
/// `fragment` body (Append, Update Attributes) is an Attribute map, reduced
/// per registration to the Attributes it covers: 5.6.3.4 "If an exclusive or
/// redirect Context Source Registration matches against the input data, the
/// Attributes from matching input data are forwarded", and 4.3.6.1 "all
/// constraints specified in the registration shall be respected".
#[allow(clippy::too_many_arguments)] // mirrors the wire: one param per forwarded request part
pub async fn fed_attr_parts(
    st: &AppState,
    headers: &HeaderMap,
    tenant: &TenantId,
    ctx: &Context,
    regs: &[FedReg],
    op: &str,
    method: reqwest::Method,
    path: &str,
    query: &[(String, String)],
    body: Option<Value>,
    fragment: bool,
) -> Vec<Part> {
    let ctx_url = ctx_link_url(headers, &ctx.source);
    let mut parts = Vec::new();
    for reg in regs {
        // 5.6.2.4 (and the sibling attribute operations): a proxy-mode
        // registration not supporting the operation is an error of type
        // Conflict and is never contacted; an inclusive one is simply not
        // forwarded.
        if !reg.supports(op) {
            if reg.is_proxy() {
                parts.push(conflict_part(op, reg));
            } else {
                parts.push(not_forwarded(format!("{op} not supported")));
            }
            continue;
        }
        let body = match (&body, fragment) {
            // The path names the Entity, and `write_plan` matched the
            // registrations on it; an `id` inside the fragment names
            // nothing (the ETSI payloads carry "urn:ngsi-ld:Vehicle:randomUUID"),
            // so it neither decides the scope nor goes to the source.
            (Some(Value::Object(o)), true) => match reduce_to_scope(&without_id(o), reg, ctx) {
                Some(b) => Some(b),
                None => {
                    parts.push(not_forwarded("no Attribute of the registration".into()));
                    continue;
                }
            },
            _ => body.clone(),
        };
        let mut part = forward_part(
            st,
            method.clone(),
            format!("{}/ngsi-ld/v1{path}", reg.endpoint),
            query,
            headers,
            tenant,
            reg,
            &ctx_url,
            body,
        )
        .await;
        // the source answered in the Context it was sent (ctx_url)
        if let Some(u) = part.update.as_mut() {
            for n in u.updated.iter_mut() {
                *n = ctx.expand_key(n);
            }
            for (n, _) in u.not_updated.iter_mut() {
                *n = ctx.expand_key(n);
            }
        }
        parts.push(part);
    }
    parts
}

/// status 0 = "not forwarded" sentinel: keeps the parts list 1:1 with regs
/// (combine_attr_parts zips them) without counting as success or failure.
fn not_forwarded(why: String) -> Part {
    Part::local(0, format!("not forwarded: {why}"))
}

/// Conflict part for an exclusive registration that does not accept the op.
pub fn conflict_part(op: &str, reg: &FedReg) -> Part {
    Part {
        status: 409,
        detail: format!("exclusive registration does not accept {op}"),
        registration: Some(reg.reg_id.clone()),
        proxy: true,
        conflict: true,
        ..Part::default()
    }
}

/// Remove proxy-covered attributes from an EXPANDED fragment so the local
/// write never stores exclusively/redirect-registered data (4.3.6.3).
pub fn strip_covered_expanded(fragment: &Value, regs: &[FedReg]) -> Value {
    let mut f = fragment.clone();
    if let Some(o) = f.as_object_mut() {
        let covered: Vec<String> = o
            .keys()
            .filter(|k| {
                // the Entity's own members are no Attribute a source covers
                !antares_model::is_meta(k) && regs.iter().any(|r| r.is_proxy() && r.covers_attr(k))
            })
            .cloned()
            .collect();
        for k in covered {
            o.remove(&k);
        }
    }
    f
}

/// 4.3.6.3 (TS 104 175 9.3.3): with an exclusive or redirect registration
/// the "Context Broker itself is not permitted to hold context data about the
/// registered Entities and Attributes locally (thus all registered context
/// data is obtained from the external registered sources)". Drop from a
/// local EXPANDED document the Attributes such a registration claims for it.
pub fn drop_proxied_local(doc: &mut Value, proxies: &[FedReg], ctx: &Context) {
    let Some(o) = doc.as_object() else {
        return;
    };
    let claims: Vec<FedReg> = proxies
        .iter()
        .filter(|r| r.is_proxy() && r.covers_item(o, ctx))
        .cloned()
        .collect();
    if !claims.is_empty() {
        *doc = strip_covered_expanded(doc, &claims);
    }
}

/// Strip the members proxied registrations cover from a compacted object;
/// returns (remainder, had_attrs_left).
pub fn strip_proxied(
    obj: &Map<String, Value>,
    proxies: &[&FedReg],
    ctx: &Context,
) -> (Map<String, Value>, bool) {
    let mut out = Map::new();
    let mut any_attr = false;
    for (k, v) in obj {
        if k == "@context" {
            continue;
        }
        if ["id", "type", "scope"].contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
            continue;
        }
        let iri = ctx.expand_key(k);
        // a proxy only owns the attribute if this ITEM is within its
        // EntityInfo constraints (4.3.6.1) — a type-scoped registration
        // must not strip attributes from an unrelated entity
        if proxies
            .iter()
            .any(|r| r.covers_item(obj, ctx) && r.covers_attr(&iri))
        {
            continue;
        }
        out.insert(k.clone(), v.clone());
        any_attr = true;
    }
    (out, any_attr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The whole fan-out has one deadline: a source still unanswered when it
    /// passes is reported as a timed-out forward (504, warning 199 for its
    /// caller), and the answered ones keep their results and order.
    #[tokio::test]
    async fn a_source_past_the_fan_out_deadline_is_a_timeout() {
        let reg = |id: &str| fed_reg_of(id, &json!({"endpoint": "http://peer:9090"}));
        let regs = vec![reg("urn:x:fast"), reg("urn:x:slow"), reg("urn:x:fast2")];
        let started = std::time::Instant::now();
        let out: Vec<(FedReg, u16, Value)> = fan_out_within(regs, 200, |r| async move {
            if r.reg_id == "urn:x:slow" {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            (r, 200, json!({}))
        })
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        let got: Vec<(&str, u16)> = out
            .iter()
            .map(|(r, s, _)| (r.reg_id.as_str(), *s))
            .collect();
        assert_eq!(
            got,
            [
                ("urn:x:fast", 200),
                ("urn:x:slow", 504),
                ("urn:x:fast2", 200)
            ]
        );
    }

    /// An unscoped proxy covers every Attribute, never the Entity's own
    /// members: a local fragment keeps its expiresAt and deletedAt.
    #[test]
    fn a_covered_fragment_keeps_the_entity_members() {
        let proxy = FedReg {
            mode: "exclusive".into(),
            ent_unrestricted: true,
            ..fed_reg_of(
                "urn:ngsi-ld:ContextSourceRegistration:p",
                &json!({"endpoint": "http://peer:9090", "mode": "exclusive"}),
            )
        };
        let fragment = json!({"id": "urn:x:1", "type": ["T"],
            "expiresAt": "2999-01-01T00:00:00Z",
            "https://example.org/speed": [{"type": "Property", "value": 1}]});
        let kept = strip_covered_expanded(&fragment, &[proxy]);
        assert_eq!(kept["expiresAt"], json!("2999-01-01T00:00:00Z"), "{kept}");
        assert!(kept.get("https://example.org/speed").is_none(), "{kept}");
    }

    /// Table 5.2.34-1: timeout and cooldown are Numbers; a fractional one
    /// is honoured (rounded up to whole milliseconds), not dropped.
    #[test]
    fn a_fractional_management_number_is_honoured() {
        let reg = json!({"id": "urn:ngsi-ld:ContextSourceRegistration:m",
            "endpoint": "http://peer:9090",
            "management": {"timeout": 2500.5, "cooldown": 1000}});
        let r = fed_reg_of("urn:ngsi-ld:ContextSourceRegistration:m", &reg);
        assert_eq!((r.timeout_ms, r.cooldown_ms), (Some(2501), Some(1000)));
    }

    /// 6.3.5: a Link carries one @context, so an array of several URLs
    /// travels whole (in the body), never as its first URL alone.
    #[test]
    fn multi_url_context_is_not_truncated() {
        let src = json!([
            "https://a.example/one.jsonld",
            "https://b.example/two.jsonld"
        ]);
        let url = ctx_link_url(&HeaderMap::new(), &src);
        assert!(url.contains("two.jsonld"), "second @context dropped: {url}");
        assert!(url.starts_with('['), "not carried inline: {url}");
        let one = json!(["https://a.example/one.jsonld"]);
        assert_eq!(
            ctx_link_url(&HeaderMap::new(), &one),
            "https://a.example/one.jsonld"
        );
    }

    fn hdrs(via: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(v) = via {
            h.insert("via", v.parse().expect("via"));
        }
        h
    }

    /// 6.3.17: on a write a 404 beside a success is reported in the 207
    /// (ETSI D002_02_01_inc local 204 + source 404, D002_02_02_inc local 404
    /// + source 204); 404 on every part is one 404.
    #[test]
    fn a_404_beside_a_success_is_a_multi_status_on_a_write() {
        let t = antares_model::TenantId::new(TenantId::DEFAULT).expect("tenant");
        let part = |status: u16| Part::local(status, String::new());
        let ok = || StatusCode::NO_CONTENT.into_response();
        assert_eq!(
            combine(
                crate::Profile::default(),
                Some("urn:ngsi-ld:V:1"),
                vec![part(204), part(404)],
                ok(),
                &t
            )
            .status(),
            207
        );
        assert_eq!(
            combine(
                crate::Profile::default(),
                Some("urn:ngsi-ld:V:1"),
                vec![part(404), part(204)],
                ok(),
                &t
            )
            .status(),
            207
        );
        assert_eq!(
            combine(
                crate::Profile::default(),
                Some("urn:ngsi-ld:V:1"),
                vec![part(404), part(404)],
                ok(),
                &t
            )
            .status(),
            404
        );
        assert_eq!(
            combine(
                crate::Profile::default(),
                Some("urn:ngsi-ld:V:1"),
                vec![part(204), part(500)],
                ok(),
                &t
            )
            .status(),
            207
        );
    }

    /// ANTARES_FED_WRITE_SOURCE_404=ignore: a 404 beside a success
    /// drops out (forge all-fixes D002_02_01_inc/D002_02_02_inc, Coraine
    /// distop_delete_inclusive_source_404 step 03); 404 everywhere stays
    /// one 404 and any other failure stays in the 207.
    #[test]
    fn ignore_profile_reads_a_404_beside_a_success_as_no_data() {
        let t = antares_model::TenantId::new(TenantId::DEFAULT).expect("tenant");
        let part = |status: u16| Part::local(status, String::new());
        let ok = || StatusCode::NO_CONTENT.into_response();
        let p = crate::Profile {
            fed_write_ignore_404: true,
            ..crate::Profile::default()
        };
        assert_eq!(
            combine(
                p,
                Some("urn:ngsi-ld:V:1"),
                vec![part(204), part(404)],
                ok(),
                &t
            )
            .status(),
            204
        );
        assert_eq!(
            combine(
                p,
                Some("urn:ngsi-ld:V:1"),
                vec![part(404), part(204)],
                ok(),
                &t
            )
            .status(),
            204
        );
        assert_eq!(
            combine(
                p,
                Some("urn:ngsi-ld:V:1"),
                vec![part(404), part(404)],
                ok(),
                &t
            )
            .status(),
            404
        );
        assert_eq!(
            combine(
                p,
                Some("urn:ngsi-ld:V:1"),
                vec![part(204), part(404), part(500)],
                ok(),
                &t
            )
            .status(),
            207
        );
    }

    /// 4.3.6.6: contextSourceInfo carries the headers a source needs to
    /// answer at all (an API key, say). The minimal registration view built
    /// for the subscription operations dropped them, so every forwarded
    /// subscription create, update and delete went out unauthenticated.
    #[test]
    fn the_minimal_registration_view_keeps_context_source_info() {
        let doc = json!({
            "id": "urn:ngsi-ld:ContextSourceRegistration:csi",
            "endpoint": "http://peer:9090",
            "contextSourceInfo": [
                {"key": "X-API-Key", "value": "s3cret"},
                {"key": "jsonldContext", "value": "https://example.org/ctx.jsonld"}
            ]
        });
        let reg = fed_reg_of("urn:ngsi-ld:ContextSourceRegistration:csi", &doc);
        assert_eq!(
            reg.csi,
            vec![
                ("X-API-Key".to_owned(), "s3cret".to_owned()),
                (
                    "jsonldContext".to_owned(),
                    "https://example.org/ctx.jsonld".to_owned()
                ),
            ]
        );
    }

    /// 4.17: `type` is one Entity Type Selection. Splitting it on commas
    /// destroys a conjunction, and the shared evaluator (which csource tests
    /// against real registrations) never sees the expression the client sent.
    #[test]
    fn the_type_selection_reaches_registration_matching_whole() {
        let ctx = antares_jsonld::Loader::new().core();
        let mut params = HashMap::new();
        params.insert("type".to_owned(), "(Home;Vehicle),Building".to_owned());
        let spec = query_spec(&ctx, &params);
        assert_eq!(
            spec.types,
            Some(vec!["(Home;Vehicle),Building".to_owned()]),
            "the selection travels as one expression"
        );
    }

    /// 6.6/6.7: which part of a forwarded URL names the Attribute. The
    /// segment ends at the next `/`, so the `value` sub-resource and a 6.7
    /// instanceId are outside it, and a query string is never part of a path.
    #[test]
    fn the_path_attribute_segment_is_the_one_between_attrs_and_the_next_slash() {
        let name = |u: &str| path_attr_segment(u).map(|(_, n)| n);
        assert_eq!(
            name("/entities/urn:x/attrs/speed"),
            Some("speed".to_owned())
        );
        assert_eq!(
            name("/entities/urn:x/attrs/speed/value"),
            Some("speed".to_owned())
        );
        assert_eq!(
            name("/temporal/entities/urn:x/attrs/speed/urn:ngsi-ld:instance:1"),
            Some("speed".to_owned())
        );
        assert_eq!(
            name("/entities/urn:x/attrs/speed?type=Vehicle"),
            Some("speed".to_owned())
        );
        // percent-decoded, because that is the form an @context expands
        assert_eq!(
            name("/entities/urn:x/attrs/http%3A%2F%2Fa.example%2Fs"),
            Some("http://a.example/s".to_owned())
        );
        // resources that name no Attribute
        assert_eq!(name("/entities/urn:x"), None);
        assert_eq!(name("/entities/urn:x/attrs"), None);
        assert_eq!(name("/entities/urn:x/attrs/"), None);
        assert_eq!(name("/entities/urn:x/attrs/?type=V"), None);
        // the range addresses the ENCODED segment, so writing a translated
        // name back over it cannot corrupt the rest of the URL
        let url = "/entities/urn:x/attrs/speed/value?q=1";
        let (range, _) = path_attr_segment(url).expect("segment");
        assert_eq!(&url[range], "speed");
    }

    /// 4.3.6.6 recompaction where the request @context and the registered one
    /// are the same document is the identity: the Context Source receives the
    /// Attribute Fragment the client sent, sub-Attributes and all. Any other
    /// answer would rewrite a payload the clause only asked to re-spell.
    #[test]
    fn an_attribute_fragment_round_trips_through_one_context_unchanged() {
        let ctx = antares_jsonld::core_context();
        let frag = serde_json::json!({
            "type": "Property",
            "value": 56,
            "source": {"type": "Property", "value": "Speedometer"},
        });
        let exp = antares_jsonld::expand_attr_fragment(frag.as_object().expect("obj"), &ctx)
            .expect("the fragment expands");
        assert_eq!(
            antares_jsonld::compact::compact_instance(&exp, &ctx),
            frag,
            "the same @context in and out must change nothing"
        );
    }

    /// RFC 3986 clause 3.3: `#`, `?` and `/` end a path segment, so a client
    /// id carrying one would re-target the peer's resource. The characters an
    /// NGSI-LD id legitimately uses (`urn:`, `:`, `-`) must survive unchanged
    /// or every forward would address a different entity than the client did.
    #[test]
    fn path_segment_encodes_what_would_end_the_segment() {
        assert_eq!(
            path_segment("urn:ngsi-ld:Vehicle:A4567-W"),
            "urn:ngsi-ld:Vehicle:A4567-W"
        );
        assert_eq!(path_segment("urn:x#"), "urn:x%23");
        assert_eq!(path_segment("urn:x?q=1"), "urn:x%3Fq=1");
        assert_eq!(path_segment("a/b"), "a%2Fb");
        // an id already carrying a percent must not decode twice at the peer
        assert_eq!(path_segment("a%2Fb"), "a%252Fb");
        // `.` is unreserved, so dot segments pass through unchanged here —
        // they are refused at the door instead (EntityId::new, check_attr_name)
        assert_eq!(path_segment(".."), "..");
        // non-ASCII is percent-encoded per its UTF-8 bytes
        assert_eq!(path_segment("é"), "%C3%A9");
    }

    /// RFC 7230 received-by is a TOKEN compared for equality:
    /// `ends_with` made alias `b1` match pseudonym `sub-b1` (spurious loop)
    /// and could never catch the converse.
    #[test]
    fn via_loop_compares_tokens_not_suffixes() {
        assert!(via_loop(&hdrs(Some("1.1 b1")), "b1"));
        assert!(via_loop(&hdrs(Some("1.1 b2, 1.1 b1")), "b1"));
        assert!(via_loop(&hdrs(Some("HTTP/1.1 b1")), "b1"));
        assert!(
            !via_loop(&hdrs(Some("1.1 sub-b1")), "b1"),
            "suffix must not match — a former suffix-match false positive"
        );
        assert!(!via_loop(&hdrs(Some("1.1 b10")), "b1"));
        assert!(!via_loop(&hdrs(None), "b1"));
        // malformed element carrying only a pseudonym still detects
        assert!(via_loop(&hdrs(Some("b1")), "b1"));
    }

    fn reg(mode: &str) -> FedReg {
        FedReg {
            reg_id: "urn:ngsi-ld:ContextSourceRegistration:test".into(),
            endpoint: "http://peer:9090".into(),
            mode: mode.into(),
            ops: vec!["federationOps".into()],
            attrs: None,
            ent_ids: vec![],
            ent_types: vec![],
            ent_patterns: vec![],
            ent_unrestricted: false,
            tenant: None,
            alias: None,
            csi: vec![],
            local_only: false,
            timeout_ms: None,
            cooldown_ms: None,
        }
    }

    /// 5.12 condition 5, response side: a query idPattern was forwarded to a
    /// pattern-scoped registration BECAUSE the two patterns cannot be
    /// compared — so the answer cannot be refused on the registration's
    /// pattern when the CLIENT's own selection admits the id. An id outside
    /// BOTH scopes stays refused (a peer must not inject unrelated entities
    /// that would win on recency).
    #[test]
    fn a_response_id_the_query_selects_survives_the_registration_pattern() {
        let mut r = reg("inclusive");
        r.ent_patterns = vec!["^urn:ngsi-ld:V:sk_bb:.*$".into()];
        let spec = crate::registry::CsrSpec {
            id_pattern: Some("^urn:ngsi-ld:V:sk_zvolen:.*$".into()),
            ..Default::default()
        };
        assert!(
            admits_import(&r, &spec, "urn:ngsi-ld:V:sk_zvolen:7"),
            "the client's own pattern admits the id the peer answered with"
        );
        assert!(
            admits_import(&r, &spec, "urn:ngsi-ld:V:sk_bb:1"),
            "the registration's own scope still admits"
        );
        assert!(
            !admits_import(&r, &spec, "urn:ngsi-ld:V:sk_presov:9"),
            "an id outside both the registration and the query is refused"
        );
        // no query selection at all: only the registration scope admits
        let none = crate::registry::CsrSpec::default();
        assert!(!admits_import(&r, &none, "urn:ngsi-ld:V:sk_zvolen:7"));
        // exact query ids admit exactly themselves
        let exact = crate::registry::CsrSpec {
            ids: Some(vec!["urn:ngsi-ld:V:sk_zvolen:7".into()]),
            ..Default::default()
        };
        assert!(admits_import(&r, &exact, "urn:ngsi-ld:V:sk_zvolen:7"));
        assert!(!admits_import(&r, &exact, "urn:ngsi-ld:V:sk_zvolen:8"));
    }

    /// 4.3.6.1/5.12: an idPattern-scoped registration gates payload items
    /// exactly like an exact-id one — a foreign-razidlo item is not this
    /// source's data; an id-less fragment cannot be disproven.
    #[test]
    fn covers_item_honours_entityinfo_id_patterns() {
        let mut r = reg("redirect");
        r.ent_patterns = vec!["^urn:ngsi-ld:V:sk_bb:.*$".into()];
        let st = AppState::new("me".into());
        let ctx = st.loader.core();
        let item = |id: Option<&str>| {
            let mut m = Map::new();
            if let Some(id) = id {
                m.insert("id".into(), Value::String(id.into()));
            }
            m
        };
        assert!(r.covers_item(&item(Some("urn:ngsi-ld:V:sk_bb:1")), &ctx));
        assert!(
            !r.covers_item(&item(Some("urn:ngsi-ld:V:sk_po:1")), &ctx),
            "a foreign-razidlo item must not be covered"
        );
        assert!(
            r.covers_item(&item(None), &ctx),
            "id-less fragments stay covered"
        );
    }

    /// Table 5.2.40-1: "In the multi-tenancy use case (see clause 4.14), this
    /// id shall be identifying a specific Tenant within a registered Context
    /// Source." One alias for every tenant of a broker makes cross-tenant
    /// federation inside that broker look like a loop.
    #[test]
    fn alias_identifies_the_tenant_not_just_the_broker() {
        let tenant = |s: &str| antares_model::TenantId::new(s).expect("tenant");
        // the default tenant keeps the bare alias — 6.3.14's own convention
        // (the header is omitted, not sent as "default"), and the wire format
        // every single-tenant peer already registered
        assert_eq!(alias_for("antares1", &tenant("default")), "antares1");
        assert_eq!(alias_for("antares1", &tenant("zvolen")), "antares1~zvolen");
        // a chain naming this broker in ANOTHER tenant is not a loop: the
        // registration points at a different (source, tenant) pair
        let h = hdrs(Some("1.1 antares1~zvolen"));
        assert!(via_loop(&h, &alias_for("antares1", &tenant("zvolen"))));
        assert!(!via_loop(
            &h,
            &alias_for("antares1", &tenant("banskabystrica"))
        ));
        assert!(
            !via_loop(&h, &alias_for("antares1", &tenant("default"))),
            "the default tenant of this broker is its own Context Source"
        );
        // `~` cannot occur in a TenantId and is rejected in a configured
        // alias, so the two halves can never blur into each other
        assert!(antares_model::TenantId::new("a~b").is_err());
    }

    /// Table 6.3.18-2: "the listing of previously encountered Context Sources
    /// supplied is used when determining matching registrations", and 5.2.9
    /// gives a registration the peer's `contextSourceAlias` "which is used to
    /// identify loops". A source already in the chain is therefore not a
    /// match — and the tenant-specific alias keeps that per (source, tenant).
    #[tokio::test]
    async fn registered_alias_in_the_via_chain_is_not_a_matching_registration() {
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        for (id, alias) in [
            ("urn:ngsi-ld:ContextSourceRegistration:visited", "peer1"),
            ("urn:ngsi-ld:ContextSourceRegistration:fresh", "peer2"),
            ("urn:ngsi-ld:ContextSourceRegistration:anon", ""),
        ] {
            let mut doc = json!({
                "id": id,
                "type": "ContextSourceRegistration",
                "endpoint": "http://peer:9090",
                "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
            });
            if !alias.is_empty() {
                doc["contextSourceAlias"] = json!(alias);
            }
            st.store
                .create(&tenant, Kind::Registration, id, doc)
                .await
                .expect("seed registration");
        }
        let spec = crate::registry::CsrSpec {
            types: Some(vec![
                "https://uri.etsi.org/ngsi-ld/default-context/Vehicle".into()
            ]),
            ..Default::default()
        };
        let all = matching_regs(&st, &tenant, &spec, &ctx, &hdrs(None))
            .await
            .expect("registrations");
        assert_eq!(all.len(), 3, "no Via ⇒ every registration matches");
        let via = hdrs(Some("1.1 peer1"));
        let left = matching_regs(&st, &tenant, &spec, &ctx, &via)
            .await
            .expect("registrations");
        let ids: Vec<&str> = left.iter().map(|r| r.reg_id.as_str()).collect();
        assert!(
            !ids.contains(&"urn:ngsi-ld:ContextSourceRegistration:visited"),
            "a source already in the Via chain must not match"
        );
        assert_eq!(
            ids.len(),
            2,
            "an unvisited peer and a registration with no alias still match"
        );
    }

    /// the registration mirror (hash order) and the store yield the
    /// matching registrations in one order, by id, so a 207 names the same
    /// registration whichever of the two answered.
    #[tokio::test]
    async fn matching_registrations_come_in_id_order_from_mirror_and_store() {
        let mut st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        let mirror = crate::mirror::DocMirror::default();
        for n in (0..12).rev() {
            let id = format!("urn:ngsi-ld:ContextSourceRegistration:r{n:02}");
            let doc = json!({
                "id": id,
                "type": "ContextSourceRegistration",
                "endpoint": format!("http://peer{n}:9090"),
                "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
            });
            mirror.apply("default", &id, Some(doc.clone()));
            st.store
                .create(&tenant, Kind::Registration, &id, doc)
                .await
                .expect("seed registration");
        }
        let spec = crate::registry::CsrSpec::default();
        let want: Vec<String> = (0..12)
            .map(|n| format!("urn:ngsi-ld:ContextSourceRegistration:r{n:02}"))
            .collect();
        let from_store: Vec<String> = matching_regs(&st, &tenant, &spec, &ctx, &hdrs(None))
            .await
            .expect("store")
            .into_iter()
            .map(|r| r.reg_id)
            .collect();
        assert_eq!(from_store, want, "the store answers by id");
        st.reg_mirror = Some(std::sync::Arc::new(mirror));
        let from_mirror: Vec<String> = matching_regs(&st, &tenant, &spec, &ctx, &hdrs(None))
            .await
            .expect("mirror")
            .into_iter()
            .map(|r| r.reg_id)
            .collect();
        assert_eq!(from_mirror, want, "the mirror answers in the store's order");
    }

    /// TS 104 175 9.7: a write whose Via names this broker is a
    /// detected loop whatever its registrations; nothing is forwarded.
    #[test]
    fn a_write_looping_back_is_508_whatever_its_registrations() {
        let t = antares_model::TenantId::new("default").expect("tenant");
        let h = hdrs(Some("1.1 me"));
        for set in [
            vec![reg("exclusive")],
            vec![reg("redirect")],
            vec![reg("inclusive")],
            vec![reg("exclusive"), reg("inclusive")],
            Vec::new(),
        ] {
            let mut regs = set;
            let resp = handle_via_loop(&h, "me", &t, &mut regs).expect("a loop");
            assert_eq!(resp.status(), StatusCode::LOOP_DETECTED);
            assert!(regs.is_empty(), "looping forwards must be dropped");
        }
        // no loop → untouched
        let mut regs = vec![reg("exclusive")];
        assert!(handle_via_loop(&hdrs(None), "me", &t, &mut regs).is_none());
        assert_eq!(regs.len(), 1);
    }

    /// 4.3.6.4 / 5.2.9 localOnly: "distributed operations associated to this
    /// Context Source Registration will act only on data held directly by
    /// the registered Context Source itself" — the flag must survive
    /// registration compilation so every forward can carry local=true.
    #[tokio::test]
    async fn local_only_survives_registration_compilation() {
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        for (id, local_only) in [
            ("urn:ngsi-ld:ContextSourceRegistration:lo", true),
            ("urn:ngsi-ld:ContextSourceRegistration:casc", false),
        ] {
            let mut doc = json!({
                "id": id,
                "type": "ContextSourceRegistration",
                "endpoint": "http://peer:9090",
                "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
            });
            if local_only {
                doc["localOnly"] = json!(true);
            }
            st.store
                .create(&tenant, Kind::Registration, id, doc)
                .await
                .expect("seed registration");
        }
        let spec = crate::registry::CsrSpec {
            types: Some(vec![
                "https://uri.etsi.org/ngsi-ld/default-context/Vehicle".into()
            ]),
            ..Default::default()
        };
        let regs = matching_regs(&st, &tenant, &spec, &ctx, &HeaderMap::new())
            .await
            .expect("registrations");
        let lo = |id: &str| {
            regs.iter()
                .find(|r| r.reg_id == id)
                .expect("compiled")
                .local_only
        };
        assert!(lo("urn:ngsi-ld:ContextSourceRegistration:lo"));
        assert!(!lo("urn:ngsi-ld:ContextSourceRegistration:casc"));
    }

    /// Table 5.2.34-1: management.localOnly — "distributed operations
    /// associated to this Context Source Registration will act only on data
    /// held directly by the registered Context Source itself".
    #[tokio::test]
    async fn management_local_only_survives_registration_compilation() {
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        let id = "urn:ngsi-ld:ContextSourceRegistration:mgmt-lo";
        let doc = json!({
            "id": id,
            "type": "ContextSourceRegistration",
            "endpoint": "http://peer:9090",
            "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
            "management": {"localOnly": true}
        });
        st.store
            .create(&tenant, Kind::Registration, id, doc)
            .await
            .expect("seed registration");
        let spec = crate::registry::CsrSpec {
            types: Some(vec![
                "https://uri.etsi.org/ngsi-ld/default-context/Vehicle".into()
            ]),
            ..Default::default()
        };
        let regs = matching_regs(&st, &tenant, &spec, &ctx, &HeaderMap::new())
            .await
            .expect("registrations");
        assert!(
            regs.iter()
                .find(|r| r.reg_id == id)
                .expect("compiled")
                .local_only,
            "management.localOnly must compile into the forward flag"
        );
    }

    /// 4.3.6.2: "An auxiliary Context Source Registration never overrides
    /// data held directly within a Context Broker" — supplementary attributes
    /// are included, conflicting ones lose to the base regardless of recency.
    #[test]
    fn auxiliary_merge_supplements_but_never_overrides() {
        let attr = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let extra = "https://uri.etsi.org/ngsi-ld/default-context/color";
        let mut base = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 1, "modifiedAt": "2020-01-01T00:00:00Z"}]
        });
        // aux instance is FRESHER and would win a 4.5.5.3 recency merge —
        // auxiliary mode must still lose the conflict, yet supplement `color`
        let add = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 2, "modifiedAt": "2026-01-01T00:00:00Z"}],
            extra: [{"type": "Property", "value": "red"}]
        });
        merge_docs(&mut base, &add, true);
        assert_eq!(base[attr][0]["value"], 1, "aux must not override local");
        assert_eq!(base[extra][0]["value"], "red", "aux supplement is included");
        // the same add as a non-aux inclusive source DOES win on recency
        let mut base2 = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 1, "modifiedAt": "2020-01-01T00:00:00Z"}]
        });
        merge_docs(&mut base2, &add, false);
        assert_eq!(base2[attr][0]["value"], 2);
    }

    /// 4.20: retrieveEntity implements only 5.7.1 — a source offering it
    /// alone is never a query target; queryEntity/queryBatch are.
    #[test]
    fn query_op_requires_query_support() {
        let reg =
            |ops: &[&str]| fed_reg_of("urn:r", &json!({"endpoint": "http://x", "operations": ops}));
        assert_eq!(reg(&["retrieveEntity"]).query_op(false), None);
        assert_eq!(reg(&["queryEntity"]).query_op(false), Some("queryEntity"));
        assert_eq!(reg(&["queryBatch"]).query_op(false), Some("queryBatch"));
        assert_eq!(reg(&["federationOps"]).query_op(false), Some("queryEntity"));
        assert_eq!(reg(&["retrieveOps"]).query_op(false), Some("queryEntity"));
        assert_eq!(reg(&["federationOps"]).query_op(true), Some("queryBatch"));
        assert_eq!(reg(&["retrieveOps"]).query_op(true), Some("queryEntity"));
    }

    async fn seed_reg(
        st: &AppState,
        tenant: &antares_model::TenantId,
        id: &str,
        mode: &str,
        entities: Value,
    ) {
        let doc = json!({
            "id": id,
            "type": "ContextSourceRegistration",
            "mode": mode,
            "operations": ["redirectionOps"],
            "endpoint": "http://peer:9090",
            "information": [{"entities": entities}],
        });
        st.store
            .create(tenant, Kind::Registration, id, doc)
            .await
            .expect("seed registration");
    }

    /// 5.2.9 / 5.12: an `idPattern` in the registration's EntityInfo matches
    /// a write addressed by id, so the write forwards to that source; a
    /// pattern the id does not match keeps the write local.
    #[tokio::test]
    async fn write_plan_forwards_a_write_by_id_to_an_id_pattern_registration() {
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        seed_reg(
            &st,
            &tenant,
            "urn:ngsi-ld:ContextSourceRegistration:cars",
            "exclusive",
            json!([{"idPattern": "urn:ngsi-ld:Vehicle:.*"}]),
        )
        .await;
        seed_reg(
            &st,
            &tenant,
            "urn:ngsi-ld:ContextSourceRegistration:bikes",
            "exclusive",
            json!([{"idPattern": "urn:ngsi-ld:Bike:.*"}]),
        )
        .await;
        let spec = crate::registry::CsrSpec {
            ids: Some(vec!["urn:ngsi-ld:Vehicle:1".into()]),
            ..Default::default()
        };
        let plan = write_plan(
            &st,
            &tenant,
            &spec,
            &ctx,
            &HashMap::new(),
            &HeaderMap::new(),
        )
        .await
        .expect("plan");
        let WritePlan::Forward(regs) = plan else {
            panic!("no Via chain, so nothing answers early");
        };
        let ids: Vec<&str> = regs.iter().map(|r| r.reg_id.as_str()).collect();
        assert_eq!(ids, vec!["urn:ngsi-ld:ContextSourceRegistration:cars"]);
    }

    /// 6.3.18: a `Via` chain that already names this broker is answered by
    /// the chain rule before any registration is used — with a single
    /// exclusive source that is the 508 of Table 6.3.18-2 — and a chain
    /// past the hop cap is 508 regardless of what matched.
    #[tokio::test]
    async fn write_plan_answers_a_via_loop_before_forwarding() {
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        seed_reg(
            &st,
            &tenant,
            "urn:ngsi-ld:ContextSourceRegistration:cars",
            "exclusive",
            json!([{"idPattern": "urn:ngsi-ld:Vehicle:.*"}]),
        )
        .await;
        let spec = crate::registry::CsrSpec {
            ids: Some(vec!["urn:ngsi-ld:Vehicle:1".into()]),
            ..Default::default()
        };
        let looped = write_plan(
            &st,
            &tenant,
            &spec,
            &ctx,
            &HashMap::new(),
            &hdrs(Some("1.1 me")),
        )
        .await
        .expect("plan");
        let WritePlan::Answered(resp) = looped else {
            panic!("a Via chain naming this broker with one exclusive source is answered, not forwarded");
        };
        assert_eq!(resp.status(), 508);
        let deep: String = (0..=MAX_VIA_HOPS)
            .map(|i| format!("1.1 hop{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let WritePlan::Answered(resp) = write_plan(
            &st,
            &tenant,
            &spec,
            &ctx,
            &HashMap::new(),
            &hdrs(Some(&deep)),
        )
        .await
        .expect("plan") else {
            panic!("a chain past the hop cap is refused outright");
        };
        assert_eq!(resp.status(), 508);
        // no chain, no early answer: the same registration forwards
        assert!(matches!(
            write_plan(&st, &tenant, &spec, &ctx, &HashMap::new(), &HeaderMap::new()).await.expect("plan"),
            WritePlan::Forward(regs) if regs.len() == 1
        ));
    }

    /// 4.3.6.2: "Auxiliary distributed operations are limited to context
    /// information consumption operations" — write_regs must drop a matching
    /// auxiliary registration while keeping an inclusive one.
    #[tokio::test]
    async fn write_regs_exclude_auxiliary_registrations() {
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        for (id, mode) in [
            ("urn:ngsi-ld:ContextSourceRegistration:aux", "auxiliary"),
            ("urn:ngsi-ld:ContextSourceRegistration:inc", "inclusive"),
        ] {
            let doc = json!({
                "id": id,
                "type": "ContextSourceRegistration",
                "mode": mode,
                "operations": ["redirectionOps"],
                "endpoint": "http://peer:9090",
                "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
            });
            st.store
                .create(&tenant, Kind::Registration, id, doc)
                .await
                .expect("seed registration");
        }
        let spec = crate::registry::CsrSpec {
            types: Some(vec![
                "https://uri.etsi.org/ngsi-ld/default-context/Vehicle".into()
            ]),
            ..Default::default()
        };
        let regs = write_regs(
            &st,
            &tenant,
            &spec,
            &ctx,
            &HashMap::new(),
            &HeaderMap::new(),
        )
        .await
        .expect("registrations");
        let ids: Vec<&str> = regs.iter().map(|r| r.reg_id.as_str()).collect();
        assert_eq!(ids, vec!["urn:ngsi-ld:ContextSourceRegistration:inc"]);
    }

    /// 4.3.6.1: "Context Brokers shall respect" a Context Source's declared
    /// operations subset — explicit operation names and operation groups
    /// (5.2.9) both gate; anything outside the list must not be forwarded.
    #[test]
    fn operations_subset_gates_forwarding() {
        let mut r = reg("inclusive"); // ops = ["federationOps"], the 5.2.9 default
        assert!(r.supports("queryEntity"));
        assert!(r.supports("createSubscription"));
        assert!(
            !r.supports("createEntity"),
            "federationOps carries no provision operations"
        );
        r.ops = vec!["updateOps".into()];
        assert!(r.supports("updateAttrs"));
        assert!(!r.supports("queryEntity"));
        r.ops = vec!["createEntity".into()];
        assert!(r.supports("createEntity"), "explicit op name matches");
        assert!(!r.supports("deleteEntity"));
        r.ops = vec![];
        assert!(!r.supports("queryEntity"), "empty subset forwards nothing");
    }

    /// 4.3.6.1: "all constraints specified in the registration shall be
    /// respected" — a forwarded fragment is reduced to the attributes the
    /// RegistrationInfo covers; when nothing covered remains there is no
    /// forward at all (None).
    #[test]
    fn forwarded_fragment_reduced_to_registration_scope() {
        let st = AppState::new("me".into());
        let ctx = st.loader.core();
        let speed = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let mut r = reg("inclusive");
        r.attrs = Some(vec![speed.into()]);
        let obj = json!({
            "id": "urn:x", "type": "Vehicle",
            "speed": {"type": "Property", "value": 3},
            "color": {"type": "Property", "value": "red"},
            "@context": "https://example.org/ctx.jsonld"
        });
        let out = reduce_to_scope(obj.as_object().expect("obj"), &r, &ctx).expect("covered");
        let out = out.as_object().expect("out");
        assert!(out.contains_key("speed"));
        assert!(out.contains_key("id") && out.contains_key("type"));
        assert!(
            !out.contains_key("color"),
            "uncovered attribute must be dropped"
        );
        assert!(!out.contains_key("@context"));
        // nothing covered ⇒ no forwarded fragment
        let only_color = json!({
            "id": "urn:x", "type": "Vehicle",
            "color": {"type": "Property", "value": "red"}
        });
        assert!(reduce_to_scope(only_color.as_object().expect("obj"), &r, &ctx).is_none());
        // an unscoped registration (attrs: None) passes everything but @context
        r.attrs = None;
        let full = reduce_to_scope(obj.as_object().expect("obj"), &r, &ctx).expect("all");
        let full = full.as_object().expect("full");
        assert!(full.contains_key("color") && !full.contains_key("@context"));
    }

    /// 4.5.5.3 p.60: "if an expiresAt DateTime is present on the
    /// Attribute and the date lies in the past, it shall be discarded" —
    /// BEFORE the observedAt/modifiedAt recency comparison.
    #[test]
    fn merge_discards_expired_instances_before_recency() {
        let attr = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let mut base = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 1, "modifiedAt": "2026-01-01T00:00:00Z"}]
        });
        // fresher instance, but expired → must NOT win
        let add = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 2,
                    "modifiedAt": "2026-06-01T00:00:00Z",
                    "expiresAt": "2020-01-01T00:00:00Z"}]
        });
        merge_docs(&mut base, &add, false);
        assert_eq!(base[attr][0]["value"], 1, "expired instance was discarded");
        // an expired BASE instance loses to a live remote one even if fresher
        let mut base2 = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 1,
                    "modifiedAt": "2026-06-01T00:00:00Z",
                    "expiresAt": "2020-01-01T00:00:00Z"}]
        });
        let add2 = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 2, "modifiedAt": "2026-01-01T00:00:00Z"}]
        });
        merge_docs(&mut base2, &add2, false);
        assert_eq!(base2[attr][0]["value"], 2, "live instance replaces expired");
    }

    /// TS 104 175 8.5.3: "any attribute data where an observedAt DateTime is
    /// present shall take precedence ... If no observedAt is present, the
    /// attribute data with the most recent modifiedAt DateTime shall be
    /// provided": an old observation beats a newer write that observed
    /// nothing, whichever source answered first.
    #[test]
    fn merge_prefers_an_observed_instance_over_a_newer_unobserved_one() {
        let attr = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let observed = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": "observed",
                    "observedAt": "2020-01-01T00:00:00Z",
                    "modifiedAt": "2020-01-01T00:00:00Z"}]
        });
        let unobserved = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": "unobserved",
                    "modifiedAt": "2026-01-01T00:00:00Z"}]
        });
        for (first, second) in [(&observed, &unobserved), (&unobserved, &observed)] {
            let mut base = first.clone();
            merge_docs(&mut base, second, false);
            assert_eq!(base[attr][0]["value"], "observed", "{first} then {second}");
        }
        // between two observations the later one wins, between two
        // unobserved instances the later write
        let mut later = observed.clone();
        later[attr][0]["observedAt"] = json!("2021-01-01T00:00:00Z");
        later[attr][0]["value"] = json!("later");
        let mut base = observed.clone();
        merge_docs(&mut base, &later, false);
        assert_eq!(base[attr][0]["value"], "later");
        let mut newer = unobserved.clone();
        newer[attr][0]["modifiedAt"] = json!("2027-01-01T00:00:00Z");
        newer[attr][0]["value"] = json!("newer");
        let mut base = unobserved.clone();
        merge_docs(&mut base, &newer, false);
        assert_eq!(base[attr][0]["value"], "newer");
    }

    /// 4.5.5.3: entity-level expiresAt — missing from at least one received
    /// version → removed; present in all versions → furthest in the future.
    #[test]
    fn merge_entity_expires_at_intersection_and_max() {
        let mut base = json!({"id": "urn:x", "type": ["T"], "expiresAt": "2030-01-01T00:00:00Z"});
        let add = json!({"id": "urn:x", "type": ["T"], "expiresAt": "2031-01-01T00:00:00Z"});
        merge_docs(&mut base, &add, false);
        assert_eq!(base["expiresAt"], "2031-01-01T00:00:00Z");
        // one version without expiresAt → removed
        let add2 = json!({"id": "urn:x", "type": ["T"]});
        merge_docs(&mut base, &add2, false);
        assert!(base.get("expiresAt").is_none(), "expiresAt must be removed");
        // and never re-introduced by a later version that has one
        let add3 = json!({"id": "urn:x", "type": ["T"], "expiresAt": "2032-01-01T00:00:00Z"});
        merge_docs(&mut base, &add3, false);
        assert!(base.get("expiresAt").is_none());
    }

    /// 4.3.6.2: "An auxiliary Context Source Registration never overrides
    /// data held directly within a Context Broker." The entity-level
    /// expiresAt reconciliation is part of that data, so an auxiliary
    /// version can neither remove it nor push it further out.
    #[test]
    fn auxiliary_merge_never_touches_entity_expires_at() {
        let mut base = json!({"id": "urn:x", "type": ["T"], "expiresAt": "2030-01-01T00:00:00Z"});
        let aux_without = json!({"id": "urn:x", "type": ["T"]});
        merge_docs(&mut base, &aux_without, true);
        assert_eq!(
            base["expiresAt"], "2030-01-01T00:00:00Z",
            "an auxiliary version lacking expiresAt must not remove the broker's own"
        );
        let aux_later = json!({"id": "urn:x", "type": ["T"], "expiresAt": "2031-01-01T00:00:00Z"});
        merge_docs(&mut base, &aux_later, true);
        assert_eq!(
            base["expiresAt"], "2030-01-01T00:00:00Z",
            "an auxiliary version must not extend the broker's own expiresAt"
        );
    }

    /// 4.5.5.3 arbitrates on the most recent DateTime, and 4.6.3 lets the
    /// same instant be written with or without a fraction — so the winner
    /// must be chosen on the instant, never on the spelling.
    #[test]
    fn recency_arbitrates_on_the_instant_not_the_spelling() {
        let attr = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let mut base = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 1, "observedAt": "2026-01-01T00:00:01Z"}]
        });
        let add = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 2, "observedAt": "2026-01-01T00:00:01.500Z"}]
        });
        merge_docs(&mut base, &add, false);
        assert_eq!(
            base[attr][0]["value"], 2,
            "the later instant wins even though its string sorts lower"
        );
        // and the converse: a fraction that is EARLIER must not win
        let older = json!({
            "id": "urn:x", "type": ["T"],
            attr: [{"type": "Property", "value": 3, "observedAt": "2026-01-01T00:00:01.250Z"}]
        });
        merge_docs(&mut base, &older, false);
        assert_eq!(base[attr][0]["value"], 2, "an earlier instant must not win");
    }

    /// 4.5.5.2/4.5.7: the registration-scope filter narrows ATTRIBUTES, so
    /// the entity-level lifetime members must cross it — dropping expiresAt
    /// here made the 4.5.5.3 reconciliation delete the local one.
    #[test]
    fn scoped_import_keeps_the_entity_level_lifetime_members() {
        let speed = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let reg = FedReg {
            attrs: Some(vec![speed.to_owned()]),
            ..FedReg::default()
        };
        let remote = json!({
            "id": "urn:ngsi-ld:Vehicle:1",
            "type": "Vehicle",
            "expiresAt": "2030-01-01T00:00:00Z",
            "speed": {"type": "Property", "value": 1},
            "brandName": {"type": "Property", "value": "x"}
        });
        let ctx = antares_jsonld::Loader::new().core();
        let imported = import_entity(&remote, &reg, &ctx).expect("import");
        assert_eq!(
            imported["expiresAt"], "2030-01-01T00:00:00Z",
            "entity-level expiresAt must survive the scope filter"
        );
        assert!(
            imported
                .get("https://uri.etsi.org/ngsi-ld/default-context/brandName")
                .is_none(),
            "an out-of-scope attribute must not be imported"
        );
    }

    /// 4.5.5.2: a received version's entity-level expiresAt is pushed onto
    /// each Attribute instance — added where absent, capped where the
    /// Attribute's own expiresAt lies further in the future.
    #[test]
    fn merge_pushes_entity_expires_at_onto_attributes() {
        let attr = "https://uri.etsi.org/ngsi-ld/default-context/speed";
        let mut base = json!({"id": "urn:x", "type": ["T"]});
        let add = json!({
            "id": "urn:x", "type": ["T"],
            "expiresAt": "2030-01-01T00:00:00Z",
            attr: [
                {"type": "Property", "value": 1},
                {"type": "Property", "value": 2, "datasetId": "urn:ngsi-ld:Dataset:1",
                 "expiresAt": "2035-01-01T00:00:00Z"},
                {"type": "Property", "value": 3, "datasetId": "urn:ngsi-ld:Dataset:2",
                 "expiresAt": "2029-01-01T00:00:00Z"}
            ]
        });
        merge_docs(&mut base, &add, false);
        let inst = base[attr].as_array().expect("attr array");
        assert_eq!(inst[0]["expiresAt"], "2030-01-01T00:00:00Z", "added");
        assert_eq!(inst[1]["expiresAt"], "2030-01-01T00:00:00Z", "capped");
        assert_eq!(inst[2]["expiresAt"], "2029-01-01T00:00:00Z", "earlier kept");
    }

    /// 6.3.17: "the error response should be as informative as possible" —
    /// informative about the OPERATION, not about the deployment. The part
    /// that failed is identified by its Context Source Registration id
    /// (5.2.9), which the client can retrieve from /csourceRegistrations;
    /// the registration `endpoint` is not part of any client-facing payload,
    /// and a client able to provoke a partial failure must not be able to
    /// enumerate the address of every registered Context Source.
    #[tokio::test]
    async fn partial_failure_detail_omits_the_peer_endpoint() {
        use std::io::{Read, Write};
        crate::allow_private();
        // a Context Source that refuses every forwarded write
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
            }
        });
        let st = AppState::new("me".into());
        let tenant = antares_model::TenantId::new("default").expect("tenant");
        let mut r = reg("inclusive");
        r.endpoint = format!("http://127.0.0.1:{port}");
        let part = forward_part(
            &st,
            reqwest::Method::POST,
            format!("{}/ngsi-ld/v1/entities", r.endpoint),
            &[],
            &HeaderMap::new(),
            &tenant,
            &r,
            antares_jsonld::CORE_CONTEXT,
            Some(json!({"id": "urn:ngsi-ld:V:1", "type": "Vehicle"})),
        )
        .await;
        assert_eq!(part.status, 400, "the peer refused the write");
        // one failed forward + one succeeded local part ⇒ 207 Multi-Status
        let local = Part::local(204, "local write applied");
        let resp = combine(
            crate::Profile::default(),
            Some("urn:ngsi-ld:V:1"),
            vec![local, part],
            StatusCode::NO_CONTENT.into_response(),
            &tenant,
        );
        assert_eq!(resp.status(), StatusCode::MULTI_STATUS);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            !body.contains(&format!("127.0.0.1:{port}")),
            "the peer host:port must never reach the client, got {body}"
        );
        assert!(
            body.contains(&r.reg_id),
            "the registration id is the client-safe identifier, got {body}"
        );
    }

    /// 6.3.18: the Via header exists "to avoid infinite loops", and Table
    /// 6.3.18-2 makes its listing part of registration matching — every
    /// element is compared against every candidate registration. A chain
    /// longer than any real cascade is therefore both a loop symptom and a
    /// work amplifier, and is refused before the registrations are read.
    #[tokio::test]
    async fn via_chain_beyond_the_hop_ceiling_is_refused() {
        let chain = |n: usize| {
            (0..n)
                .map(|i| format!("1.1 hop{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let t = antares_model::TenantId::new("default").expect("tenant");
        let over = hdrs(Some(&chain(MAX_VIA_HOPS + 1)));
        assert!(
            via_loop(&over, "me"),
            "a chain past the ceiling is treated as a loop"
        );
        let mut regs = vec![reg("inclusive")];
        let resp = handle_via_loop(&over, "me", &t, &mut regs)
            .expect("an over-long Via chain must be refused");
        assert_eq!(resp.status(), StatusCode::LOOP_DETECTED);
        // and no registration is consulted: the candidate set is empty
        // without a single registration document being examined
        let st = AppState::new("me".into());
        let ctx = st.loader.core();
        let id = "urn:ngsi-ld:ContextSourceRegistration:hops";
        st.store
            .create(
                &t,
                Kind::Registration,
                id,
                json!({
                    "id": id,
                    "type": "ContextSourceRegistration",
                    "endpoint": "http://peer:9090",
                    "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
                }),
            ).await
            .expect("seed registration");
        let spec = crate::registry::CsrSpec {
            types: Some(vec![
                "https://uri.etsi.org/ngsi-ld/default-context/Vehicle".into()
            ]),
            ..Default::default()
        };
        assert!(
            matching_regs(&st, &t, &spec, &ctx, &over)
                .await
                .expect("registrations")
                .is_empty(),
            "no registration is matched past the hop ceiling"
        );
        // at the ceiling the chain is still processed normally
        let at = hdrs(Some(&chain(MAX_VIA_HOPS)));
        assert!(!via_loop(&at, "me"));
        assert!(handle_via_loop(&at, "me", &t, &mut vec![reg("inclusive")]).is_none());
        assert_eq!(
            matching_regs(&st, &t, &spec, &ctx, &at)
                .await
                .expect("registrations")
                .len(),
            1
        );
    }

    /// 5.7.2.4/4.23.1: `would_federate` only answers WHETHER a query leaves
    /// the local scope, so it never compiles a forwarding set — but its
    /// verdict must stay identical to the set's emptiness for every shape
    /// that gates matching (type, id, the Via chain, local scope).
    #[tokio::test]
    async fn would_federate_agrees_with_the_compiled_forward_set() {
        let st = AppState::new("me".into());
        let t = antares_model::TenantId::new("default").expect("tenant");
        let ctx = st.loader.core();
        let id = "urn:ngsi-ld:ContextSourceRegistration:wf";
        st.store
            .create(
                &t,
                Kind::Registration,
                id,
                json!({
                    "id": id,
                    "type": "ContextSourceRegistration",
                    "endpoint": "http://peer:9090",
                    "contextSourceAlias": "peer1",
                    "information": [{"entities": [{"type": "https://uri.etsi.org/ngsi-ld/default-context/Vehicle"}]}],
                }),
            ).await
            .expect("seed registration");
        let params = |kv: &[(&str, &str)]| {
            kv.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<HashMap<String, String>>()
        };
        for (p, headers, expected) in [
            (params(&[("type", "Vehicle")]), hdrs(None), true),
            (params(&[("type", "Parking")]), hdrs(None), false),
            (
                params(&[("type", "Vehicle"), ("local", "true")]),
                hdrs(None),
                false,
            ),
            (
                params(&[("type", "Vehicle")]),
                hdrs(Some("1.1 peer1")),
                false,
            ),
            (
                params(&[("type", "Vehicle")]),
                hdrs(Some("1.1 other")),
                true,
            ),
        ] {
            assert_eq!(
                would_federate(&st, &t, &ctx, &p, &headers)
                    .await
                    .expect("registrations"),
                expected,
                "would_federate verdict for {p:?}"
            );
            assert_eq!(
                active(&p)
                    && !matching_regs(&st, &t, &query_spec(&ctx, &p), &ctx, &headers)
                        .await
                        .expect("registrations")
                        .is_empty(),
                expected,
                "the compiled forward set must agree for {p:?}"
            );
        }
    }
}

#[cfg(test)]
mod clause_4_20 {
    use super::*;

    fn reg(ops: &[&str]) -> FedReg {
        FedReg {
            ops: ops.iter().map(|s| (*s).to_owned()).collect(),
            ..FedReg::default()
        }
    }

    /// Table 4.20-2: associationOps is federationOps WITHOUT the EntityMap
    /// support operations (and without createEntityMapQueryTemporal, which is
    /// in neither group).
    #[test]
    fn association_ops_exclude_the_entity_map_operations() {
        let r = reg(&["associationOps"]);
        for op in [
            "retrieveEntity",
            "queryEntity",
            "deleteSubscription",
            "retrieveContextSourceIdentity",
        ] {
            assert!(r.supports(op), "{op} is in associationOps");
        }
        for op in [
            "retrieveEntityMap",
            "updateEntityMap",
            "deleteEntityMap",
            "createEntityMapQueryEntity",
        ] {
            assert!(
                !r.supports(op),
                "{op} is NOT in associationOps (Table 4.20-2)"
            );
        }
    }

    /// Table 4.20-1/2: individual names match themselves; groups match their
    /// members; nothing matches createEntityMapQueryTemporal except itself.
    #[test]
    fn groups_and_individual_names() {
        assert!(reg(&["federationOps"]).supports("retrieveEntityMap"));
        assert!(reg(&["redirectionOps"]).supports("purgeEntity"));
        assert!(!reg(&["redirectionOps"]).supports("createSubscription"));
        assert!(reg(&["updateOps"]).supports("replaceAttrs"));
        assert!(!reg(&["updateOps"]).supports("deleteEntity"));
        assert!(reg(&["retrieveOps"]).supports("queryEntity"));
        assert!(!reg(&["retrieveOps"]).supports("retrieveTemporal"));
        assert!(reg(&["createEntityMapQueryTemporal"]).supports("createEntityMapQueryTemporal"));
        for group in ["federationOps", "associationOps", "redirectionOps"] {
            assert!(
                !reg(&[group]).supports("createEntityMapQueryTemporal"),
                "{group} does not include createEntityMapQueryTemporal"
            );
        }
    }
}

#[cfg(test)]
mod same_source_merge {
    use super::*;

    fn reg(id: &str, endpoint: &str, attrs: Option<&[&str]>, types: &[&str]) -> FedReg {
        FedReg {
            reg_id: id.into(),
            endpoint: endpoint.into(),
            mode: "inclusive".into(),
            ops: vec!["federationOps".into()],
            attrs: attrs.map(|a| a.iter().map(|s| (*s).to_owned()).collect()),
            ent_types: types.iter().map(|s| (*s).to_owned()).collect(),
            // type-only EntityInfo, as the registration builder reads it
            ent_unrestricted: true,
            ..FedReg::default()
        }
    }

    /// Two registrations for one Context Source become one forward whose
    /// scopes are the union; a different endpoint or mode stays separate.
    #[test]
    fn registrations_of_one_source_fold_into_one_forward() {
        let merged = merge_same_source(vec![
            reg("urn:r:1", "http://a", Some(&["speed"]), &["Vehicle"]),
            reg(
                "urn:r:2",
                "http://a",
                Some(&["heading", "speed"]),
                &["Vehicle"],
            ),
            reg("urn:r:3", "http://b", Some(&["speed"]), &["Vehicle"]),
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].reg_id, "urn:r:1");
        assert_eq!(
            merged[0].attrs.as_deref(),
            Some(&["speed".to_owned(), "heading".to_owned()][..])
        );
        assert_eq!(merged[1].endpoint, "http://b");

        // equal attribute scopes: the types union
        let merged = merge_same_source(vec![
            reg("urn:r:1", "http://a", Some(&["speed"]), &["Vehicle"]),
            reg("urn:r:2", "http://a", Some(&["speed"]), &["Bike"]),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].ent_types, ["Vehicle", "Bike"]);

        // 4.3.6.1, ETSI IOP_003_02_02: (Vehicle × all) and (Bike × speed)
        // folded would be (both × all), a scope neither registration declared
        let merged = merge_same_source(vec![
            reg("urn:r:1", "http://a", None, &["Vehicle"]),
            reg("urn:r:2", "http://a", Some(&["speed"]), &["Bike"]),
        ]);
        assert_eq!(merged.len(), 2, "an inexact union stays two forwards");

        // an unscoped registration widens the merged one to everything
        let merged = merge_same_source(vec![
            reg("urn:r:1", "http://a", Some(&["speed"]), &["Vehicle"]),
            reg("urn:r:2", "http://a", None, &[]),
        ]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].attrs.is_none());
        assert!(merged[0].ent_types.is_empty(), "and to every type");

        let mut other_mode = reg("urn:r:2", "http://a", None, &[]);
        other_mode.mode = "exclusive".into();
        let merged = merge_same_source(vec![reg("urn:r:1", "http://a", None, &[]), other_mode]);
        assert_eq!(merged.len(), 2, "a different mode is a different forward");
    }

    /// 4.3.6.1: a source "may indicate that they are only willing to respond
    /// to a limited subset of API operations. Context Brokers shall respect
    /// this". The fold unions the entity and attribute scope, so folding two
    /// registrations that declare different operations would send an
    /// operation only one of them offered for the OTHER's Entities.
    #[test]
    fn registrations_of_one_source_that_offer_different_operations_do_not_fold() {
        let mut reads = reg("urn:r:1", "http://a", None, &["Vehicle"]);
        reads.ops = vec!["queryEntity".into()];
        let mut writes = reg("urn:r:2", "http://a", None, &["Bike"]);
        writes.ops = vec!["createEntity".into()];
        let merged = merge_same_source(vec![reads, writes]);
        assert_eq!(
            merged.len(),
            2,
            "a different operation subset is a different forward"
        );
        assert!(
            merged[0].supports("queryEntity") && !merged[0].supports("createEntity"),
            "the read registration must not gain the write registration's operation"
        );
        assert_eq!(
            merged[0].ent_types,
            ["Vehicle"],
            "and must not gain its Entity scope either"
        );

        // the same subset written two ways is still one source: 5.2.9 lets
        // `operations` name a group, and the default IS a group
        let mut spelled_out = reg("urn:r:2", "http://a", None, &["Bike"]);
        spelled_out.ops = antares_model::operations::group_members("federationOps")
            .expect("the default group")
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let merged = merge_same_source(vec![
            reg("urn:r:1", "http://a", None, &["Vehicle"]),
            spelled_out,
        ]);
        assert_eq!(
            merged.len(),
            1,
            "federationOps and the names it stands for are one subset"
        );
        assert_eq!(merged[0].ent_types, ["Vehicle", "Bike"]);
    }
}
