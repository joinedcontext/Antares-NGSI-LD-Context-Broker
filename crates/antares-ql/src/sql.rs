// SPDX-License-Identifier: EUPL-1.2
//! NGSI-LD `q=` (CIM 009 clause 4.9) compiled to SQL jsonpath.
//!
//! Strategy is Scorpio's, proven against the ETSI suite: the predicate
//! becomes `entity @? $n::jsonpath` over the stored expanded document (the
//! operator spelling of `jsonb_path_exists`; no jsonb operator is leakproof,
//! so under RLS it filters rows an index on the type, id or location found,
//! and migration 0019 dropped the GIN that only a role bypassing RLS could
//! use). One rule is absolute here — **the
//! jsonpath travels as a bind, never
//! as SQL text**. Nothing a client typed is ever concatenated into a
//! statement; the compiler emits `$n` placeholders and hands the paths back
//! as a separate list.
//!
//! The compiler is deliberately partial. It returns `None` for any shape it
//! cannot reproduce EXACTLY as `eval::eval_q` would evaluate it, and the
//! caller then falls back to fetching the rows the other predicates select
//! and filtering them in memory. A wrong row is a compliance bug; a slow
//! query is a benchmark item.
//!
//! Stored document shape (what the paths address): attribute keys are
//! expanded IRIs, each holding an ARRAY of instances, each instance carrying
//! its comparable value under one of `value`/`object`/`languageMap`/`vocab`/
//! `json`/`valueList`/`objectList`.
//!
//! The AST holds TERMS, not IRIs — `eval` expands them against the request
//! `@context` at evaluation time. The compiler therefore takes the same
//! expander as a closure rather than depending on `antares-jsonld`: one
//! function, no crate edge, and the two paths cannot disagree about what a
//! term means because they are handed the same one.

use crate::{CmpOp, QNode, QValue};

/// The comparable-value members, in `eval::comparable_value` order: the
/// one list antares-jsonld keeps. That function returns the FIRST present
/// member; we OR over all of them, which is identical for valid NGSI-LD (an
/// attribute instance carries exactly one) and only diverges for a document
/// that is already invalid.
const VALUE_KEYS: &[(&str, &[&str])] = antares_jsonld::VALUE_MEMBERS;

/// The members whose value a client may write as a JSON-LD typed value
/// (annex C.6) — `eval::push_target` unwraps exactly these. A JsonProperty
/// is deliberately absent: the core `@context` types its `json` member
/// `@json`, so an `@value` inside it is data.
const TYPED_KEYS: &[&str] = &["value", "valueList"];

/// The jsonpath arms one comparable-value OR expands to: every member, plus
/// the typed-value step of the members that can carry one.
const ARMS: usize = VALUE_KEYS.len() + TYPED_KEYS.len();

/// A compiled SQL fragment: a boolean expression carrying `$n` placeholders
/// numbered from the `first_bind` its compiler was given, plus the texts
/// those placeholders bind to, in order. What a bind MEANS belongs to the
/// compiler that produced it -- a jsonpath for `q=`, a regex for `scopeQ`, a
/// timeproperty name and a boundary for a temporal range -- but the shape
/// and the numbering contract are one, which is what lets a caller
/// concatenate fragments from different compilers into a single statement.
pub struct CompiledSql {
    /// The boolean SQL expression, with `$n` placeholders.
    pub sql: String,
    /// The texts the placeholders bind to, in order.
    pub binds: Vec<String>,
}

/// Compile `node` into a SQL predicate over column `col` (a `jsonb`). `col`
/// is SQL text, so it is `'static`: a column the caller names in its own
/// code, never a string a request carried.
/// `first_bind` is the 1-based number of the next free placeholder.
/// `None` = this expression is outside the exact subset; filter in memory.
pub fn compile_q(
    node: &QNode,
    col: &'static str,
    first_bind: usize,
    expand: &dyn Fn(&str) -> String,
) -> Option<CompiledSql> {
    let mut binds = Vec::new();
    let sql = emit(node, col, first_bind, expand, &mut binds)?;
    Some(CompiledSql { sql, binds })
}

/// One 4.9 leaf over a SINGLE stored attribute instance (a temporal
/// `attr_instances.data` object): identical member/operator semantics to the
/// entity-doc path, but the jsonpath is rooted at the instance (`$."value"`)
/// instead of navigating `$."IRI"[*]`. Same exact-or-refuse contract —
/// `cmp = None` is the existence form.
pub fn compile_instance_leaf(
    cmp: Option<(CmpOp, &QValue)>,
    col: &'static str,
    first: usize,
) -> Option<CompiledSql> {
    let mut binds = Vec::new();
    let sql = value_or("$", cmp, col, first, &mut binds)?;
    Some(CompiledSql { sql, binds })
}

fn emit(
    node: &QNode,
    col: &'static str,
    first: usize,
    expand: &dyn Fn(&str) -> String,
    binds: &mut Vec<String>,
) -> Option<String> {
    match node {
        QNode::And(items) => join(items, " AND ", col, first, expand, binds),
        QNode::Or(items) => join(items, " OR ", col, first, expand, binds),
        QNode::Exists { path, negated } => {
            // 4.9 linked-entity hops and trailing brackets are outside the
            // exact SQL subset — fall back to in-memory eval_q.
            if !path.links.is_empty() || path.bracket.is_some() {
                return None;
            }
            let p = path_expr(&path.path, expand)?;
            let sql = value_or(&p, None, col, first, binds)?;
            Some(if *negated {
                format!("NOT ({sql})")
            } else {
                sql
            })
        }
        QNode::Cmp { path, op, value } => {
            if !path.links.is_empty() || path.bracket.is_some() {
                return None;
            }
            let p = path_expr(&path.path, expand)?;
            value_or(&p, Some((*op, value)), col, first, binds)
        }
    }
}

/// `first` is the ORIGINAL placeholder offset throughout; the running count
/// is `binds.len()` alone. Adding the offset again per level is how you get
/// two predicates pointing at the same `$n`.
fn join(
    items: &[QNode],
    sep: &str,
    col: &'static str,
    first: usize,
    expand: &dyn Fn(&str) -> String,
    binds: &mut Vec<String>,
) -> Option<String> {
    if items.is_empty() {
        return None; // `()` is not a predicate; the parser cannot build one,
                     // but this entry point is public
    }
    let mut parts = Vec::with_capacity(items.len());
    for it in items {
        parts.push(emit(it, col, first, expand, binds)?);
    }
    Some(format!("({})", parts.join(sep)))
}

/// One `jsonb_path_exists` per comparable-value member, OR'd — the SQL
/// spelling of "whichever member this instance carries".
fn value_or(
    prefix: &str,
    cmp: Option<(CmpOp, &QValue)>,
    col: &'static str,
    first: usize,
    binds: &mut Vec<String>,
) -> Option<String> {
    let filter = match cmp {
        Some((op, v)) => Some(cmp_filter(op, v)?),
        None => None,
    };
    // `eval::kind_allows`: a Relationship's object only answers == and !=
    let objects = !matches!(cmp, Some((CmpOp::Pattern, _)));
    Some(value_or_filter(
        prefix,
        filter.as_deref(),
        col,
        first,
        binds,
        objects,
    ))
}

/// The member-OR with a PRE-BUILT jsonpath filter — shared with the
/// qprefilter's extension leaves (`!=` as NOT-of-Eq). `objects = false`
/// leaves out `object`/`objectList`, the members `~=` never reads.
pub fn value_or_filter(
    prefix: &str,
    filter: Option<&str>,
    col: &'static str,
    first: usize,
    binds: &mut Vec<String>,
    objects: bool,
) -> String {
    let mut parts = Vec::with_capacity(ARMS);
    let steps = VALUE_KEYS
        .iter()
        .map(|(k, _)| k)
        .filter(|k| objects || !matches!(**k, "object" | "objectList"))
        // 4.9: a LanguageProperty's target value is a value of ANY of its
        // languageMap pairs (`eval::terminal`), so a compare reads the map's
        // values; existence keeps the member itself, as an empty map exists
        .map(|k| match (*k, filter) {
            ("languageMap", Some(_)) => ".\"languageMap\".*".to_owned(),
            _ => format!(".\"{k}\""),
        })
        // C.6: a value written as a JSON-LD typed value carries it under
        // `@value`, and `eval::untyped` compares that member — one more
        // step for the members that can hold one.
        .chain(TYPED_KEYS.iter().map(|k| format!(".\"{k}\".\"@value\"")));
    for step in steps {
        // lax mode (the default) auto-unwraps arrays at every step, which is
        // exactly `eval::compare`'s "any element of an array value matches".
        let jp = match filter {
            Some(f) => format!("{prefix}{step}{f}"),
            None => format!("{prefix}{step}"),
        };
        // the OPERATOR form of jsonb_path_exists: identical lax semantics
        parts.push(format!(
            "{col} @? ${}::jsonpath",
            first.saturating_add(binds.len())
        ));
        binds.push(jp);
    }
    format!("({})", parts.join(" OR "))
}

/// The equality jsonpath filter for `want` — the building block of the
/// qprefilter's NOT-of-Eq `!=` leaf. `None` for shapes Eq itself refuses
/// (string-endpoint ranges, exponent numbers …).
pub fn eq_filter(want: &QValue) -> Option<String> {
    cmp_filter(CmpOp::Eq, want)
}

/// The jsonpath filter for a `[lang]` leaf — same operator table as any
/// other member (ordering-on-string / patterns / `!=` refuse as usual).
pub fn lang_filter(op: CmpOp, want: &QValue) -> Option<String> {
    cmp_filter(op, want)
}

/// Dotted q path → jsonpath prefix addressing the instance objects.
/// Exact only while every segment is an attribute step (`attr.sub.subsub`);
/// `eval::collect` falls back to navigating INTO a value object when a
/// segment is not a sub-attribute, and that ambiguity is not reproducible in
/// one jsonpath — so those queries stay in-memory.
fn path_expr(path: &[String], expand: &dyn Fn(&str) -> String) -> Option<String> {
    // Only single-segment paths are unambiguous. For a longer one `eval::
    // collect` picks between a sub-attribute step and navigation INTO the
    // value object based on what the DOCUMENT happens to hold — a per-row
    // decision no single jsonpath reproduces. Refuse rather than guess.
    if path.len() != 1 {
        return None;
    }
    let key = expand(path.first()?);
    if key.contains('\0') {
        return None; // see `literal`
    }
    Some(format!("$.{}[*]", quoted(&key)))
}

fn cmp_filter(op: CmpOp, want: &QValue) -> Option<String> {
    // `eval::compare` reads a DateTime as an instant, whatever its fraction
    // of seconds; a jsonpath string compare reads its spelling
    if !matches!(op, CmpOp::Pattern | CmpOp::NotPattern) && names_an_instant(want) {
        return None;
    }
    // 4.9 ValueList / Range (CompEqualityValue). Only `==` compiles:
    // - Eq+List p.90 is "identical to ANY of the list values" — an OR of
    //   equality filters, existential like jsonpath's lax arrays. Exact.
    // - Eq+Range p.90 is a closed interval — exact for numbers; string
    //   endpoints would order through the database collation (see the
    //   ordering note below), so those stay in memory.
    // - Ne+List / Ne+Range inherit every `!=` caveat (type-mismatch matches,
    //   universal quantification over arrays) — declined with it.
    match want {
        QValue::List(vals) => {
            if op != CmpOp::Eq {
                return None;
            }
            let mut parts = Vec::with_capacity(vals.len());
            for v in vals {
                parts.push(format!("@ == {}", literal(v)?));
            }
            return Some(format!(" ? ({})", parts.join(" || ")));
        }
        QValue::Range(lo, hi) => {
            if op != CmpOp::Eq {
                return None;
            }
            let (QValue::Num(a), QValue::Num(b)) = (lo.as_ref(), hi.as_ref()) else {
                return None;
            };
            let (a, b) = (literal(&QValue::Num(*a))?, literal(&QValue::Num(*b))?);
            return Some(format!(" ? (@ >= {a} && @ <= {b})"));
        }
        _ => {}
    }
    // Ordering against a STRING is left to the evaluator: `eval::compare`
    // orders with Rust's byte-wise `str` comparison, while jsonpath orders
    // through the database collation. They agree on ASCII and can disagree
    // elsewhere, and disagreeing HERE drops a matching row (a compliance
    // bug), not merely a fast row (a benchmark item).
    if matches!(want, QValue::Str(_)) && matches!(op, CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le)
    {
        return None;
    }
    let lit = literal(want)?;
    Some(match op {
        CmpOp::Eq => format!(" ? (@ == {lit})"),
        // 4.9 p.92: "If the data type of the target value and the data type of
        // the Query Term value are different, then they shall be considered
        // unequal" — a type mismatch MATCHES `!=`. PostgreSQL jsonpath compares
        // across types as `unknown`, so `@ != lit` silently DROPS exactly those
        // rows, and 4.9 p.91 additionally requires every element of an array to
        // differ (jsonpath quantifies existentially). Neither is reproducible
        // here, so per this module's contract — decline rather than narrow
        // wrongly — `!=` is left to the in-memory evaluator.
        CmpOp::Ne => return None,
        CmpOp::Gt => format!(" ? (@ > {lit})"),
        CmpOp::Ge => format!(" ? (@ >= {lit})"),
        CmpOp::Lt => format!(" ? (@ < {lit})"),
        CmpOp::Le => format!(" ? (@ <= {lit})"),
        // ~= is a regex over strings. jsonpath's `like_regex` is Postgres'
        // ARE dialect, which reads the `pushable_pattern` subset exactly as
        // the `regex` crate does; anything else stays in memory.
        // !~= needs every array element to miss (p.92), which lax jsonpath
        // quantifies existentially, so it always stays in memory.
        CmpOp::Pattern => match want {
            QValue::Str(s) if pushable_pattern(s) => {
                format!(" ? (@ like_regex {})", jsonpath_string(s))
            }
            _ => return None,
        },
        CmpOp::NotPattern => return None,
    })
}

/// Whether `want` holds a DateTime or a Time, which `eval::eval_q` compares
/// by instant and no text comparison can stand in for.
pub fn names_an_instant(want: &QValue) -> bool {
    match want {
        QValue::Str(s) => crate::eval::temporal_key(s).is_some(),
        QValue::List(vals) => vals.iter().any(names_an_instant),
        _ => false,
    }
}

fn literal(v: &QValue) -> Option<String> {
    Some(match v {
        // a jsonpath value is NUL-terminated text in the database, so a NUL
        // has no representation inside a string literal: the path would fail
        // to parse instead of filtering. Refuse, like any other shape outside
        // the subset, and let the evaluator compare it.
        QValue::Str(s) if s.contains('\0') => return None,
        QValue::Str(s) => jsonpath_string(s),
        QValue::Bool(b) => b.to_string(),
        QValue::Num(n) => {
            if !n.is_finite() {
                return None;
            }
            // 4.9 numbers are parsed to f64, but jsonb holds exact `numeric`:
            // past 2^53 the f64 the query carries is no longer the integer the
            // client wrote, so the compiled predicate would refuse rows
            // `eval` (which compares f64 to f64 on BOTH sides) keeps. Leave
            // those to the evaluator rather than narrow wrongly.
            if n.abs() >= 9_007_199_254_740_992.0 {
                return None;
            }
            // shortest round-trip form; jsonpath numbers are JSON numbers
            let s = n.to_string();
            if s.contains(['e', 'E']) {
                return None; // exponent forms differ across parsers
            }
            s
        }
        // composite values never render as one literal — cmp_filter unfolds
        // them (Eq) or declines (everything else) before reaching here
        QValue::List(_) | QValue::Range(..) => return None,
    })
}

/// Longest `~=` pattern pushed to Postgres; a longer one stays in memory
/// under the evaluator's own program caps (`crate::regex`).
const MAX_PUSHED_PATTERN: usize = 128;

/// Whether `~=`'s pattern means the same to Postgres `like_regex` and to the
/// `regex` crate. Literals, `.`, `^`, `$`, `|`, groups, the
/// quantifiers `*` `+` `?` (lazy too) and positive bracket lists of
/// literals and ranges. Refused, so evaluated in memory: escapes (`\`:
/// class shorthands and back-references differ, and a back-reference is
/// what makes Postgres backtrack), `{m,n}` counts, `[^…]` (in like_regex it
/// never matches a newline, in Rust it does), POSIX `[:…:]` classes, inline
/// flags `(?…)`, a NUL, and every pattern Rust itself refuses.
/// `like_regex` without flags keeps `.` off newlines and `^`/`$` at the
/// ends of the string, which are the crate's defaults. A quantifier with no
/// atom to repeat is refused too: Postgres answers "quantifier operand
/// invalid" for one at the start, after `(`, `|`, `^` or `$`, or after
/// another quantifier (`a**`, `a+*`), where Rust reads it; only the `?`
/// that makes a quantifier lazy may follow one.
fn pushable_pattern(p: &str) -> bool {
    if p.is_empty() || p.len() > MAX_PUSHED_PATTERN || crate::regex::compile(p).is_err() {
        return false;
    }
    /// What the previous token leaves for a quantifier to apply to.
    enum Prev {
        /// nothing: the start, `(`, `|`, `^`, `$`
        NoOperand,
        /// an atom a quantifier may repeat
        Atom,
        /// a quantifier, which a `?` may still make lazy
        Quantifier,
        /// a lazy quantifier: nothing may follow it
        Lazy,
    }
    let mut prev = Prev::NoOperand;
    let mut chars = p.chars().peekable();
    while let Some(c) = chars.next() {
        prev = match (c, &prev) {
            ('*' | '+' | '?', Prev::NoOperand | Prev::Lazy) => return false,
            ('?', Prev::Quantifier) => Prev::Lazy,
            ('*' | '+', Prev::Quantifier) => return false,
            ('*' | '+' | '?', Prev::Atom) => Prev::Quantifier,
            ('(' | '|' | '^' | '$', _) => Prev::NoOperand,
            _ => Prev::Atom,
        };
        match c {
            '\\' | '{' | '}' | '\0' => return false,
            '(' if chars.peek() == Some(&'?') => return false,
            '[' => {
                // a positive list of literals and `a-z` ranges, closed
                if matches!(chars.peek(), Some('^' | ']' | '[')) {
                    return false;
                }
                loop {
                    match chars.next() {
                        Some(']') => break,
                        Some('[' | '\\' | '\0') | None => return false,
                        Some(_) => {}
                    }
                }
            }
            ']' => return false,
            _ => {}
        }
    }
    true
}

/// A jsonpath member name: always double-quoted, because attribute keys are
/// expanded IRIs full of `:` `/` `#` `.` that would otherwise be syntax.
pub fn quoted(s: &str) -> String {
    jsonpath_string(s)
}

fn jsonpath_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len().saturating_add(2));
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_q, QPath};

    /// the expander the API hands in, stubbed: term → default-context IRI
    fn ex(t: &str) -> String {
        format!("https://uri.etsi.org/ngsi-ld/default-context/{t}")
    }

    fn c(q: &str) -> Option<CompiledSql> {
        compile_q(&parse_q(q).expect("parse"), "entity", 2, &ex)
    }

    #[test]
    fn comparison_binds_the_jsonpath_and_never_splices_it() {
        let got = c("temperature>20").expect("compiles");
        // every placeholder is a bind; no client text in the SQL
        assert!(!got.sql.contains("temperature"), "sql: {}", got.sql);
        assert_eq!(got.binds.len(), ARMS);
        assert_eq!(
            got.binds[0],
            "$.\"https://uri.etsi.org/ngsi-ld/default-context/temperature\"[*].\"value\" ? (@ > 20)"
        );
        // C.6: the same term written as a JSON-LD typed value is an arm of
        // the same OR, so the pushdown keeps the rows `eval` keeps
        assert_eq!(
            got.binds[VALUE_KEYS.len()],
            "$.\"https://uri.etsi.org/ngsi-ld/default-context/temperature\"[*].\"value\".\"@value\" ? (@ > 20)"
        );
        assert!(
            got.sql.starts_with("(entity @? $2::jsonpath"),
            "sql: {}",
            got.sql
        );
    }

    #[test]
    fn placeholders_are_numbered_from_the_offset_and_stay_unique() {
        let got = c("a==1;b==2").expect("compiles");
        let n = ARMS;
        assert_eq!(got.binds.len(), 2 * n);
        for i in 0..2 * n {
            assert!(
                got.sql.contains(&format!("${}::jsonpath", i + 2)),
                "missing ${}",
                i + 2
            );
        }
        assert!(got.sql.contains(") AND ("));
    }

    /// jsonb holds `numeric`, the query holds an f64. Past 2^53 the two stop
    /// agreeing, and the pushdown would drop rows the evaluator keeps — so an
    /// integer that big compiles to nothing at all and the evaluator decides.
    #[test]
    fn an_integer_past_the_f64_grid_is_left_to_the_evaluator() {
        assert!(
            c("n==9007199254740993").is_none(),
            "a value the f64 cannot hold must not narrow the match set"
        );
        assert!(c("n>9007199254740993").is_none());
        assert!(c("n==-9007199254740993").is_none());
        // the boundary itself is exact, and everything under it still compiles
        assert!(c("n==9007199254740991").is_some());
        assert!(c("n==0").is_some());
        assert!(c("n>20.5").is_some());
    }

    #[test]
    fn or_and_negated_existence() {
        assert!(c("a==1|b==2").expect("or").sql.contains(") OR ("));
        let neg = c("!a").expect("negated exists");
        assert!(neg.sql.starts_with("NOT ("));
    }

    #[test]
    fn expanded_iri_keys_are_quoted_so_slashes_and_colons_are_not_syntax() {
        let got = c("t==5").expect("compiles");
        assert!(
            got.binds[0].starts_with("$.\"https://uri.etsi.org/ngsi-ld/default-context/t\"[*]"),
            "{}",
            got.binds[0]
        );
    }

    #[test]
    fn quoting_escapes_what_would_break_the_jsonpath() {
        assert_eq!(jsonpath_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(jsonpath_string("l\n"), "\"l\\n\"");
    }

    /// 4.9: a bare LanguageProperty name compares the values of its
    /// languageMap (as `eval::terminal` does), not the map object, which no
    /// scalar ever equals; existence still reads the member itself.
    #[test]
    fn a_language_map_compares_its_values() {
        let lm = |q: &str| {
            c(q).expect("compiles")
                .binds
                .into_iter()
                .find(|b| b.contains("languageMap"))
                .expect("languageMap arm")
        };
        assert_eq!(
            lm(r#"color=="red""#),
            "$.\"https://uri.etsi.org/ngsi-ld/default-context/color\"[*].\"languageMap\".* ? (@ == \"red\")"
        );
        assert_eq!(
            lm("color"),
            "$.\"https://uri.etsi.org/ngsi-ld/default-context/color\"[*].\"languageMap\""
        );
    }

    #[test]
    fn unsupported_shapes_refuse_instead_of_guessing() {
        // dotted path: sub-attribute vs value navigation is ambiguous
        assert!(c("address.city==\"Bonn\"").is_none());
        // ~= outside the subset both regex dialects read alike, and !~=
        assert!(c("name~=\"\\d\"").is_none());
        assert!(c("name!~=\"^ab\"").is_none());
        assert!(c("name~=\"^ab\"").is_some());
        // ordering on strings: Rust byte-wise vs database collation
        assert!(c("name>\"m\"").is_none());
        assert!(c("name<=\"m\"").is_none());
        // ... but equality on strings is collation-free, so it compiles
        assert!(c("name==\"m\"").is_some());
        assert!(c("n>=3").is_some(), "numeric ordering is unambiguous");
    }

    /// A refused member must refuse the WHOLE expression. Emitting only the
    /// members that compiled would turn `a AND b` into `a` (still a superset,
    /// but the caller would page on it) and `a OR b` into `a` — a predicate
    /// that is plausible and wrong.
    #[test]
    fn one_refused_member_refuses_the_whole_expression() {
        assert!(
            c(r#"a==1;b!~="x""#).is_none(),
            "AND must not drop a conjunct"
        );
        assert!(c(r#"a==1|b!~="x""#).is_none(), "OR must not drop a branch");
        assert!(c(r#"b!~="x"|a==1"#).is_none(), "…in either position");
        assert!(c(r#"(a==1|b!=2);c==3"#).is_none(), "…nor when nested");
        // and the members that DID compile leave no trace behind them
        assert!(c(r#"a==1;a==2;b!~="x""#).is_none());
        // an empty junction has no predicate either — `()` would be a syntax
        // error, and this entry point is public
        assert!(compile_q(&QNode::And(Vec::new()), "entity", 1, &ex).is_none());
        assert!(compile_q(&QNode::Or(Vec::new()), "entity", 1, &ex).is_none());
    }

    /// Everything a client typed — the term, the value, and any SQL syntax
    /// hidden in either — reaches the statement as `$n` and nothing else.
    #[test]
    fn client_text_never_reaches_the_statement() {
        let hostile = r#"'; DROP TABLE entities; --"#;
        let node = QNode::Cmp {
            path: QPath::dotted(vec![hostile.to_owned()]),
            op: CmpOp::Eq,
            value: QValue::Str(format!("{hostile}\\\"$1")),
        };
        let got = compile_q(&node, "entity", 1, &|t| t.to_owned()).expect("compiles");
        for needle in ["DROP", "TABLE", "--", "'", "entities"] {
            assert!(
                !got.sql.contains(needle),
                "{needle:?} leaked into the sql: {}",
                got.sql
            );
        }
        // the sql is placeholders and compiler constants only
        let skeleton: Vec<String> = (1..=ARMS)
            .map(|n| format!("entity @? ${n}::jsonpath"))
            .collect();
        assert_eq!(got.sql, format!("({})", skeleton.join(" OR ")));
        // …and the bind escapes what would otherwise end the jsonpath string
        assert!(got.binds[0].contains("\\\\\\\"$1"), "{}", got.binds[0]);
    }

    /// A NUL has no representation inside a jsonpath string literal, so the
    /// path would fail to parse in the database instead of filtering. Refuse
    /// it like any other shape outside the subset.
    #[test]
    fn a_nul_in_a_term_or_a_value_is_left_to_the_evaluator() {
        let leaf = |t: &str, v: &str| QNode::Cmp {
            path: QPath::dotted(vec![t.to_owned()]),
            op: CmpOp::Eq,
            value: QValue::Str(v.to_owned()),
        };
        let id = |t: &str| t.to_owned();
        assert!(compile_q(&leaf("a\0b", "x"), "entity", 1, &id).is_none());
        assert!(compile_q(&leaf("a", "x\0y"), "entity", 1, &id).is_none());
        assert!(compile_q(&leaf("a", "x"), "entity", 1, &id).is_some());
    }

    /// The temporal per-instance leaf: same operator table, rooted at the
    /// instance object rather than at `$."IRI"[*]`.
    #[test]
    fn instance_leaf_roots_at_the_instance_and_numbers_from_first() {
        let want = QValue::Num(25.0);
        let got = compile_instance_leaf(Some((CmpOp::Gt, &want)), "qi.data", 7).expect("compiles");
        assert_eq!(got.binds.len(), ARMS);
        assert_eq!(got.binds[0], "$.\"value\" ? (@ > 25)");
        assert!(
            got.sql.starts_with("(qi.data @? $7::jsonpath"),
            "{}",
            got.sql
        );
        assert!(got.sql.contains(&format!("${}", 7 + ARMS - 1)));
        assert!(!got.sql.contains(&format!("${}", 7 + ARMS)));
        // existence form
        assert_eq!(
            compile_instance_leaf(None, "qi.data", 1)
                .expect("exists")
                .binds[0],
            "$.\"value\""
        );
        // and the same refusals
        assert!(compile_instance_leaf(Some((CmpOp::Ne, &want)), "qi.data", 1).is_none());
        let s = QValue::Str("m".to_owned());
        assert!(compile_instance_leaf(Some((CmpOp::Lt, &s)), "qi.data", 1).is_none());
        assert!(compile_instance_leaf(Some((CmpOp::NotPattern, &s)), "qi.data", 1).is_none());
        let esc = QValue::Str("\\d".to_owned());
        assert!(compile_instance_leaf(Some((CmpOp::Pattern, &esc)), "qi.data", 1).is_none());
        // a pattern both dialects read alike compiles, Relationship members left out
        let got = compile_instance_leaf(Some((CmpOp::Pattern, &s)), "qi.data", 1).expect("pushed");
        assert!(
            got.binds.iter().all(|b| !b.contains("object")),
            "{:?}",
            got.binds
        );
        assert!(
            got.binds[0].ends_with("? (@ like_regex \"m\")"),
            "{:?}",
            got.binds
        );
    }

    /// only the subset Postgres ARE and the `regex` crate read alike
    /// is pushed; the rest stays with the evaluator.
    #[test]
    fn only_patterns_both_dialects_read_alike_are_pushed() {
        for p in [
            "^B",
            "erl",
            "^b.*n$",
            "(a|b)+",
            "[A-Z]erlin",
            "x y",
            "é.",
            "^[a-c0-9_-]+?$",
            "a|",
        ] {
            assert!(pushable_pattern(p), "{p}");
        }
        for p in [
            "",
            "\\d",
            "a{2}",
            "[^a]",
            "[[:alpha:]]",
            "(?i)b",
            "(a)\\1",
            "[a",
            "a]",
            "[a\\d]",
            "[a[b]]",
            "a\0",
            "(",
            &"a".repeat(MAX_PUSHED_PATTERN + 1),
        ] {
            assert!(!pushable_pattern(p), "{p}");
        }
    }

    /// A quantifier with nothing to repeat is an error to Postgres
    /// ("quantifier operand invalid") where Rust reads it: such a pattern
    /// stays in memory instead of failing the statement. The lazy `?` after
    /// a quantifier is the one stacking both accept.
    #[test]
    fn stacked_quantifier_pattern_stays_in_memory() {
        for p in ["a**", "a+*", "a*+", "^*", "$*", "a|*", "(*a)", "a*??"] {
            if ::regex::Regex::new(p).is_ok() {
                assert!(!pushable_pattern(p), "{p}");
            }
        }
        assert!(
            ::regex::Regex::new("a**").is_ok(),
            "fixture: Rust accepts it"
        );
        assert!(!pushable_pattern("a**"));
        for p in ["a*?", "a+?", "a??", "(a)*", "[ab]+", "x.*y"] {
            assert!(pushable_pattern(p), "{p}");
        }
    }

    /// A number that cannot round-trip as a JSON literal is not compiled to
    /// one — `literal` is the last gate before the jsonpath text.
    #[test]
    fn non_finite_numbers_never_become_a_jsonpath_literal() {
        assert!(literal(&QValue::Num(f64::NAN)).is_none());
        assert!(literal(&QValue::Num(f64::INFINITY)).is_none());
        assert!(literal(&QValue::Num(f64::NEG_INFINITY)).is_none());
        assert_eq!(literal(&QValue::Num(-0.5)).expect("finite"), "-0.5");
    }

    #[test]
    fn value_list_and_range_compile_for_eq_and_decline_for_ne() {
        // Eq+List: an OR of equality filters — existential, exact
        let got = c(r#"color=="black","red""#).expect("compiles");
        assert!(
            got.binds[0].ends_with(r#" ? (@ == "black" || @ == "red")"#),
            "{}",
            got.binds[0]
        );
        // Eq+Range on numbers: closed interval
        let got = c("t==10..20").expect("compiles");
        assert!(
            got.binds[0].ends_with(" ? (@ >= 10 && @ <= 20)"),
            "{}",
            got.binds[0]
        );
        // Ne inherits the != caveats (type mismatch, array quantification)
        assert!(c(r#"color!="black","red""#).is_none());
        assert!(c("t!=10..20").is_none());
        // string-endpoint ranges order through the collation — in-memory
        assert!(c(r#"name=="a".."m""#).is_none());
        // !~= is a regex — dialect mismatch, in-memory
        assert!(c(r#"name!~="^ab""#).is_none());
    }

    /// The equality and `[lang]` building blocks share Eq's table: a list
    /// is an OR, a numeric range a closed interval, a string range and an
    /// ordering on a list stay in memory.
    #[test]
    fn eq_and_lang_filters_follow_the_eq_table() {
        let n = |x: f64| Box::new(QValue::Num(x));
        let list = QValue::List(vec![QValue::Num(1.0), QValue::Num(2.0)]);
        assert!(eq_filter(&list).is_some_and(|f| f.contains("||")));
        assert!(eq_filter(&QValue::Range(n(1.0), n(2.0))).is_some_and(|f| f.contains(">=")));
        let s = |x: &str| Box::new(QValue::Str(x.into()));
        assert!(eq_filter(&QValue::Range(s("a"), s("b"))).is_none());
        assert!(lang_filter(CmpOp::Ne, &list).is_none());
        assert!(lang_filter(CmpOp::Ne, &QValue::Range(n(1.0), n(2.0))).is_none());
        assert_eq!(lang_filter(CmpOp::Eq, &list), eq_filter(&list));
    }

    /// Linked-entity hops and trailing brackets stay in memory, for an
    /// existence test as for a comparison; a control character in a
    /// literal is escaped, a space is not.
    #[test]
    fn hops_and_brackets_stay_in_memory_and_controls_are_escaped() {
        for q in [
            "sensor{humidity}==40",
            "sensor{humidity}",
            "a[b]==1",
            "a[b]",
        ] {
            assert!(c(q).is_none(), "{q}");
        }
        let got = c(r#"a=="x\u0001 y""#).expect("compiles");
        assert!(got.binds[0].contains(r#""x\u0001 y""#), "{}", got.binds[0]);
    }

    /// The edges of the subset: a bare existence term, `<` and `<=`, a boolean, a
    /// tab and a carriage return in a string, and the composite values `literal` never renders.
    #[test]
    fn existence_ordering_booleans_and_control_characters() {
        let bound = |q: &str| c(q).map(|got| got.binds[0].clone()).expect(q);
        assert!(
            bound("temperature").ends_with(r#"."value""#),
            "{}",
            bound("temperature")
        );
        assert!(bound("temperature<20").ends_with("? (@ < 20)"));
        assert!(bound("temperature<=20").ends_with("? (@ <= 20)"));
        assert!(bound("open==true").ends_with("? (@ == true)"));
        assert!(
            bound(r#"a=="x\ty\rz""#).contains(r#""x\ty\rz""#),
            "{}",
            bound(r#"a=="x\ty\rz""#)
        );
        assert_eq!(literal(&QValue::List(vec![QValue::Num(1.0)])), None);
    }
}
