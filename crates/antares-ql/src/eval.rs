// SPDX-License-Identifier: EUPL-1.2
//! In-memory `q=` evaluation against internal expanded entities — the
//! evaluator the query path and the subscription matcher share, so the two
//! cannot disagree; a gateway evaluating the same `q` gets the same answer.

use crate::{BracketReads, CmpOp, QNode, QPath, QValue};
use antares_jsonld::Context;
use serde_json::Value;
use std::cell::Cell;

/// Entity lookups one `q=` expression may buy while resolving 4.9
/// linked-entity terms (`attr{…}`, EXAMPLE 13/14). The hop count is capped
/// by the query language itself, but each hop fans out over every object of
/// a Relationship, so the walk costs fan-out^hops store reads. Exhausting
/// the budget yields no further target — the same outcome an unresolvable
/// linked entity already has — instead of a store scan per candidate entity.
pub const MAX_Q_LINK_LOOKUPS: usize = 512;

/// Entity resolver for 4.9 linked-entity subqueries (`attr{path}`,
/// EXAMPLE 13/14). Returns the expanded entity for a URI, or None when the
/// entity is unknown or the evaluation context has no store access — a
/// linked term then simply does not match.
pub type EntityLookup<'a> = &'a dyn Fn(&str) -> Option<Value>;

/// One q expression buys `MAX_Q_LINK_LOOKUPS` entity lookups for its
/// 4.9 linked-entity terms, shared by every term and every recursion branch.
pub fn eval_q(node: &QNode, entity: &Value, ctx: &Context, lookup: EntityLookup) -> bool {
    eval_node(node, entity, ctx, lookup, &Cell::new(MAX_Q_LINK_LOOKUPS))
}

fn eval_node(
    node: &QNode,
    entity: &Value,
    ctx: &Context,
    lookup: EntityLookup,
    budget: &Cell<usize>,
) -> bool {
    match node {
        QNode::And(items) => items
            .iter()
            .all(|n| eval_node(n, entity, ctx, lookup, budget)),
        QNode::Or(items) => items
            .iter()
            .any(|n| eval_node(n, entity, ctx, lookup, budget)),
        QNode::Exists { path, negated } => {
            let found = !resolve_qpath(entity, path, ctx, lookup, budget).is_empty();
            found != *negated
        }
        // 4.9: "If the target element corresponds to a Relationship or
        // ListRelationship, the combination of such target element with any
        // operator different than equal or unequal shall result in not
        // matching."
        QNode::Cmp { path, op, value } => {
            // The pattern of `~=` / `!~=` belongs to the Query Term, not to
            // the target: it is compiled once per term instead of once per
            // candidate value, and the compiled program is shared
            // process-wide, so re-evaluating the same term over the next
            // candidate entity or the next event costs no compile at all.
            // A pattern that does not compile has no L(R), so neither
            // operator matches (4.9 p.92) — that is what the `None` below
            // means downstream.
            let re = match (op, value) {
                (CmpOp::Pattern | CmpOp::NotPattern, QValue::Str(s)) => {
                    crate::regex::compile(s).ok()
                }
                _ => None,
            };
            resolve_qpath(entity, path, ctx, lookup, budget)
                .iter()
                .any(|(kind, v)| {
                    // a `valueType` is stored as the IRI its term expands to,
                    // so the term asked for is expanded the same way
                    let term = (*kind == TargetKind::Term).then(|| expand_val(value.clone(), ctx));
                    let want = term.as_ref().unwrap_or(value);
                    kind_allows(*kind, *op) && compare(v, *op, want, re.as_deref())
                })
        }
    }
}

/// 4.9 expandValues: rewrite the string values of query terms whose
/// top-level attribute is named in the comma-separated `expandValues` list —
/// each is expanded against the @context (JSON-LD type coercion), so e.g.
/// `gender==Male&expandValues=gender` compares against the Male URI
/// (EXAMPLE 12).
pub fn apply_expand_values(node: QNode, expand_values: Option<&str>, ctx: &Context) -> QNode {
    let Some(list) = expand_values else {
        return node;
    };
    let names: Vec<&str> = list.split(',').map(str::trim).collect();
    fn walk(node: QNode, names: &[&str], ctx: &Context) -> QNode {
        match node {
            QNode::And(items) => {
                QNode::And(items.into_iter().map(|n| walk(n, names, ctx)).collect())
            }
            QNode::Or(items) => QNode::Or(items.into_iter().map(|n| walk(n, names, ctx)).collect()),
            QNode::Cmp { path, op, value } if path.top().is_some_and(|t| names.contains(&t)) => {
                QNode::Cmp {
                    path,
                    op,
                    value: expand_val(value, ctx),
                }
            }
            other => other,
        }
    }
    walk(node, &names, ctx)
}

/// 4.9 names two lists of Attributes: `expandValues`, whose values "should
/// be expanded against the supplied @context using JSON-LD type coercion
/// prior to executing the query", and `jsonKeys`, whose values "are to be
/// considered uninterpretable as JSON-LD and should not be expanded" the
/// same way. The clause states no precedence for a name in both, so the
/// broker settles it: `jsonKeys` says what the value IS, `expandValues` only
/// asks for a comparison, and coercing a value the client has declared
/// unreadable builds a term the stored value can never carry. A name in
/// both lists is therefore left out of the expansion.
///
/// Returns the list [`apply_expand_values`] should read, or `None` when
/// nothing is left to expand. The entity query, the temporal query and a
/// Subscription's notification condition (Table 5.2.12-1) all carry the
/// pair, and all three read it here.
pub fn expansion_list(expand_values: Option<&str>, json_keys: Option<&str>) -> Option<String> {
    let names = expand_values?;
    let Some(raw) = json_keys else {
        return Some(names.to_owned());
    };
    let raw: Vec<&str> = raw.split(',').map(str::trim).collect();
    let kept: Vec<&str> = names
        .split(',')
        .map(str::trim)
        .filter(|n| !raw.contains(n))
        .collect();
    (!kept.is_empty()).then(|| kept.join(","))
}

/// The lists a Query carries beside `q`, applied. TS 104 175 7.2.3.2 defines
/// the first two; `langProperties` comes from the ETSI suite (019_26).
/// `expandValues` less `jsonKeys` coerces the values compared against
/// ([`expansion_list`]), and `jsonKeys` and `langProperties` say what a
/// trailing bracket addresses. An absent list restricts nothing.
pub fn apply_value_lists(
    node: QNode,
    expand_values: Option<&str>,
    json_keys: Option<&str>,
    lang_properties: Option<&str>,
    ctx: &Context,
) -> QNode {
    fn walk(node: &mut QNode, json: Option<&[&str]>, lang: &[&str]) {
        match node {
            QNode::And(items) | QNode::Or(items) => {
                items.iter_mut().for_each(|n| walk(n, json, lang));
            }
            QNode::Cmp { path, .. } | QNode::Exists { path, .. } => {
                let named = |list: &[&str]| path.path.iter().any(|p| list.contains(&p.as_str()));
                path.bracket_reads = if named(lang) {
                    BracketReads::Language
                } else if json.is_some_and(|j| !named(j)) {
                    BracketReads::NotJson
                } else {
                    BracketReads::Any
                };
            }
        }
    }
    let names =
        |list: &'_ str| -> Vec<String> { list.split(',').map(|n| n.trim().to_owned()).collect() };
    let mut node = apply_expand_values(
        node,
        expansion_list(expand_values, json_keys).as_deref(),
        ctx,
    );
    let json = json_keys.map(names);
    let lang = lang_properties.map(names).unwrap_or_default();
    let json: Option<Vec<&str>> = json
        .as_ref()
        .map(|j| j.iter().map(String::as_str).collect());
    let lang: Vec<&str> = lang.iter().map(String::as_str).collect();
    walk(&mut node, json.as_deref(), &lang);
    node
}

/// A Query Term value with each string expanded as a JSON-LD term.
fn expand_val(v: QValue, ctx: &Context) -> QValue {
    match v {
        QValue::Str(s) => QValue::Str(ctx.expand_key(&s)),
        QValue::List(items) => {
            QValue::List(items.into_iter().map(|i| expand_val(i, ctx)).collect())
        }
        other => other,
    }
}

/// Which value-defining member the target element carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Value,
    Object,
    LanguageMap,
    Vocab,
    Json,
    ValueList,
    ObjectList,
    /// `valueType`, a vocabulary term.
    Term,
}

impl BracketReads {
    fn admits(self, kind: TargetKind) -> bool {
        match self {
            BracketReads::Any => true,
            BracketReads::NotJson => kind != TargetKind::Json,
            BracketReads::Language => kind == TargetKind::LanguageMap,
        }
    }
}

fn kind_allows(kind: TargetKind, op: CmpOp) -> bool {
    match kind {
        TargetKind::Object | TargetKind::ObjectList => matches!(op, CmpOp::Eq | CmpOp::Ne),
        _ => true,
    }
}

/// Resolve a 4.9 attribute path — linked-entity hops first (EXAMPLE 13/14),
/// then the dotted path with its optional trailing bracket.
///
/// The hop count is capped by the query language, but each hop fans out over
/// every object of the Relationship, so the walk is bounded by WORK: the
/// shared `budget` counts entity lookups across every branch, and an
/// exhausted budget resolves to no target — the outcome an unresolvable
/// linked entity already has.
fn resolve_qpath(
    entity: &Value,
    qp: &QPath,
    ctx: &Context,
    lookup: EntityLookup,
    budget: &Cell<usize>,
) -> Vec<(TargetKind, Value)> {
    let Some(link) = qp.links.first() else {
        return resolve_targets(entity, qp, ctx);
    };
    let iri = ctx.expand_key(&link.attr);
    let Some(instances) = entity.get(&iri).and_then(Value::as_array) else {
        return vec![];
    };
    let mut uris: Vec<&str> = Vec::new();
    for inst in instances {
        match inst.get("object") {
            Some(Value::String(s)) => uris.push(s),
            Some(Value::Array(a)) => uris.extend(a.iter().filter_map(Value::as_str)),
            _ => {}
        }
        if let Some(Value::Array(a)) = inst.get("objectList") {
            uris.extend(a.iter().filter_map(Value::as_str));
        }
    }
    let rest = QPath {
        links: qp.links.get(1..).unwrap_or_default().to_vec(),
        path: qp.path.clone(),
        bracket: qp.bracket.clone(),
        bracket_reads: qp.bracket_reads,
    };
    let mut out = Vec::new();
    for uri in uris {
        let Some(left) = budget.get().checked_sub(1) else {
            break;
        };
        budget.set(left);
        let Some(linked) = lookup(uri) else { continue };
        // EXAMPLE 14 type hint: only consider target entities of these types
        if !link.types.is_empty() {
            let matched = linked
                .get("type")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .any(|t| link.types.iter().any(|hint| ctx.expand_key(hint) == t))
                });
            if !matched {
                continue;
            }
        }
        out.extend(resolve_qpath(&linked, &rest, ctx, lookup, budget));
    }
    out
}

/// Resolve a dotted q path to candidate (kind, value) targets across
/// instances.
fn resolve_targets(entity: &Value, qp: &QPath, ctx: &Context) -> Vec<(TargetKind, Value)> {
    let Some(first) = qp.path.first() else {
        return vec![];
    };
    let iri = ctx.expand_key(first);
    let Some(instances) = entity.get(&iri).and_then(Value::as_array) else {
        return vec![];
    };
    let mut out = Vec::new();
    for inst in instances {
        collect(
            inst,
            qp.path.get(1..).unwrap_or_default(),
            qp.bracket.as_deref(),
            qp.bracket_reads,
            ctx,
            &mut out,
        );
    }
    out
}

fn collect(
    inst: &Value,
    rest: &[String],
    bracket: Option<&[String]>,
    reads: BracketReads,
    ctx: &Context,
    out: &mut Vec<(TargetKind, Value)>,
) {
    let Some((seg, tail)) = rest.split_first() else {
        terminal(inst, bracket, reads, ctx, out);
        return;
    };
    // 1. sub-attribute step (expanded key)
    let iri = ctx.expand_key(seg);
    // 0. a core member of the instance, kept under its own name by
    // expansion: `temperature.observedAt>=...` (4.9 EXAMPLE 8), `unitCode`
    // and `valueType`, each a plain value and the last segment
    if tail.is_empty() && bracket.is_none() {
        // The core @context maps `valueType` to another IRI (or, before
        // V1.9, to none); the member is still the instance's own unless a
        // sub-Attribute took the name.
        let core = iri
            .strip_prefix("https://uri.etsi.org/ngsi-ld/")
            .filter(|name| inst.get(*name).is_some())
            .or_else(|| inst.get(&iri).is_none().then_some(seg.as_str()))
            .filter(|name| matches!(*name, "observedAt" | "unitCode" | "valueType"));
        if let Some((name, v)) = core
            .and_then(|name| Some((name, inst.get(name)?)))
            .filter(|(_, v)| v.is_string())
        {
            match name {
                // a LanguageProperty keeps the bare term `langString`
                "valueType" => out.push((TargetKind::Term, expand_vocab(v, ctx))),
                _ => push_target(TargetKind::Value, v, out),
            }
            return;
        }
    }
    if let Some(subs) = inst.get(&iri).and_then(Value::as_array) {
        for s in subs {
            collect(s, tail, bracket, reads, ctx, out);
        }
        return;
    }
    // 2. legacy value-path step: navigate into the value object (pre-bracket
    // dotted access, kept as a superset of the 4.9 bracket form)
    if let Some((kind, v)) = comparable_value(inst) {
        if let Some(nested) = navigate(v, rest) {
            match bracket {
                None => push_target(kind, nested, out),
                Some(b) => {
                    if let Some(deeper) = navigate(nested, b).filter(|_| reads.admits(kind)) {
                        push_target(kind, deeper, out);
                    }
                }
            }
        }
    }
}

/// Terminal instance: extract the target value, applying the trailing
/// bracket — a language filter on a LanguageProperty (4.9 Equal/Unequal
/// languageMap semantics), a MemberExpression into a compound value
/// (EXAMPLE 9/10/11) otherwise.
fn terminal(
    inst: &Value,
    bracket: Option<&[String]>,
    reads: BracketReads,
    ctx: &Context,
    out: &mut Vec<(TargetKind, Value)>,
) {
    let Some((kind, v)) = comparable_value(inst) else {
        return;
    };
    if bracket.is_some() && !reads.admits(kind) {
        return;
    }
    match (bracket, kind) {
        (None, TargetKind::Vocab) => {
            // 4.9: "If the target element is a VocabProperty, the target
            // value shall be expanded according to the @context."
            out.push((kind, expand_vocab(v, ctx)));
        }
        // 4.9: with no target language "the target value is defined as a
        // value from any of the key-value pairs held within the languageMap"
        // — the bare name reads as `[*]`, never as the map object
        (None, TargetKind::LanguageMap) => terminal(inst, Some(&["*".to_owned()]), reads, ctx, out),
        (None, _) => push_target(kind, v, out),
        (Some(b), TargetKind::LanguageMap) => {
            let Some(map) = v.as_object() else { return };
            let [lang] = b else { return };
            if lang == "*" {
                // any language: ONE array target so that != requires no
                // matching value in ANY language (4.9 Unequal, color[*])
                let mut all = Vec::new();
                for val in map.values() {
                    match val {
                        Value::Array(a) => all.extend(a.iter().cloned()),
                        other => all.push(other.clone()),
                    }
                }
                out.push((kind, Value::Array(all)));
            } else if let Some(val) = map.get(lang) {
                out.push((kind, val.clone()));
            }
        }
        (Some(b), _) => {
            // MemberExpression into the compound value; undefined result =
            // "the target element shall be considered as non-existent".
            // Several reached (through an array of JSON objects) are ONE
            // array target, so == holds when one equals and != when none
            // does, as over [*] above (TS 104 175 7.2.3.4 conditions 8, 9)
            match reach(v, b).as_slice() {
                [] => {}
                [one] => push_target(kind, one, out),
                several => {
                    let mut all = Vec::new();
                    for val in several {
                        match val {
                            Value::Array(a) => all.extend(a.iter().cloned()),
                            other => all.push((*other).clone()),
                        }
                    }
                    push_target(kind, &Value::Array(all), out);
                }
            }
        }
    }
}

/// Expand a vocab value (string or array of strings) against the @context.
fn expand_vocab(v: &Value, ctx: &Context) -> Value {
    match v {
        Value::String(s) => Value::String(ctx.expand_key(s)),
        Value::Array(a) => Value::Array(a.iter().map(|x| expand_vocab(x, ctx)).collect()),
        other => other.clone(),
    }
}

fn navigate<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut cur = v;
    for seg in path {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// The values a trailing `[path]` reaches inside `v`. Through an array it
/// reaches into each JSON object of it (TS 104 175 7.2.3.4 conditions 8 and
/// 9), so one path may reach several values; none reached is a non-existent
/// target.
fn reach<'a>(v: &'a Value, path: &[String]) -> Vec<&'a Value> {
    let mut cur = vec![v];
    for seg in path {
        cur = cur
            .into_iter()
            .flat_map(|c| match c {
                Value::Array(items) => items.iter().filter_map(|i| i.get(seg)).collect(),
                other => other.get(seg).into_iter().collect::<Vec<_>>(),
            })
            .collect();
    }
    cur
}

/// 4.9 target value: annex C.6 lets a Property value be written as a JSON-LD
/// typed value, and the Value the Property carries is then the `@value`
/// member rather than the object around it. Members of a list are unwrapped
/// one by one, and a compound value — an object with no `@value` — is left
/// whole, so a MemberExpression still navigates it.
fn untyped(v: &Value) -> Value {
    match v {
        Value::Object(o) => o.get("@value").cloned().unwrap_or_else(|| v.clone()),
        Value::Array(a) => Value::Array(a.iter().map(untyped).collect()),
        other => other.clone(),
    }
}

/// One target, with the typed-value unwrap on the kinds that can carry one.
/// A JsonProperty is not one of them: the core `@context` types its `json`
/// member `@json`, so an `@value` inside it is data, not JSON-LD.
fn push_target(kind: TargetKind, v: &Value, out: &mut Vec<(TargetKind, Value)>) {
    let v = match kind {
        TargetKind::Value | TargetKind::ValueList => untyped(v),
        _ => v.clone(),
    };
    out.push((kind, v));
}

fn comparable_value(inst: &Value) -> Option<(TargetKind, &Value)> {
    let obj = inst.as_object()?;
    antares_jsonld::VALUE_MEMBERS.iter().find_map(|(k, _)| {
        let v = obj.get(*k)?;
        Some((target_kind(k)?, v))
    })
}

/// What a value-defining member holds; `None` for a member this evaluator
/// has no comparison for (`value_members_all_have_a_target_kind` keeps
/// that empty).
fn target_kind(member: &str) -> Option<TargetKind> {
    Some(match member {
        "value" => TargetKind::Value,
        "object" => TargetKind::Object,
        "languageMap" => TargetKind::LanguageMap,
        "vocab" => TargetKind::Vocab,
        "json" => TargetKind::Json,
        "valueList" => TargetKind::ValueList,
        "objectList" => TargetKind::ObjectList,
        _ => return None,
    })
}

/// Do target and Query Term value share a datatype? 4.9 hangs two opposite
/// rules on this: Equal (and the ordering operators) treat a mismatch as "not
/// matching", Unequal treats it as unequal — i.e. a MATCH.
fn same_datatype(target: &Value, want: &QValue) -> bool {
    match want {
        QValue::Num(_) => target.is_number(),
        QValue::Str(_) => target.is_string(),
        QValue::Bool(_) => target.is_boolean(),
        // a Range's value space is its endpoints' (the parser pins both to
        // one variant); Lists never reach this guard — they are unfolded
        // into per-element compares first, each applying its own rule
        QValue::Range(lo, _) => same_datatype(target, lo),
        QValue::List(_) => true,
    }
}

/// `re` is the pre-compiled pattern of the enclosing Query Term, `None`
/// when the operator is not a pattern operator or the pattern is invalid.
fn compare(target: &Value, op: CmpOp, want: &QValue, re: Option<&regex::Regex>) -> bool {
    // 4.9 ValueList — Equal p.90: "identical or equivalent to ANY of the list
    // values"; Unequal p.91: "neither identical nor equivalent to any of the
    // list values" / "does not include ANY of the list values" — i.e. every
    // per-element != must hold. Unfold before the array unwrap so the array
    // rules apply per list element.
    if let QValue::List(vals) = want {
        return match op {
            CmpOp::Eq => vals.iter().any(|v| compare(target, op, v, re)),
            CmpOp::Ne => vals.iter().all(|v| compare(target, op, v, re)),
            _ => false, // grammar-unreachable (parser rejects), stay safe
        };
    }
    if let Value::Array(items) = target {
        // 4.9 Unequal, p.91: "The target value does not include any of the list
        // values, if the target value is an array (e.g. matches
        // ["blue","black","green"], but not ["blue","red","green"])" — so for
        // `!=` EVERY element must differ. Same reading for `!~=` ("shall not
        // be in L(R)" — one matching element would be in it). `.any()` is
        // right for the rest.
        return match op {
            CmpOp::Ne | CmpOp::NotPattern => items.iter().all(|i| compare(i, op, want, re)),
            _ => items.iter().any(|i| compare(i, op, want, re)),
        };
    }
    // 4.9 Unequal, p.92: "If the data type of the target value and the data
    // type of the Query Term value are different, then they shall be
    // considered unequal." Equal carries the mirror-image rule, so this guard
    // is deliberately asymmetric and must run before the casts below — which
    // all return false on a failed cast. (`!~=` is NOT symmetric with `!=`
    // here: p.92 "If the target value data type is different than String then
    // it shall be considered as not matching" — so no early true for it.)
    if op == CmpOp::Ne && !same_datatype(target, want) {
        return true;
    }
    // 4.9 Range — Equal p.90: "in the interval between the minimum and
    // maximum of the range (both included)"; Unequal p.91: "not in the
    // interval".
    if let QValue::Range(lo, hi) = want {
        return match op {
            CmpOp::Eq => in_range(target, lo, hi),
            CmpOp::Ne => !in_range(target, lo, hi),
            _ => false, // grammar-unreachable (parser rejects), stay safe
        };
    }
    match want {
        QValue::Num(n) => {
            let Some(t) = target.as_f64() else {
                return false;
            };
            num_cmp(t, op, *n)
        }
        QValue::Bool(b) => match op {
            CmpOp::Eq => target.as_bool() == Some(*b),
            CmpOp::Ne => target.as_bool().is_some_and(|t| t != *b),
            _ => false,
        },
        QValue::Str(s) => {
            let Some(t) = target.as_str() else {
                return false;
            };
            // 4.9 p.92: "When comparing dates or times, the order relation
            // considered shall be a temporal one" (EXAMPLE 8 of the clause is
            // exactly this: `?q=temperature.observedAt>=2017-12-24T12:00:00Z`).
            // Two spellings of one instant are equal too, which a jsonpath
            // string compare cannot say, so `ngsild_ql::sql` leaves a
            // DateTime literal to this function.
            if !matches!(op, CmpOp::Pattern | CmpOp::NotPattern) {
                if let (Some(tk), Some(sk)) = (temporal_key(t), temporal_key(s)) {
                    // equal length is equal base shape — a Time and a
                    // DateTime are not two points on one axis
                    if tk.len() == sk.len() {
                        return match op {
                            CmpOp::Gt => tk > sk,
                            CmpOp::Ge => tk >= sk,
                            CmpOp::Lt => tk < sk,
                            CmpOp::Eq => tk == sk,
                            CmpOp::Ne => tk != sk,
                            _ => tk <= sk,
                        };
                    }
                }
            }
            match op {
                CmpOp::Eq => t == s,
                CmpOp::Ne => t != s,
                CmpOp::Gt => t > s.as_str(),
                CmpOp::Ge => t >= s.as_str(),
                CmpOp::Lt => t < s.as_str(),
                CmpOp::Le => t <= s.as_str(),
                CmpOp::Pattern => re.is_some_and(|re| re.is_match(t)),
                // p.92: target "shall not be in the L(R)" — an invalid regex
                // has no L(R), treat as not matching (same posture as ~=)
                CmpOp::NotPattern => re.is_some_and(|re| !re.is_match(t)),
            }
        }
        // both are answered by the unfold guards at the top of this
        // function; false is the same posture the arms there take
        QValue::List(_) | QValue::Range(..) => false,
    }
}

/// Canonical ordering key for a 4.6.3 DateTime or Time: the trailing `Z`
/// dropped and the optional seconds fraction (`.`, or the request-side `,`)
/// zero-padded to six digits, so string order equals temporal order across
/// spellings of one instant. Without it `.` (0x2E) sorts before `Z` (0x5A)
/// and `…:00.500Z` reads as EARLIER than `…:00Z`. A Date carries no fraction
/// and already orders lexicographically, so it needs no key. `None` for
/// anything that is neither shape, which leaves an ordinary string ordered
/// as a string. `antares_model::dt_key` is the same rule for the DateTime
/// shape alone, and returns its input unchanged rather than `None`, which is
/// why the two are not one function.
pub(crate) fn temporal_key(s: &str) -> Option<String> {
    let body = s.strip_suffix('Z')?;
    let (base, frac) = body.split_once(['.', ',']).unwrap_or((body, ""));
    // hh:mm:ss (Time) or YYYY-MM-DDThh:mm:ss (DateTime). What counts as a
    // DateTime is 4.6.3's shape, and it is decided by the one function every
    // other layer asks: a length of nineteen is not a date, and treating an
    // arbitrary nineteen-character string ending in Z as an instant is how a
    // string range stops being a string range (4.9 p.92).
    let shaped = match base.len() {
        19 => antares_jsonld::parse_datetime(s),
        // a Time carries no calendar part to validate, only its own shape
        8 => base.bytes().enumerate().all(|(i, b)| {
            if i == 2 || i == 5 {
                b == b':'
            } else {
                b.is_ascii_digit()
            }
        }),
        _ => false,
    };
    (shaped && frac.len() <= 6 && frac.bytes().all(|c| c.is_ascii_digit()))
        .then(|| format!("{base}.{frac:0<6}"))
}

/// `t ∈ [lo, hi]`, both included (4.9 p.90). The parser guarantees both
/// endpoints share one variant and are never booleans.
fn in_range(target: &Value, lo: &QValue, hi: &QValue) -> bool {
    match (lo, hi) {
        (QValue::Num(a), QValue::Num(b)) => target.as_f64().is_some_and(|t| t >= *a && t <= *b),
        // 4.9 p.92 again: a Range over dates or times is an interval on the
        // temporal axis, so its two inclusive bounds are compared the same
        // way the ordering operators are. A string range stays a string
        // range. (A Range only reaches SQL when both endpoints are Numbers,
        // so this arm has no Postgres twin to diverge from.)
        (QValue::Str(a), QValue::Str(b)) => target.as_str().is_some_and(|t| {
            match (temporal_key(t), temporal_key(a), temporal_key(b)) {
                (Some(tk), Some(ak), Some(bk)) if tk.len() == ak.len() && ak.len() == bk.len() => {
                    tk >= ak && tk <= bk
                }
                _ => t >= a.as_str() && t <= b.as_str(),
            }
        }),
        _ => false,
    }
}

fn num_cmp(t: f64, op: CmpOp, n: f64) -> bool {
    match op {
        CmpOp::Eq => t == n,
        CmpOp::Ne => t != n,
        CmpOp::Gt => t > n,
        CmpOp::Ge => t >= n,
        CmpOp::Lt => t < n,
        CmpOp::Le => t <= n,
        CmpOp::Pattern | CmpOp::NotPattern => false,
    }
}

#[cfg(test)]
mod clause_4_9_extensions {
    use super::*;
    use crate::parse_q;
    use antares_jsonld::Context;
    use serde_json::json;

    /// Every value-defining member antares-jsonld lists is one this
    /// evaluator can compare: a new attribute type added there and not here
    /// fails this, not a query that silently matches nothing.
    #[test]
    fn value_members_all_have_a_target_kind() {
        for (m, _) in antares_jsonld::VALUE_MEMBERS {
            assert!(target_kind(m).is_some(), "{m} has no target kind");
        }
        assert!(target_kind("unitCode").is_none());
    }

    fn ctx() -> std::sync::Arc<Context> {
        crate::test_core()
    }

    fn expand(doc: serde_json::Value) -> Value {
        antares_jsonld::expand_entity(
            doc.as_object().expect("obj"),
            &ctx(),
            antares_jsonld::ExpandOpts::default(),
        )
        .expect("expand")
    }

    fn q(doc: &Value, q: &str) -> bool {
        let ast = parse_q(q).expect(q);
        eval_q(&ast, doc, &ctx(), &|_| None)
    }

    /// 4.9 EXAMPLE 8 (and 7.2.3.2 EXAMPLE 9 of the API):
    /// `temperature.observedAt>=...` compares the Property's `observedAt`.
    #[test]
    fn observed_at_is_a_sub_attribute_path() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "temperature": {"type": "Property", "value": 20,
                "observedAt": "2017-12-24T13:00:00Z"}}));
        assert!(q(&e, "temperature.observedAt>=2017-12-24T12:00:00Z"));
        assert!(!q(&e, "temperature.observedAt<2017-12-24T12:00:00Z"));
        assert!(q(&e, "temperature.observedAt==2017-12-24T13:00:00Z"));
        assert!(!q(&e, "humidity.observedAt>=2017-12-24T12:00:00Z"));
        let unit = expand(json!({"id": "urn:x", "type": "T",
            "temperature": {"type": "Property", "value": 20, "unitCode": "CEL"}}));
        assert!(q(&unit, r#"temperature.unitCode=="CEL""#));
        assert!(
            !q(&unit, "temperature.observedAt>=2017-12-24T12:00:00Z"),
            "absent"
        );
    }

    /// TS 104 175 7.2.3.3: DateTimes compare as instants, `==` and `!=`
    /// included, whatever their fraction of seconds.
    #[test]
    fn datetime_equality_is_temporal() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "t": {"type": "Property", "value": 20, "observedAt": "2020-09-09T16:40:00.000Z"}}));
        assert!(q(&e, "t.observedAt==2020-09-09T16:40:00Z"));
        assert!(!q(&e, "t.observedAt!=2020-09-09T16:40:00Z"));
        assert!(!q(&e, "t.observedAt==2020-09-09T16:40:01Z"));
    }

    /// `valueType` is a vocabulary term: the short form and the IRI both
    /// match, and an Attribute without one matches no comparison.
    #[test]
    fn value_type_compares_as_a_term() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "a": {"type": "Property", "value": "x", "valueType": "String"},
            "b": {"type": "Property", "value": "x"}}));
        assert!(q(&e, "a.valueType"));
        assert!(q(&e, r#"a.valueType=="String""#));
        assert!(q(
            &e,
            r#"a.valueType=="https://uri.etsi.org/ngsi-ld/default-context/String""#
        ));
        assert!(q(&e, r#"a.valueType!="Number""#));
        let l = expand(json!({"id": "urn:x", "type": "T", "a": {
            "type": "LanguageProperty", "languageMap": {"fr": "x"}, "valueType": "langString"}}));
        assert!(q(&l, r#"a.valueType=="langString""#));
        assert!(q(
            &l,
            r#"a.valueType=="http://www.w3.org/1999/02/22-rdf-syntax-ns#langString""#
        ));
        assert!(!q(&e, "b.valueType"));
        assert!(!q(&e, r#"b.valueType!="Number""#));
    }

    /// `jsonKeys` and `langProperties` say what a bracket addresses.
    #[test]
    fn value_lists_narrow_the_bracket() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "j": {"type": "JsonProperty", "json": {"fr": "a"}},
            "p": {"type": "Property", "value": {"fr": "a"}},
            "l": {"type": "LanguageProperty", "languageMap": {"fr": "a"}}}));
        let hit = |query: &str, json: Option<&str>, lang: Option<&str>| {
            let ast = apply_value_lists(parse_q(query).expect(query), None, json, lang, &ctx());
            eval_q(&ast, &e, &ctx(), &|_| None)
        };
        let j = r#"j[fr]=="a""#;
        assert!(hit(j, None, None) && hit(j, Some("j"), None));
        assert!(!hit(j, Some("other"), None));
        let p = r#"p[fr]=="a""#;
        assert!(hit(p, Some("other"), None));
        assert!(!hit(p, None, Some("p")));
        assert!(hit(r#"l[fr]=="a""#, Some("other"), Some("l")));
    }

    /// 4.9 EXAMPLE 9/10/11: trailing [path] navigates the compound value
    /// (MemberExpression); undefined member = target non-existent.
    #[test]
    fn compound_value_trailing_path() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "address": {"type": "Property",
                "value": {"city": "Berlin", "street": "Ulrich Strasse"}},
            "sensor": {"type": "Property", "value": 40,
                "rawdata": {"type": "Property",
                    "value": {"airquality": {"particulate": 40, "PM20": 85}}}},
            "parkingTickets": {"type": "JsonProperty",
                "json": {"id": "85a6cc52", "value": "Overstay 60 minutes"}}}));
        assert!(q(&e, r#"address[city]=="Berlin""#), "EXAMPLE 9");
        assert!(!q(&e, r#"address[city]=="Paris""#));
        assert!(!q(&e, r#"address[postcode]=="Berlin""#), "undefined member");
        assert!(
            q(&e, "sensor.rawdata[airquality.particulate]==40"),
            "EXAMPLE 10"
        );
        assert!(!q(&e, "sensor.rawdata[airquality.missing]==40"));
        assert!(
            q(&e, r#"parkingTickets[value]=="Overstay 60 minutes""#),
            "EXAMPLE 11 (JsonProperty raw json navigation)"
        );
        // existence through the bracket: defined member exists, missing not
        assert!(q(&e, "address[city]"));
        assert!(!q(&e, "address[postcode]"));
    }

    /// TS 104 175 7.2.3.4 conditions 8 and 9: a trailing path into a value
    /// that is an array of JSON objects matches if one of the objects holds
    /// it (its example: `address[city]==Berlin` over London and Berlin), and
    /// `!=` then needs none of them to equal; the same over a ListProperty
    /// and a JsonProperty.
    #[test]
    fn trailing_path_matches_inside_an_array_of_json_objects() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "address": {"type": "Property",
                "value": [{"city": "London"}, {"city": "Berlin", "zip": "10115"}]},
            "stops": {"type": "ListProperty",
                "valueList": [{"city": "Rome"}, {"city": "Oslo"}]},
            "raw": {"type": "JsonProperty",
                "json": [{"to": {"city": "Kyiv"}}, {"to": {"city": "Lima"}}]}}));
        assert!(q(&e, r#"address[city]=="Berlin""#));
        assert!(q(&e, r#"address[city]=="Berlin","Tokyo""#));
        assert!(!q(&e, r#"address[city]=="Rome""#));
        assert!(!q(&e, r#"address[city]!="Berlin""#), "one element equals");
        assert!(q(&e, r#"address[city]!="Rome""#));
        assert!(q(&e, "address[zip]"), "held by one object");
        assert!(!q(&e, "address[street]"));
        assert!(q(&e, r#"stops[city]=="Oslo""#));
        assert!(q(&e, r#"raw[to.city]=="Lima""#));
        assert!(!q(&e, r#"raw[to.city]=="Rome""#));
    }

    /// 4.9 Equal/Unequal languageMap semantics: [lang] targets one language,
    /// [*] any; != over [*] requires NO value to match.
    #[test]
    fn language_property_filters() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "color": {"type": "LanguageProperty",
                "languageMap": {"fr": "rouge", "en": "red", "de": "rot"}},
            "names": {"type": "LanguageProperty",
                "languageMap": {"fr": ["chat", "rouge"], "en": ["red", "cat"]}}}));
        assert!(q(&e, r#"color[en]=="red""#));
        assert!(
            !q(&e, r#"color[en]=="rouge""#),
            "wrong language must not match"
        );
        assert!(q(&e, r#"color[*]=="rouge""#), "any-language match");
        assert!(!q(&e, r#"color[*]=="blau""#));
        assert!(
            q(&e, r#"names[en]=="cat""#),
            "array element in one language"
        );
        // Unequal: no matching value in ANY of the values
        assert!(q(&e, r#"color[en]!="rouge""#));
        assert!(!q(&e, r#"color[en]!="red""#));
        assert!(!q(&e, r#"color[*]!="red""#), "some language holds red");
        assert!(q(&e, r#"color[*]!="blau""#));
    }

    /// 4.9: "If the target element is a LanguageProperty, and no target
    /// language is specified, the target value is defined as a value from
    /// any of the key-value pairs held within the languageMap" — a bare
    /// name reads like `[*]`, not like the map object.
    #[test]
    fn language_property_without_a_filter_compares_any_language_value() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "color": {"type": "LanguageProperty",
                "languageMap": {"fr": "rouge", "en": "red"}},
            "names": {"type": "LanguageProperty",
                "languageMap": {"fr": ["chat", "rouge"], "en": ["red", "cat"]}}}));
        assert!(q(&e, r#"color=="red""#), "a value of any key-value pair");
        assert!(q(&e, r#"color=="blau","rouge""#));
        assert!(!q(&e, r#"color=="blau""#));
        assert!(!q(&e, r#"color!="red""#), "some language holds red");
        assert!(q(&e, r#"color!="blau""#));
        assert!(q(&e, r#"names=="cat""#), "an element of an array value");
        assert!(!q(&e, r#"names!="chat""#));
        assert!(q(&e, "color~=ou"));
        assert!(q(&e, "color"), "existence still holds");
    }

    /// 4.9 `patternOp RegExp`: an unquoted digit pattern is a regex over the
    /// String target, not a Number compared to it.
    #[test]
    fn an_unquoted_digit_pattern_matches_strings() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "code": {"type": "Property", "value": "A123"}}));
        assert!(q(&e, "code~=123"));
        assert!(q(&e, "code~=A..3"));
        assert!(!q(&e, "code!~=123"));
        assert!(!q(&e, "code~=124"));
    }

    /// 4.9: "If the target element is a VocabProperty, the target value shall
    /// be expanded according to the @context" — the default-context expansion
    /// makes a URI out of the vocab term, so only URI comparisons match.
    #[test]
    fn vocab_property_target_expansion() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "category": {"type": "VocabProperty", "vocab": "commercial"}}));
        assert!(
            q(
                &e,
                r#"category=="https://uri.etsi.org/ngsi-ld/default-context/commercial""#
            ),
            "expanded URI equality"
        );
        assert!(
            !q(&e, r#"category=="somethingelse""#),
            "non-matching literal"
        );
    }

    /// A vocab list expands term by term; any member equal to the URI matches.
    #[test]
    fn vocab_list_expands_every_term() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "category": {"type": "VocabProperty", "vocab": ["commercial", "public"]}}));
        assert!(q(
            &e,
            r#"category=="https://uri.etsi.org/ngsi-ld/default-context/public""#
        ));
        assert!(!q(&e, r#"category=="public""#));
    }

    /// Every 4.9 operator on a number, a boolean and a string: booleans
    /// answer only `==`/`!=`, a pattern never matches a number.
    #[test]
    fn every_operator_on_numbers_booleans_and_strings() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "n": {"type": "Property", "value": 5},
            "b": {"type": "Property", "value": true},
            "s": {"type": "Property", "value": "m"}}));
        for (query, want) in [
            ("n!=4", true),
            ("n!=5", false),
            ("n>=5", true),
            ("n<=4", false),
            ("n<6", true),
            (r#"n~="5""#, false),
            ("b==true", true),
            ("b!=false", true),
            ("b!=true", false),
            (r#"s>="m""#, true),
            (r#"s<"n""#, true),
            (r#"s<="l""#, false),
        ] {
            assert_eq!(q(&e, query), want, "{query}");
        }
    }

    /// every ordering operator at its own boundary, on
    /// numbers, plain strings and DateTimes — equal is outside `<`/`>` and
    /// inside `<=`/`>=`.
    #[test]
    fn ordering_operators_at_the_boundary() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "n": {"type": "Property", "value": 5},
            "s": {"type": "Property", "value": "m"},
            "t": {"type": "Property", "value": "2020-01-01T00:00:00Z"}}));
        for (query, want) in [
            ("n>5", false),
            ("n<5", false),
            ("n>4", true),
            ("n<=5", true),
            (r#"s>"m""#, false),
            (r#"s<"m""#, false),
            ("t<2020-01-01T00:00:00Z", false),
            ("t<2020-01-01T00:00:00.5Z", true),
            ("t>2020-01-01T00:00:00Z", false),
            ("t<=2020-01-01T00:00:00Z", true),
        ] {
            assert_eq!(q(&e, query), want, "{query}");
        }
    }

    /// 4.9 p.90: a Range includes both ends. A string range orders as
    /// strings; a temporal one only when all three are one shape, so a
    /// mixed range falls back to string order (`.5Z` sorts before `Z`).
    #[test]
    fn ranges_include_both_ends_and_mix_shapes_as_strings() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "s": {"type": "Property", "value": "m"},
            "t": {"type": "Property", "value": "2020-01-01T00:00:00.5Z"}}));
        for (query, want) in [
            (r#"s=="a".."z""#, true),
            (r#"s=="n".."z""#, false),
            (r#"s=="a".."l""#, false),
            (r#"s=="m".."m""#, true),
            ("t==2020-01-01T00:00:00Z..2020-01-02T00:00:00Z", true),
            ("t==2020-01-01T00:00:00Z..23:59:59Z", false),
        ] {
            assert_eq!(q(&e, query), want, "{query}");
        }
    }

    /// The legacy dotted step into a Property's object value, and a
    /// Relationship whose `object` is an array of URIs (each one followed).
    #[test]
    fn value_paths_and_object_arrays() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "address": {"type": "Property", "value": {"city": "Berlin"}}}));
        assert!(q(&e, r#"address.city=="Berlin""#));
        assert!(!q(&e, r#"address.city=="Rome""#));
        let d = |t: &str| format!("https://uri.etsi.org/ngsi-ld/default-context/{t}");
        let station = json!({"id": "urn:ngsi-ld:WS:1", "type": [d("WeatherStation")],
            d("sensor"): [{"type": "Relationship",
                "object": ["urn:ngsi-ld:Device:0", "urn:ngsi-ld:Device:345"]}]});
        let device = expand(json!({"id": "urn:ngsi-ld:Device:345", "type": "Device",
            "humidity": {"type": "Property", "value": 40}}));
        let lookup = |id: &str| (id == "urn:ngsi-ld:Device:345").then(|| device.clone());
        let ast = parse_q("sensor{humidity}==40").expect("parse");
        assert!(eval_q(&ast, &station, &ctx(), &lookup));
    }

    /// 4.9: "If the target element corresponds to a Relationship or
    /// ListRelationship, the combination of such target element with any
    /// operator different than equal or unequal shall result in not matching."
    #[test]
    fn relationship_ordering_operators_never_match() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "isParked": {"type": "Relationship", "object": "urn:ngsi-ld:P:5"}}));
        assert!(q(&e, r#"isParked=="urn:ngsi-ld:P:5""#));
        assert!(
            !q(&e, r#"isParked>"urn:ngsi-ld:P:4""#),
            "ordering op on Relationship"
        );
        assert!(!q(&e, r#"isParked<"urn:ngsi-ld:P:6""#));
        assert!(!q(&e, r#"isParked~="urn.*""#), "pattern op on Relationship");
    }

    /// 4.9 EXAMPLE 12: expandValues coerces the query term value through the
    /// @context, so a VocabProperty short term matches its expanded URI.
    #[test]
    fn expand_values_coercion() {
        let e = expand(json!({"id": "urn:x", "type": "T",
            "category": {"type": "VocabProperty", "vocab": "commercial"}}));
        let ast = parse_q("category==commercial").expect("parse");
        assert!(
            !eval_q(&ast, &e, &ctx(), &|_| None),
            "without expandValues the literal does not match the expanded vocab"
        );
        let ast = apply_expand_values(ast, Some("category"), &ctx());
        assert!(eval_q(&ast, &e, &ctx(), &|_| None), "EXAMPLE 12");
        // other attributes' values stay untouched
        let ast = apply_expand_values(
            parse_q(r#"other=="commercial""#).expect("parse"),
            Some("category"),
            &ctx(),
        );
        assert!(
            matches!(&ast, QNode::Cmp { value: QValue::Str(s), .. } if s == "commercial"),
            "{ast:?}"
        );
    }

    /// 4.9 EXAMPLE 13/14: linked entity subquery attr{[Type:]path} follows
    /// the Relationship object through the resolver; a missing resolver or
    /// non-matching type hint yields no match.
    #[test]
    fn linked_entity_subquery() {
        let station = expand(json!({"id": "urn:ngsi-ld:WS:123", "type": "WeatherStation",
            "sensor": {"type": "Relationship", "object": "urn:ngsi-ld:Device:345"}}));
        let device = expand(json!({"id": "urn:ngsi-ld:Device:345", "type": "Device",
            "humidity": {"type": "Property", "value": 40}}));
        let lookup = |id: &str| (id == "urn:ngsi-ld:Device:345").then(|| device.clone());
        let ast = parse_q("sensor{humidity}==40").expect("parse");
        assert!(eval_q(&ast, &station, &ctx(), &lookup), "EXAMPLE 13");
        let ast = parse_q("sensor{humidity}==50").expect("parse");
        assert!(!eval_q(&ast, &station, &ctx(), &lookup));
        // EXAMPLE 14: type hint — matching and non-matching
        let ast = parse_q("sensor{Device:humidity}==40").expect("parse");
        assert!(eval_q(&ast, &station, &ctx(), &lookup), "EXAMPLE 14");
        let ast = parse_q("sensor{Vehicle:humidity}==40").expect("parse");
        assert!(
            !eval_q(&ast, &station, &ctx(), &lookup),
            "type hint must filter"
        );
        // no resolver → no match, never an error
        let ast = parse_q("sensor{humidity}==40").expect("parse");
        assert!(!eval_q(&ast, &station, &ctx(), &|_| None));
    }

    /// 4.9: "If the target element is a Property, the target value is defined
    /// as the Value associated to such Property." Annex C.6 writes a
    /// DateTime-valued Property either as a string with `valueType` or as the
    /// JSON-LD typed value `{"@type": "DateTime", "@value": …}`; both carry
    /// the same Value, so both answer a Query Term the same way. The
    /// `!=` case is the one that goes wrong in both directions: 4.9 p.92
    /// makes a datatype mismatch a MATCH, so an unread wrapper turns the
    /// entity whose value IS the queried one into a match.
    #[test]
    fn a_typed_value_is_compared_by_the_value_it_carries() {
        let typed = expand(json!({"id": "urn:ngsi-ld:Vehicle:1", "type": "Vehicle",
            "testedAt": {"type": "Property",
                "value": {"@type": "DateTime", "@value": "2018-12-04T12:00:00Z"}}}));
        let bare = expand(json!({"id": "urn:ngsi-ld:Vehicle:2", "type": "Vehicle",
            "testedAt": {"type": "Property", "value": "2018-12-04T12:00:00Z"}}));
        for (term, want) in [
            ("testedAt==2018-12-04T12:00:00Z", true),
            ("testedAt!=2018-12-04T12:00:00Z", false),
            ("testedAt>=2017-12-24T12:00:00Z", true),
            ("testedAt<=2019-01-01T00:00:00Z", true),
            ("testedAt>2019-01-01T00:00:00Z", false),
            ("testedAt", true),
        ] {
            assert_eq!(q(&typed, term), want, "typed value, {term}");
            assert_eq!(q(&bare, term), want, "bare value, {term}");
        }
    }

    /// The same rule reaches a number written as a typed value, and the
    /// members of a ListProperty (4.5.6), whose Values are compared one by
    /// one — 4.9 Equal: "identical or equivalent to ANY of the list values".
    #[test]
    fn a_typed_number_and_a_typed_list_member_are_compared_the_same_way() {
        let e = expand(json!({"id": "urn:ngsi-ld:Vehicle:3", "type": "Vehicle",
            "speed": {"type": "Property", "value": {"@type": "Number", "@value": 60}},
            "marks": {"type": "ListProperty", "valueList": [
                {"@type": "DateTime", "@value": "2018-12-04T12:00:00Z"},
                {"@type": "DateTime", "@value": "2020-01-01T00:00:00Z"}]}}));
        assert!(q(&e, "speed==60"));
        assert!(q(&e, "speed>50"));
        assert!(!q(&e, "speed==61"));
        assert!(q(&e, "marks==2020-01-01T00:00:00Z"));
        assert!(!q(&e, "marks==2019-01-01T00:00:00Z"));

        // The datatype names the value space; what 4.9 compares is the Value
        // itself, so a number written in its lexical form stays a string and
        // a Number Query Term value is a different datatype (p.92).
        let lexical = expand(json!({"id": "urn:ngsi-ld:Vehicle:5", "type": "Vehicle",
            "speed": {"type": "Property",
                "value": {"@type": "http://www.w3.org/2001/XMLSchema#double",
                          "@value": "3.5"}}}));
        assert!(!q(&lexical, "speed>3"));
        assert!(q(&lexical, "speed==\"3.5\""));
    }

    /// A JsonProperty holds arbitrary JSON — the core `@context` types it
    /// `@json`, so nothing inside it is interpreted as JSON-LD. An `@value`
    /// member there is data, and the target value stays the whole JSON
    /// (4.9: "the target value is defined as the JSON value").
    #[test]
    fn the_json_of_a_json_property_is_not_read_as_a_typed_value() {
        let e = expand(json!({"id": "urn:ngsi-ld:Vehicle:4", "type": "Vehicle",
            "ticket": {"type": "JsonProperty", "json": {"@value": 5}}}));
        assert!(!q(&e, "ticket==5"));
        assert!(q(&e, "ticket[@value]==5"));
    }
}

// regex compiles run for hours under Miri; the fuzz job covers them
#[cfg(all(test, not(miri)))]
mod bounds_and_patterns {
    use super::*;
    use crate::parse_q;
    use serde_json::json;
    use std::cell::Cell;

    const DC: &str = "https://uri.etsi.org/ngsi-ld/default-context/";

    fn ctx() -> std::sync::Arc<Context> {
        crate::test_core()
    }

    fn with_value(attr: &str, v: Value) -> Value {
        json!({
            "id": "urn:ngsi-ld:Vehicle:9",
            "type": [format!("{DC}Vehicle")],
            format!("{DC}{attr}"): [{"type": "Property", "value": v}],
        })
    }

    /// 4.9 patternOp/notPatternOp: the pattern is compiled once per Query
    /// Term now, so pin the outcomes it has to keep — including the invalid
    /// pattern, which has no L(R) and therefore matches nothing.
    #[test]
    fn pattern_operators_keep_their_outcomes() {
        let ctx = ctx();
        for (q, target, want) in [
            (r#"brandName~="^Merc""#, json!("Mercedes"), true),
            (r#"brandName~="^Merc""#, json!("Volvo"), false),
            // one matching element is enough for ~=, none may match for !~=
            (r#"brandName~="^Merc""#, json!(["Volvo", "Mercedes"]), true),
            (r#"brandName!~="^Merc""#, json!(["Volvo", "Skoda"]), true),
            // non-string target: 4.9 p.92 "considered as not matching"
            (r#"brandName~="^Merc""#, json!(7), false),
            (r#"brandName!~="^Merc""#, json!(7), false),
            // an invalid pattern compiles to no language at all
            (r#"brandName~="[""#, json!("Mercedes"), false),
            (r#"brandName!~="[""#, json!("Mercedes"), false),
            // …and an empty array has no element inside that (empty) language
            (r#"brandName!~="[""#, json!([]), true),
            (r#"brandName~="[""#, json!([]), false),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(
                eval_q(
                    &ast,
                    &with_value("brandName", target.clone()),
                    &ctx,
                    &|_| None
                ),
                want,
                "q={q} target={target}"
            );
        }
    }

    /// 4.9 patternOp: the Query Term's pattern is compiled through the
    /// process-wide cache, so re-evaluating the same term over the next
    /// candidate entity (or the next event, for a subscription) reuses the
    /// compiled program instead of rebuilding it.
    #[test]
    fn pattern_term_compiles_through_the_shared_cache() {
        let _serial = crate::regex::serial_lock();
        let ctx = ctx();
        let pat = "^Merc[a-z]+-qterm$";
        assert!(
            crate::regex::cached(pat).is_none(),
            "the probe pattern must start uncompiled"
        );
        let q = format!(r#"brandName~="{pat}""#);
        let ast = parse_q(&q).expect(&q);
        let hit = with_value("brandName", json!("Mercedes-qterm"));
        assert!(eval_q(&ast, &hit, &ctx, &|_| None));
        let held = crate::regex::cached(pat).expect("the term's pattern is retained");
        // the next candidate reuses it: a recompile would replace the entry
        let miss = with_value("brandName", json!("Volvo"));
        assert!(!eval_q(&ast, &miss, &ctx, &|_| None));
        assert!(
            crate::regex::cached(pat).is_some_and(|now| std::sync::Arc::ptr_eq(&held, &now)),
            "the second candidate must not rebuild the program"
        );
        // an invalid pattern still has no L(R) (p.92) and is still not held
        let bad = parse_q(r#"brandName~="[qterm""#).expect("parses");
        assert!(!eval_q(
            &bad,
            &with_value("brandName", json!("[qterm")),
            &ctx,
            &|_| None
        ));
        assert!(
            crate::regex::cached("[qterm").is_none(),
            "an uncompilable pattern is never retained"
        );
    }

    /// A hostile `~=` pattern costs compile time, not match time (the regex
    /// engine is linear in the input). The crate's compiled-size limit turns
    /// an exploding pattern into a compile error, which 4.9 p.92 treats as
    /// not matching — so the term is rejected instead of consuming memory.
    #[test]
    fn hostile_pattern_cannot_blow_the_compile_budget() {
        let ctx = ctx();
        let e = with_value("brandName", json!("Mercedes"));
        let bombs = [
            "((((a{1000}){1000}){1000}){1000})".to_owned(),
            format!("(?:{})", "a{255}".repeat(64)),
            format!("{}a", "(".repeat(200)) + &")".repeat(200),
        ];
        let started = std::time::Instant::now();
        for p in bombs {
            let q = format!(r#"brandName~="{p}""#);
            // an unparseable q is an equally acceptable outcome — what must
            // not happen is an accepted term that compiles the bomb
            let none = |_: &str| None::<Value>;
            assert!(
                !parse_q(&q).is_ok_and(|ast| eval_q(&ast, &e, &ctx, &none)),
                "matched: {q}"
            );
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "pattern compilation is not bounded"
        );
    }

    /// 4.9 LinkedEntityRelation: every hop consumes one `attr{…}` level, and
    /// the parser caps those at 8 — so a Relationship cycle is walked a
    /// bounded number of times and the resolver always terminates.
    #[test]
    fn linked_walk_terminates_on_a_cycle_within_the_hop_cap() {
        let ctx = ctx();
        // urn:A points at itself twice: the walk can only end by running out
        // of hops, never by running out of entities
        let a = json!({
            "id": "urn:A",
            "type": [format!("{DC}Node")],
            format!("{DC}r"): [
                {"type": "Relationship", "object": "urn:A"},
                {"type": "Relationship", "object": "urn:A", "datasetId": "urn:d:2"},
            ],
            format!("{DC}v"): [{"type": "Property", "value": 1}],
        });
        let calls = Cell::new(0usize);
        let lookup = |id: &str| {
            calls.set(calls.get() + 1);
            (id == "urn:A").then(|| a.clone())
        };
        let q = format!("{}v{}==1", "r{".repeat(8), "}".repeat(8));
        let ast = parse_q(&q).expect(&q);
        assert_eq!(ast.max_link_depth(), 8);
        assert!(eval_q(&ast, &a, &ctx, &lookup), "the cycle resolves");
        // 2 objects per hop over 8 hops: 2 + 4 + … + 2^8 — exponential in
        // the fan-out, which is why the work budget, not the hop cap, is
        // what bounds this walk.
        assert_eq!(calls.get(), 510, "resolver lookups per query term");
        assert!(calls.get() <= MAX_Q_LINK_LOOKUPS);

        // one hop deeper is refused before any entity is touched
        let deep = format!("{}v{}==1", "r{".repeat(9), "}".repeat(9));
        assert!(
            matches!(
                parse_q(&deep),
                Err(antares_model::NgsiError::TooComplexQuery(_))
            ),
            "the 9th hop must be rejected"
        );
    }

    /// 4.9 linked-entity resolution is bounded by WORK, not only by hops:
    /// a wide Relationship fan-out costs F^hops entity lookups, so one q
    /// term may only buy `MAX_Q_LINK_LOOKUPS` of them.
    #[test]
    fn linked_walk_lookups_are_capped_by_the_work_budget() {
        let ctx = ctx();
        let fan: Vec<Value> = (0..40)
            .map(|i| {
                json!({"type": "Relationship", "object": "urn:A",
                       "datasetId": format!("urn:ngsi-ld:Dataset:{i}")})
            })
            .collect();
        let a = json!({
            "id": "urn:A",
            "type": [format!("{DC}Node")],
            format!("{DC}r"): fan,
            format!("{DC}v"): [{"type": "Property", "value": 1}],
        });
        let calls = Cell::new(0usize);
        let lookup = |id: &str| {
            calls.set(calls.get() + 1);
            (id == "urn:A").then(|| a.clone())
        };
        let ast = parse_q("r{r{r{v}}}==1").expect("q");
        assert!(
            eval_q(&ast, &a, &ctx, &lookup),
            "a target reachable inside the budget still matches"
        );
        assert!(
            calls.get() <= MAX_Q_LINK_LOOKUPS,
            "one q term bought {} entity lookups",
            calls.get()
        );
    }

    /// The evaluator is fed whatever the store and the notification path
    /// hold: shapes that are not entities, and paths that navigate into a
    /// scalar, must return "no match" rather than panic.
    #[test]
    fn non_entity_shapes_never_panic() {
        let ctx = ctx();
        let ast = parse_q("speed>10").expect("q");
        for doc in [json!(null), json!(7), json!("text"), json!([]), json!({})] {
            assert!(!eval_q(&ast, &doc, &ctx, &|_| None), "doc={doc}");
        }
        // a MemberExpression into a scalar value resolves to nothing
        let e = with_value("speed", json!(80));
        for q in ["speed[unit]==80", "speed.unit.deep==80", "speed[a.b]"] {
            let ast = parse_q(q).expect(q);
            assert!(!eval_q(&ast, &e, &ctx, &|_| None), "q={q}");
        }
        // an instance carrying no value-defining member is not a target
        let bare = json!({
            "id": "urn:ngsi-ld:Vehicle:9",
            "type": [format!("{DC}Vehicle")],
            format!("{DC}speed"): [{"type": "Property", "unitCode": "KMH"}],
        });
        let none = |_: &str| None::<Value>;
        assert!(!eval_q(&parse_q("speed").expect("q"), &bare, &ctx, &none));
    }

    /// 4.9 logical operators: `|` is OR, `;` is AND, `!` negates existence.
    #[test]
    fn or_and_negated_existence() {
        let ctx = ctx();
        let e = with_value("speed", json!(80));
        for (q, want) in [
            ("speed==80|speed==90", true),
            ("speed==70|speed==90", false),
            ("speed==80;!color", true),
            ("speed==80;color", false),
            ("(speed==70|speed==80);!color", true),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(eval_q(&ast, &e, &ctx, &|_| None), want, "q={q}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_q;
    use serde_json::json;

    fn entity() -> Value {
        json!({
            "id": "urn:ngsi-ld:Vehicle:1",
            "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
            "https://uri.etsi.org/ngsi-ld/default-context/speed": [
                {"type": "Property", "value": 85,
                 "https://uri.etsi.org/ngsi-ld/default-context/accuracy": [
                    {"type": "Property", "value": 0.9}]}
            ],
            "https://uri.etsi.org/ngsi-ld/default-context/brandName": [
                {"type": "Property", "value": "Mercedes"}
            ]
        })
    }

    #[test]
    fn comparisons_and_paths() {
        let ctx = crate::test_core();
        let e = entity();
        for (q, want) in [
            ("speed>80", true),
            ("speed<80", false),
            (r#"brandName=="Mercedes""#, true),
            ("speed.accuracy>0.5", true),
            ("speed>80;brandName!=\"BMW\"", true),
            ("speed", true),
            ("!color", true),
            ("color", false),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(eval_q(&ast, &e, &ctx, &|_| None), want, "q={q}");
        }
    }

    /// 4.9 p.92: "When comparing dates or times, the order relation
    /// considered shall be a temporal one." 4.6.3 leaves the seconds
    /// fraction optional, so one instant has several spellings — and on a
    /// byte comparison `.` (0x2E) sorts before `Z` (0x5A), which puts
    /// `…:00.500Z` BEFORE `…:00Z` and drops an entity the query selects.
    /// EXAMPLE 8 of the clause is exactly this shape
    /// (`?q=temperature.observedAt>=2017-12-24T12:00:00Z`).
    #[test]
    fn dates_and_times_order_temporally_across_fraction_spellings() {
        let ctx = crate::test_core();
        let at = |v: &str| {
            json!({
                "id": "urn:ngsi-ld:Vehicle:3",
                "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
                "https://uri.etsi.org/ngsi-ld/default-context/seen": [
                    {"type": "Property", "value": v}
                ]
            })
        };
        for (value, q, want) in [
            // half a second after the bound: greater, however it is spelled
            (
                "2020-01-01T00:00:00.500Z",
                "seen>2020-01-01T00:00:00Z",
                true,
            ),
            (
                "2020-01-01T00:00:00.500Z",
                "seen<2020-01-01T00:00:00Z",
                false,
            ),
            (
                "2020-01-01T00:00:00Z",
                "seen<2020-01-01T00:00:00.500Z",
                true,
            ),
            (
                "2020-01-01T00:00:00Z",
                "seen>2020-01-01T00:00:00.500Z",
                false,
            ),
            // the same instant, two spellings: neither strictly ordered,
            // both inclusive bounds hold
            (
                "2020-01-01T00:00:00.000Z",
                "seen>2020-01-01T00:00:00Z",
                false,
            ),
            (
                "2020-01-01T00:00:00.000Z",
                "seen>=2020-01-01T00:00:00Z",
                true,
            ),
            (
                "2020-01-01T00:00:00.000Z",
                "seen<=2020-01-01T00:00:00Z",
                true,
            ),
            // 4.6.3 also admits a comma as the fraction separator
            (
                "2020-01-01T00:00:00,500Z",
                "seen>2020-01-01T00:00:00Z",
                true,
            ),
            // Time carries the same optional fraction
            ("00:00:00.500Z", "seen>00:00:00Z", true),
            ("00:00:00Z", "seen>00:00:00.500Z", false),
            // a Date has no fraction and already orders lexicographically
            ("2020-01-02", "seen>2020-01-01", true),
            ("2020-01-01", "seen>2020-01-02", false),
            // an ordinary string is still ordered as a string
            (r#"banana"#, r#"seen>"apple""#, true),
            (r#"apple"#, r#"seen>"banana""#, false),
            // a Range over instants is an interval on the same axis
            (
                "2020-01-01T00:00:00.500Z",
                "seen==2020-01-01T00:00:00Z..2020-01-01T00:00:01Z",
                true,
            ),
            (
                "2020-01-01T00:00:01.500Z",
                "seen==2020-01-01T00:00:00Z..2020-01-01T00:00:01Z",
                false,
            ),
            (
                "2020-01-01T00:00:00.500Z",
                "seen!=2020-01-01T00:00:00Z..2020-01-01T00:00:01Z",
                false,
            ),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(
                eval_q(&ast, &at(value), &ctx, &|_| None),
                want,
                "value {value:?} against q={q}"
            );
        }
    }

    #[test]
    fn unequal_matches_on_datatype_mismatch() {
        // 4.9 Unequal, p.92: "If the data type of the target value and the data
        // type of the Query Term value are different, then they shall be
        // considered unequal" — so `!=` MATCHES. Equal carries the mirror rule
        // ("considered as not matching"); the asymmetry is deliberate.
        let ctx = crate::test_core();
        let e = json!({
            "id": "urn:ngsi-ld:Vehicle:2",
            "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
            // a STRING where the query asks about a number, and vice versa
            "https://uri.etsi.org/ngsi-ld/default-context/speed": [
                {"type": "Property", "value": "fast"}
            ],
            "https://uri.etsi.org/ngsi-ld/default-context/brandName": [
                {"type": "Property", "value": 7}
            ]
        });
        for (q, want) in [
            ("speed!=10", true),                // string vs number ⇒ unequal
            ("speed==10", false),               // …but not equal
            (r#"brandName!="Mercedes""#, true), // number vs string ⇒ unequal
            (r#"brandName=="Mercedes""#, false),
            ("speed>10", false), // ordering on a mismatch does NOT match
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(eval_q(&ast, &e, &ctx, &|_| None), want, "q={q}");
        }
    }

    #[test]
    fn unequal_over_an_array_requires_every_element_to_differ() {
        // 4.9 Unequal, p.91: "The target value does not include any of the list
        // values, if the target value is an array (e.g. matches
        // ["blue","black","green"], but not ["blue","red","green"])."
        let ctx = crate::test_core();
        let mk = |vals: Value| {
            json!({
                "id": "urn:ngsi-ld:Vehicle:3",
                "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
                "https://uri.etsi.org/ngsi-ld/default-context/color": [
                    {"type": "Property", "value": vals}
                ]
            })
        };
        let none = |_: &str| None::<Value>;
        let ast = parse_q(r#"color!="red""#).expect("q");
        assert!(
            eval_q(&ast, &mk(json!(["blue", "black", "green"])), &ctx, &none),
            "no element equals red ⇒ matches"
        );
        assert!(
            !eval_q(&ast, &mk(json!(["blue", "red", "green"])), &ctx, &|_| None),
            "red is included ⇒ must NOT match (was matching on the 'blue' element)"
        );
    }

    /// 4.9 ValueList — Equal p.90 and Unequal p.91, including the spec's own
    /// array examples verbatim.
    #[test]
    fn value_list_semantics() {
        let ctx = crate::test_core();
        let mk = |v: Value| {
            json!({
                "id": "urn:ngsi-ld:Vehicle:4",
                "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
                "https://uri.etsi.org/ngsi-ld/default-context/color": [
                    {"type": "Property", "value": v}
                ]
            })
        };
        for (q, target, want) in [
            // Eq p.90: identical to ANY list value (e.g. matches "red")
            (r#"color=="black","red""#, json!("red"), true),
            (r#"color=="black","red""#, json!("blue"), false),
            // Eq p.90: array includes ANY of the query values
            (r#"color=="black","red""#, json!(["red", "blue"]), true),
            (r#"color=="black","red""#, json!(["blue", "green"]), false),
            // Ne p.91: identical to NO list value (e.g. matches "blue")
            (r#"color!="black","red""#, json!("blue"), true),
            (r#"color!="black","red""#, json!("red"), false),
            // Ne p.91 verbatim: matches ["blue","yellow","green"],
            // but not ["blue","red","green"]
            (
                r#"color!="black","red""#,
                json!(["blue", "yellow", "green"]),
                true,
            ),
            (
                r#"color!="black","red""#,
                json!(["blue", "red", "green"]),
                false,
            ),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(
                eval_q(&ast, &mk(target.clone()), &ctx, &|_| None),
                want,
                "q={q} target={target}"
            );
        }
    }

    /// 4.9 Range — Equal p.90 ("both included") and Unequal p.91.
    #[test]
    fn range_semantics() {
        let ctx = crate::test_core();
        let mk = |v: Value| {
            json!({
                "id": "urn:ngsi-ld:Vehicle:5",
                "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
                "https://uri.etsi.org/ngsi-ld/default-context/temperature": [
                    {"type": "Property", "value": v}
                ]
            })
        };
        for (q, target, want) in [
            ("temperature==10..20", json!(15), true),
            ("temperature==10..20", json!(10), true), // min included
            ("temperature==10..20", json!(20), true), // max included
            ("temperature==10..20", json!(9), false),
            ("temperature!=10..20", json!(9), true), // p.91: "matches 9"
            ("temperature!=10..20", json!(15), false),
            // type mismatch: p.92 "considered unequal" ⇒ != matches, == not
            ("temperature==10..20", json!("hot"), false),
            ("temperature!=10..20", json!("hot"), true),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(
                eval_q(&ast, &mk(target.clone()), &ctx, &|_| None),
                want,
                "q={q} target={target}"
            );
        }
        // DateTime range endpoints (Str..Str, temporal == lexicographic in Z
        // form). `eventTime` and not `observedAt`: the latter is a CORE term
        // and would expand to the core IRI, not the default context.
        let ast = parse_q("eventTime==2021-01-01T00:00:00Z..2021-06-01T00:00:00Z").expect("q");
        let e = json!({
            "id": "urn:ngsi-ld:Vehicle:6",
            "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
            "https://uri.etsi.org/ngsi-ld/default-context/eventTime": [
                {"type": "Property", "value": "2021-03-15T12:00:00Z"}
            ]
        });
        assert!(eval_q(&ast, &e, &ctx, &|_| None));
    }

    /// 4.9 notPatternOp p.92: NOT in L(R); non-string targets are "not
    /// matching" — deliberately NOT the `!=` type-mismatch rule.
    #[test]
    fn not_pattern_semantics() {
        let ctx = crate::test_core();
        let mk = |v: Value| {
            json!({
                "id": "urn:ngsi-ld:Vehicle:7",
                "type": ["https://uri.etsi.org/ngsi-ld/default-context/Vehicle"],
                "https://uri.etsi.org/ngsi-ld/default-context/brandName": [
                    {"type": "Property", "value": v}
                ]
            })
        };
        for (q, target, want) in [
            (r#"brandName!~="^Merc""#, json!("Volvo"), true),
            (r#"brandName!~="^Merc""#, json!("Mercedes"), false),
            // non-string target ⇒ not matching (p.92), unlike !=
            (r#"brandName!~="^Merc""#, json!(7), false),
            // an array is outside L(R) only if NO element is in it
            (r#"brandName!~="^Merc""#, json!(["Volvo", "Skoda"]), true),
            (
                r#"brandName!~="^Merc""#,
                json!(["Volvo", "Mercedes"]),
                false,
            ),
        ] {
            let ast = parse_q(q).expect(q);
            assert_eq!(
                eval_q(&ast, &mk(target.clone()), &ctx, &|_| None),
                want,
                "q={q} target={target}"
            );
        }
    }
}

/// What the evaluator treats as an instant rather than as a string.
#[cfg(test)]
mod temporal_keys {
    use super::*;

    /// 4.9 p.92: a Range or an ordering over dates or times is an interval
    /// on the temporal axis, and everything else is a string comparison.
    /// Nineteen characters and a trailing `Z` are not a DateTime.
    #[test]
    fn only_a_real_instant_gets_a_temporal_key() {
        for s in [
            "2020-01-01T00:00:00Z",
            "2020-01-01T00:00:00.5Z",
            "2020-01-01T00:00:00,5Z",
            "12:00:00Z",
            "12:00:00.250Z",
        ] {
            assert!(temporal_key(s).is_some(), "{s} is an instant");
        }
        for s in [
            "aaaaaaaaaaaaaaaaaaaZ",         // nineteen characters and a Z
            "2020-01-01T00:00:00",          // no Z
            "2020-13-01T00:00:00Z",         // no such month
            "2020-01-01 00:00:00Z",         // no T
            "99999999Z",                    // eight characters, no colons
            "2020-01-01Z",                  // a Date is neither
            "2020-01-01T00:00:00.1234567Z", // fraction past six digits
            "",
        ] {
            assert!(temporal_key(s).is_none(), "{s:?} is not an instant");
        }
        // the key is the padded form, so string order is temporal order
        assert_eq!(
            temporal_key("2020-01-01T00:00:00,5Z"),
            temporal_key("2020-01-01T00:00:00.500000Z")
        );
        assert!(temporal_key("2020-01-01T00:00:00Z") < temporal_key("2020-01-01T00:00:00.5Z"));
    }

    /// 4.9 expandValues: only the named top-level attributes' values are
    /// expanded, inside And/Or and lists; others and non-strings stay.
    #[test]
    fn expand_values_rewrites_only_the_named_attributes() {
        let ctx = crate::test_core();
        let male = "https://uri.etsi.org/ngsi-ld/default-context/Male";
        let q = crate::parse_q(
            "gender==\"Male\";(kind==\"Male\"|gender==\"Male\",\"Female\");gender==1",
        )
        .expect("parse");
        assert_eq!(apply_expand_values(q.clone(), None, &ctx), q);
        let want = crate::parse_q(&format!(
            "gender==\"{male}\";(kind==\"Male\"|gender==\"{male}\",\"{female}\");gender==1",
            female = male.replace("Male", "Female")
        ))
        .expect("parse");
        assert_eq!(apply_expand_values(q, Some("gender, other"), &ctx), want);
    }

    /// 4.9: a name in jsonKeys is never expanded; nothing left is None.
    #[test]
    fn expansion_list_drops_json_keys() {
        assert_eq!(expansion_list(None, Some("a")), None);
        assert_eq!(expansion_list(Some("a,b"), None).as_deref(), Some("a,b"));
        assert_eq!(
            expansion_list(Some("a, b"), Some("b")).as_deref(),
            Some("a")
        );
        assert_eq!(expansion_list(Some("a"), Some(" a ")), None);
    }
}

/// The edges no clause example walks (the `ngsild` coverage gate): a linked-entity term
/// whose Relationship is missing or carries an `objectList`, a legacy dotted path that reaches
/// nothing or a bracket under it, a LanguageProperty asked in a language it lacks or holding
/// arrays, and the operator arms the parser never builds, which answer false.
#[cfg(test)]
mod edges {
    use super::*;
    use crate::parse_q;
    use serde_json::json;

    fn expand(doc: Value) -> Value {
        antares_jsonld::expand_entity(
            doc.as_object().expect("obj"),
            &crate::test_core(),
            antares_jsonld::ExpandOpts::default(),
        )
        .expect("expand")
    }

    fn q(doc: &Value, text: &str, lookup: EntityLookup) -> bool {
        eval_q(
            &parse_q(text).expect(text),
            doc,
            &crate::test_core(),
            lookup,
        )
    }

    #[test]
    fn linked_terms_read_an_object_list_and_skip_what_is_not_a_link() {
        let device = expand(json!({"id": "urn:ngsi-ld:Device:1", "type": "Device",
            "humidity": {"type": "Property", "value": 40}}));
        let lookup = |id: &str| (id == "urn:ngsi-ld:Device:1").then(|| device.clone());
        let listed = expand(json!({"id": "urn:ngsi-ld:WS:1", "type": "WeatherStation",
            "sensor": {"type": "ListRelationship", "objectList": [{"object": "urn:ngsi-ld:Device:1"}]}}));
        assert!(q(&listed, "sensor{humidity}==40", &lookup), "objectList");
        let mut odd = listed.clone();
        let sensor = odd
            .as_object_mut()
            .expect("obj")
            .values_mut()
            .find(|v| v.is_array())
            .expect("sensor");
        sensor[0] = json!({"object": 7});
        assert!(
            !q(&odd, "sensor{humidity}==40", &lookup),
            "an object that is no URI"
        );
        let none = expand(json!({"id": "urn:ngsi-ld:WS:2", "type": "WeatherStation"}));
        assert!(
            !q(&none, "sensor{humidity}==40", &lookup),
            "no Relationship at all"
        );
    }

    #[test]
    fn dotted_paths_language_maps_and_compound_arrays() {
        let doc = expand(json!({"id": "urn:ngsi-ld:B:1", "type": "Building",
            "address": {"type": "Property", "value": {"street": {"name": "Main"}}},
            "name": {"type": "LanguageProperty", "languageMap": {"en": ["Hall", "Room"], "fi": "Sali"}},
            "rooms": {"type": "Property", "value": [{"n": [1, 2]}, {"n": 3}]}}));
        let none = |_: &str| None;
        assert!(q(&doc, "address.street[name]==\"Main\"", &none));
        assert!(!q(&doc, "address.nothing==\"Main\"", &none));
        assert!(q(&doc, "name[*]==\"Room\"", &none));
        assert!(
            !q(&doc, "name[sv]==\"Sali\"", &none),
            "a language the map lacks"
        );
        assert!(q(&doc, "rooms[n]==2", &none));
    }

    #[test]
    fn shapes_no_entity_expansion_produces_reach_nothing() {
        let ctx = crate::test_core();
        let mut out = Vec::new();
        let en = ["en".to_owned()];
        terminal(
            &json!({"languageMap": "not a map"}),
            Some(&en),
            BracketReads::Any,
            &ctx,
            &mut out,
        );
        terminal(
            &json!({"languageMap": {"en": "a"}}),
            Some(&["en".to_owned(), "x".to_owned()]),
            BracketReads::Any,
            &ctx,
            &mut out,
        );
        collect(
            &json!({"neither": 1}),
            &["street".to_owned()],
            None,
            BracketReads::Any,
            &ctx,
            &mut out,
        );
        collect(
            &json!({"value": {"street": 1}}),
            &["street".to_owned()],
            Some(&en),
            BracketReads::Any,
            &ctx,
            &mut out,
        );
        assert!(out.is_empty(), "{out:?}");
        let bare = QPath {
            links: vec![],
            path: vec![],
            bracket: None,
            bracket_reads: BracketReads::Any,
        };
        assert!(resolve_targets(&json!({}), &bare, &ctx).is_empty());
        assert_eq!(
            temporal_key("12:00:00.1234567Z"),
            None,
            "seven fraction digits"
        );
        assert_eq!(
            temporal_key("12:00:00.12a4Z"),
            None,
            "a fraction of no digits"
        );
        // bounds of two shapes are no interval on the temporal axis: string order decides
        let (dt, time) = (
            QValue::Str("2018-12-04T12:00:00Z".into()),
            QValue::Str("12:00:00Z".into()),
        );
        assert!(!in_range(&json!("2018-12-05T00:00:00Z"), &dt, &time));
        assert!(
            !in_range(&json!("11:00:00Z"), &time, &dt),
            "\"11:…\" sorts before \"12:…\""
        );
        let later = QValue::Str("2019-01-01T00:00:00Z".into());
        assert!(
            !in_range(&json!("11:00:00Z"), &dt, &later),
            "a Time against two DateTimes"
        );
        assert!(
            !in_range(&json!("2017-01-01T00:00:00Z"), &dt, &later),
            "before the lower bound"
        );
    }

    #[test]
    fn the_arms_the_grammar_never_reaches_answer_false() {
        let list = QValue::List(vec![QValue::Num(1.0)]);
        let range = QValue::Range(Box::new(QValue::Num(0.0)), Box::new(QValue::Num(2.0)));
        assert!(!compare(&json!(1), CmpOp::Gt, &list, None));
        assert!(!compare(&json!(1), CmpOp::Gt, &range, None));
        assert!(!compare(&json!(true), CmpOp::Gt, &QValue::Bool(true), None));
        assert!(same_datatype(&json!(1), &list));
        assert!(!in_range(
            &json!(true),
            &QValue::Bool(false),
            &QValue::Bool(true)
        ));
        assert!(!num_cmp(1.0, CmpOp::Pattern, 1.0));
        assert!(expand_vocab(&json!(5), &crate::test_core()) == json!(5));
        // a Time and a DateTime are not two points on one axis: ordered as strings
        assert!(compare(
            &json!("12:00:00Z"),
            CmpOp::Lt,
            &QValue::Str("2018-12-04T12:00:00Z".into()),
            None
        ));
    }
}
