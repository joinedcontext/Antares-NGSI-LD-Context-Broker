// SPDX-License-Identifier: EUPL-1.2
//! Shared application state.

use antares_jsonld::Loader;
use antares_model::datetime::DateTimeExt;
#[cfg(feature = "test-kit")]
use antares_sql::store::{any::AnyStore, Store};
use antares_store::{CurrentStateDriver, TemporalDriver};
use std::sync::Arc;
// Clock rule: std Instant panics on wasm32.
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

/// ANTARES_TEMPORAL_RECORD — the auto-recording gate on the write path.
/// Direct temporal-API writes (POST /temporal/entities…) are never gated:
/// this decides what the ENTITY endpoints leave behind as history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemporalRecord {
    /// `all` (default): every changed attribute instance.
    All,
    /// `observed`: only instances carrying `observedAt` — the spec's own
    /// measurement axis (4.5.7); metadata-shaped writes leave no history.
    Observed,
    /// `none`: nothing is auto-recorded; the temporal endpoints still serve
    /// what the temporal API was given directly (unlike ANTARES_TEMPORAL=none,
    /// which turns the temporal seam off entirely).
    None,
    /// `ruled`: history is opt-in. An Entity records only
    /// when its own `historyRetention`, the retention rule of one of its
    /// types or its Tenant's `*` rule gives a duration or `forever`; a type
    /// no rule names keeps its current state only.
    Ruled,
}

impl std::str::FromStr for TemporalRecord {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "all" => Ok(Self::All),
            "observed" => Ok(Self::Observed),
            "none" => Ok(Self::None),
            "ruled" => Ok(Self::Ruled),
            other => Err(format!(
                "ANTARES_TEMPORAL_RECORD: unknown mode {other} (all|observed|none|ruled)"
            )),
        }
    }
}

/// Behaviour profile (docs/conformance/profiles.md): where the two
/// spec versions or the conformance suites accept two answers, the one this
/// deployment gives. Startup configuration only, never per request; the
/// default of every member is the behaviour the pinned ETSI suite asserts.
/// No member relaxes authorization, tenant isolation or an input limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Profile {
    /// `ANTARES_NON_OBJECT_BODY=invalid-request`: a JSON body that is no
    /// object (`[]`, `[1,2,3]`) where an object is expected answers
    /// InvalidRequest, as before TS 104 175, instead of BadRequestData (TS
    /// 104 175 8.2.3 second bullet, ETSI 001_02_02).
    pub non_object_invalid_request: bool,
    /// `ANTARES_FED_WRITE_SOURCE_404=ignore`: on a distributed write, a
    /// source's 404 beside a success counts as "no data" (204, forge
    /// all-fixes, Coraine) instead of a part of the 207 (ETSI D002_02_*_inc).
    pub fed_write_ignore_404: bool,
    /// `ANTARES_IMPLICIT_TENANTS=listed`: only the operations TS 104 175
    /// 7.8.2 lists create a Tenant; Batch Upsert on an unknown Tenant
    /// answers NonexistentTenant (Coraine tenant_implicit_create).
    pub implicit_tenants_listed_only: bool,
}

impl Profile {
    /// Reads the profile keys; an unknown value is a startup error.
    pub fn from_env() -> Result<Self, String> {
        let get = |k: &str| std::env::var(k).ok();
        Self::from_vars(
            get("ANTARES_NON_OBJECT_BODY"),
            get("ANTARES_FED_WRITE_SOURCE_404"),
            get("ANTARES_IMPLICIT_TENANTS"),
        )
    }

    /// [`Profile::from_env`] over given values (unset = `None`).
    pub fn from_vars(
        non_object_body: Option<String>,
        fed_write_source_404: Option<String>,
        implicit_tenants: Option<String>,
    ) -> Result<Self, String> {
        Ok(Self {
            non_object_invalid_request: profile_choice(
                "ANTARES_NON_OBJECT_BODY",
                non_object_body,
                ["bad-request-data", "invalid-request"],
            )?,
            fed_write_ignore_404: profile_choice(
                "ANTARES_FED_WRITE_SOURCE_404",
                fed_write_source_404,
                ["report", "ignore"],
            )?,
            implicit_tenants_listed_only: profile_choice(
                "ANTARES_IMPLICIT_TENANTS",
                implicit_tenants,
                ["with-upsert", "listed"],
            )?,
        })
    }
}

/// `false` for the default value (or unset/empty), `true` for the other.
fn profile_choice(
    key: &str,
    value: Option<String>,
    [default, other]: [&str; 2],
) -> Result<bool, String> {
    match value.as_deref().map(str::trim) {
        None | Some("") => Ok(false),
        Some(v) if v == default => Ok(false),
        Some(v) if v == other => Ok(true),
        Some(v) => Err(format!("{key}: unknown value {v:?} ({default}|{other})")),
    }
}

/// History gate 3's set: the (Tenant, expanded type) pairs that
/// record no history, shared by every clone of the state.
pub type HistoryOff = Arc<std::sync::RwLock<HistoryRules>>;

/// When an attribute recorded `onChange` writes a row: when its value moved past `deadband` (a number) or
/// `min_distance` metres (a Point), or differs at all (anything else), or
/// `heartbeat` passed since its last row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnChange {
    pub heartbeat: std::time::Duration,
    pub deadband: Option<f64>,
    pub min_distance: Option<f64>,
}

/// How an attribute records history. Unset, it is `every` (a row per
/// changed instance), and `observed` under `ANTARES_TEMPORAL_RECORD=ruled`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RecordMode {
    /// `every`: a row per changed instance.
    Every,
    /// `never`: no row, for a bookkeeping attribute such as
    /// `dateModified`.
    Never,
    /// `onChange`: a row when the value moved or the heartbeat passed.
    OnChange(OnChange),
    /// `observed`: a row only for an instance whose `observedAt` is
    /// newer than the attribute's last row, so a value re-sent with its old
    /// `observedAt`, or sent with none, adds nothing.
    Observed,
}

/// How one type records history, for the type and per expanded attribute:
/// `None` takes the broker's default ([`RecordMode`]).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Recording {
    pub default: Option<RecordMode>,
    pub attributes: std::collections::HashMap<String, Option<RecordMode>>,
}

impl Recording {
    /// How `attr` records: its own setting, else the type's.
    #[must_use]
    pub fn of(&self, attr: &str) -> Option<RecordMode> {
        self.attributes.get(attr).copied().unwrap_or(self.default)
    }

    /// Whether some attribute records `onChange`.
    #[must_use]
    pub fn has_on_change(&self) -> bool {
        std::iter::once(&self.default)
            .chain(self.attributes.values())
            .any(|m| matches!(m, Some(RecordMode::OnChange(_))))
    }
}

/// What the write path needs of the Tenants' history retention: which writes record none.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HistoryRules {
    /// (Tenant, type) pairs whose rule says `history: "off"`.
    pub off: std::collections::HashSet<(String, String)>,
    /// (Tenant, type) pairs with a history rule of their own (a duration,
    /// `off` or `forever`), which their Tenant's `*` rule does not reach.
    pub ruled: std::collections::HashSet<(String, String)>,
    /// Tenants whose `*` rule says `history: "off"`.
    pub space_off: std::collections::HashSet<String>,
    /// Tenants whose `*` rule gives a duration or `forever`: under
    /// `ANTARES_TEMPORAL_RECORD=ruled` every type without a rule of its own
    /// records.
    pub space_on: std::collections::HashSet<String>,
    /// (Tenant, type) pairs whose rule records some attribute other than
    /// `every`.
    pub recording: std::collections::HashMap<(String, String), Recording>,
}

impl HistoryRules {
    /// No rule turns any history off.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.off.is_empty() && self.space_off.is_empty()
    }
}

/// The Tenants the store recently answered "exists" for. The 5.5.10
/// wall asks about the request's Tenant ahead of every operation that
/// names one, and nearly every answer is "exists", so a name it holds skips
/// the store for [`KnownTenants::TTL`]. It keeps positive answers only: a
/// write can create a Tenant at any moment, so a "does not exist" is never
/// kept. A purge on this process forgets the name at once; a purge on
/// another process sharing the store is seen once the entry ages out.
#[derive(Debug, Default)]
pub struct KnownTenants(std::sync::Mutex<std::collections::HashMap<String, Instant>>);

impl KnownTenants {
    /// How long a remembered "exists" stands in for the store's answer.
    pub const TTL: std::time::Duration = std::time::Duration::from_secs(30);
    /// The most names held at once ([`crate::bounds::MAX_KNOWN_TENANTS`]).
    pub const CAP: usize = crate::bounds::MAX_KNOWN_TENANTS;

    fn map(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Instant>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Did the store say this Tenant exists within the last [`Self::TTL`]?
    #[must_use]
    pub fn holds(&self, tenant: &antares_model::TenantId) -> bool {
        self.map()
            .get(tenant.as_str())
            .is_some_and(|at| at.elapsed() < Self::TTL)
    }

    /// The store just said this Tenant exists.
    pub fn remember(&self, tenant: &antares_model::TenantId) {
        let mut map = self.map();
        if map.len() >= Self::CAP && !map.contains_key(tenant.as_str()) {
            map.retain(|_, at| at.elapsed() < Self::TTL);
            if map.len() >= Self::CAP {
                return;
            }
        }
        map.insert(tenant.as_str().to_owned(), Instant::now());
    }

    /// The Tenant was purged: the next request asks the store again.
    pub fn forget(&self, tenant: &antares_model::TenantId) {
        self.map().remove(tenant.as_str());
    }
}

/// The handler `wire` installs for a notification that arrives on the
/// internal distributed-subscription endpoint (5.8.1.4).
pub type CsourceNotification = Arc<
    dyn for<'a> Fn(
            &'a AppState,
            &'a antares_model::TenantId,
            &'a str,
            Option<&'a str>,
            &'a [serde_json::Value],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
        + Send
        + Sync,
>;

/// The request headers an in-process call carries from its caller
/// ([`AppState::call`]): the two that select WHICH data the operation runs
/// against, and the one that says what its terms mean. Everything else is
/// the façade's own to set — an inner request is not the outer one.
static PROPAGATED: [axum::http::HeaderName; 3] = [
    axum::http::HeaderName::from_static("ngsild-tenant"),
    axum::http::HeaderName::from_static("ngsild-snapshot"),
    axum::http::HeaderName::from_static("link"),
];

/// How many [`AppState::call`] frames the running task is inside: zero
/// outside an in-process call. A caller that must not reach the router past
/// [`crate::bounds::MAX_IN_PROCESS_CALL_DEPTH`] reads it to answer for
/// itself rather than take the router's 500.
#[must_use]
pub fn in_process_depth() -> usize {
    INPROCESS_DEPTH.try_with(|d| *d).unwrap_or(0)
}

tokio::task_local! {
    /// How many [`AppState::call`] frames this task is already inside, held
    /// against [`crate::bounds::MAX_IN_PROCESS_CALL_DEPTH`]. Absent outside a
    /// façade call, which reads as zero.
    pub(crate) static INPROCESS_DEPTH: usize;
}

/// The broker's state as every handler and layer receives it. Cloned at
/// every middleware layer and extractor of every request, so a clone is
/// three reference counts: the per-process part sits behind one `Arc`
/// ([`Shared`], read through `Deref`), and only what a narrowed state
/// changes, the view and its in-process router memo, is held per state.
/// Writing a shared field (`DerefMut`) copies the shared part when another
/// state holds it, so a write made before serving is never seen by a state
/// cloned earlier, as it was when every field was copied.
#[derive(Clone)]
pub struct AppState {
    shared: Arc<Shared>,
    /// The router [`AppState::call`] serves in-process requests through,
    /// built on first use. Empty until a façade actually calls: building it
    /// costs about 1.5 ms, which is worth memoizing per state and not worth
    /// paying in a host that never makes an in-process call.
    pub(crate) inbound: Arc<std::sync::OnceLock<axum::Router>>,
}

/// The per-process part of [`AppState`]: every handle and setting a state
/// and its narrowed copies share.
#[derive(Clone)]
pub struct Shared {
    pub store: Arc<dyn CurrentStateDriver>,
    /// The temporal driver — by default the same backend instance as
    /// `store`; a deployment may load a different one (or none).
    pub temporal: Arc<dyn TemporalDriver>,
    /// What the current-state driver is CALLED, reported by `/q/health` (NOT
    /// by `/info/sourceIdentity`, which is a spec resource) — a name, not an
    /// enumeration: a driver from outside this workspace mounts the same way
    /// as one from inside, and nothing here branches on it.
    pub store_name: String,
    /// The temporal backend `/q/health` names: the store's own mode when one
    /// instance serves both seams, `None` when history is off (`NoTemporal`);
    /// a second backend overwrites it after construction.
    pub temporal_name: Option<String>,
    pub loader: Arc<Loader>,
    pub started: Instant,
    /// Startup timestamp (createdAt of the built-in core @context entry).
    pub started_at: String,
    pub host_alias: String,
    /// Default page size for queries without an explicit limit.
    pub default_limit: usize,
    /// Hard ceiling on limit (TooManyResults guard).
    pub max_limit: usize,
    /// 6.3.10: the most instances of one Attribute a temporal response
    /// serves ([`crate::bounds::temporal_instance_limit`]); the ETSI suite's
    /// brokers and its unit cases run with 9.
    pub temporal_instance_limit: usize,
    /// The instances of one Attribute served when no lastN/firstN is asked
    /// ([`crate::bounds::temporal_default_instances`]), at most the ceiling.
    pub temporal_default_instances: usize,
    /// The most bytes of one in-process answer a handler buffers
    /// ([`crate::bounds::MAX_ANSWER_BYTES`]).
    pub max_answer_bytes: usize,
    /// One shared outbound client, timeouts set at construction.
    pub http: antares_jsonld::HttpClient,
    /// Federation-forwarding client — longer deadline: the ETSI mock replies
    /// to unstubbed forwards only when the robot side wakes (up to ~5 s).
    pub fed_http: antares_jsonld::HttpClient,
    /// Notification bindings by `endpoint.uri` scheme (6.3.8, 7.2). The
    /// only way a delivery transport is chosen; `with_sink` adds one.
    pub sinks: Arc<antares_notifier::SinkRegistry>,
    /// HTTP surfaces mounted outside the NGSI-LD API root, each under its
    /// own reserved prefix; `with_surface` adds one. The admin surface is
    /// here by default.
    pub surfaces: Arc<Vec<Box<dyn crate::ApiSurface>>>,
    /// The transport every federation forward asks before the socket:
    /// shared by every clone, so a state made before the
    /// transport was registered (the one an `Ops` holds) forwards through it
    /// too. Empty in vanilla: every forward is HTTP.
    pub(crate) forward_transport: Arc<std::sync::OnceLock<Arc<dyn crate::ForwardTransport>>>,
    /// Bounds-wall rejection counters (exported by /q/health).
    pub limits: Arc<crate::bounds::LimitStats>,
    /// `GET /q/tenants/{tenant}` sizes by tenant with the instant they were
    /// measured: a size is a scan of the tenant, so it is reused for
    /// [`crate::TENANT_BYTES_TTL`]. One entry per existing tenant
    /// asked about; a purge drops its entry.
    pub tenant_bytes: Arc<std::sync::Mutex<std::collections::HashMap<String, crate::BytesEntry>>>,
    /// The 5.5.10 wall's memory of Tenants that exist.
    pub known_tenants: Arc<KnownTenants>,
    /// Allocator stats provider (set by the broker; None in tests/wasm).
    pub mem_stats: Option<Arc<dyn Fn() -> serde_json::Value + Send + Sync>>,
    /// Bus state provider for /q/health (`bus: {mode, connected,
    /// reconnects}`) — installed by the nats wiring only, so the member is
    /// absent for bus=local.
    pub bus_stats: Option<Arc<dyn Fn() -> serde_json::Value + Send + Sync>>,
    /// One egress policy for notifications and federation forwards
    /// (scheme allowlist, private-range deny, per-destination breakers).
    pub egress: Arc<crate::egress::Egress>,
    /// The policy engine every operation is asked about (ADR-0020), or
    /// `None` when a deployment attached none with
    /// [`AppState::with_policy`] — the default, where the broker behaves
    /// exactly as it did before the seam existed. `None` is not an instance
    /// of `AllowAll`: the gate takes its answer without building a subject,
    /// boxing a future or arming a timer, so a broker with no engine pays
    /// nothing for the seam.
    pub policy: Option<Arc<dyn crate::policy::PolicyEngine>>,
    /// The `/q` admin credential ([`AppState::with_admin_auth`]); `None`
    /// serves `/q` without one, as the broker did.
    pub admin_auth: Option<Arc<crate::admin_auth::AdminAuth>>,
    /// Set the moment SIGTERM arrives, BEFORE the listener stops
    /// accepting — `/q/health` then answers 503 DRAINING so the load balancer
    /// takes this instance out while its socket still works.
    pub draining: Arc<std::sync::atomic::AtomicBool>,
    /// Change batches the matcher queue accepted and has not finished
    /// delivering. A shutdown drain waits for zero before the pool closes.
    pub pending_changes: Arc<std::sync::atomic::AtomicUsize>,
    /// Called after every Subscription and Context Source Registration
    /// Subscription CUD, so the mirror the matcher reads follows the store.
    /// On the bus the wiring pushes the change into the KV mirror bucket
    /// and answers a receiver that fires once the bucket holds it; in local
    /// mode it applies to this process's own mirror and answers `None`.
    #[allow(clippy::type_complexity)] // a boxed callback, named where it is installed
    pub sub_sync: Option<
        Arc<
            dyn Fn(
                    &antares_model::TenantId,
                    antares_store::Kind,
                    &str,
                    Option<&serde_json::Value>,
                ) -> MirrorSync
                + Send
                + Sync,
        >,
    >,
    /// bus=nats: the KV-watched compiled-subscription mirror the matcher
    /// reads, so the hot path never touches Postgres. `None` in local
    /// mode (the matcher reads the store directly).
    pub sub_mirror: Option<Arc<crate::mirror::SubMirror>>,
    /// bus=local: takes the entity changes one request buffered (the history
    /// layer hands them over after the handler) so the matcher sees a batch
    /// request as one unit. `None` until the local pipeline is wired.
    pub change_flush: Option<Arc<dyn Fn(Vec<crate::mirror::VersionedChange>) + Send + Sync>>,
    /// Called after every Registration CUD: bus=nats publishes the delta on
    /// `ANTARES_REGISTRY` and answers a receiver that fires once the stream
    /// holds it, bus=local applies it to `reg_mirror` in process and answers
    /// `None`. `None` while no mirror is wired.
    #[allow(clippy::type_complexity)] // a boxed callback, named where it is installed
    pub reg_sync: Option<
        Arc<
            dyn Fn(&antares_model::TenantId, &str, Option<&serde_json::Value>) -> MirrorSync
                + Send
                + Sync,
        >,
    >,
    /// The ONE per-process compiled registration mirror, delta-fed from
    /// `ANTARES_REGISTRY` (bus=nats) or by `reg_sync` (bus=local); expiry
    /// stays filtered at the single yield point (`federation::matching_regs`).
    /// `None` until wired or when its hydrate failed: the store is read then.
    pub reg_mirror: Option<Arc<crate::mirror::DocMirror>>,
    /// 5.2.34 (bus=nats): shares a cooldown stamp with the other api pods —
    /// a per-process stamp re-dials a failed source from every pod behind
    /// the LB. Seconds-scale state: broadcast on the
    /// registry stream, deliberately not persisted. `None` in local mode.
    #[allow(clippy::type_complexity)] // a boxed callback, named where it is installed
    pub reg_fail_sync: Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
    /// Renders the Prometheus text format for /q/metrics. Installed by
    /// the broker (the only crate that knows an exporter exists);
    /// `None` = 404, the facade calls elsewhere stay no-ops.
    pub metrics_render: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// 5.8.1.4 consumer half: a notification addressed to the internal
    /// `urn:antares:distsub:` endpoint never leaves the broker, it re-enters
    /// it. The delivery path hands it here instead of naming the module that
    /// owns distributed subscriptions; `wire` installs the handler. `None`
    /// drops such a notification, which is what a broker that never created
    /// an internal subscription should do with one.
    pub csource_notification: Option<CsourceNotification>,
    /// True only under bus=nats (set by the broker's wiring): multiple
    /// processes share the store, so interval-subscription firings must be
    /// claimed single-winner. bus=local keeps the direct path — a
    /// claim there would disturb the 046_12 bookkeeping ordering for
    /// nothing.
    pub nats: bool,
    /// History gate 2 (ANTARES_TEMPORAL_RECORD): which changed attribute
    /// instances the write path records into history. Default `All`, which
    /// the ETSI temporal suites assume.
    pub temporal_record: TemporalRecord,
    /// Behaviour profile keys ([`Profile`]); the broker sets it from the env.
    pub profile: Profile,
    /// The mesh identity of the gateway whose provenance headers the broker
    /// believes, set by an embedding binary; `None` believes nobody.
    pub provenance_from: Option<String>,
    /// A request to the NGSI-LD API that carries no subject header is served
    /// only with the admin bearer token
    /// ([`crate::admin_auth::subject_or_admin`]). `false` (the default)
    /// serves it as before; a deployment sets it when it names subject
    /// headers.
    pub subject_required: bool,
    /// History gate 3: the (Tenant, expanded type) pairs whose
    /// retention rule says `history: "off"`. The views reload replaces the
    /// set; an Entity with any of these types records no attribute instance.
    pub history_off: HistoryOff,
    /// The base URL remote Context Sources reach THIS broker at — used as
    /// the notification endpoint of forwarded subscription copies
    /// (5.8.1.4). ANTARES_PUBLIC_URL, defaulting to
    /// http://{host_alias}:{ANTARES_HTTP_PORT} (portless when 80/unset).
    pub public_url: String,
    /// 5.5.15 resource-pressure signal: max snapshots per tenant — above it
    /// the lowest-snapshotPriority snapshots are evicted. Snapshot documents
    /// themselves live in the store (Kind::Snapshot) so persistent modes
    /// survive restarts.
    pub snapshot_cap: usize,
    /// How a notification is delivered: attempts, backoff, age ceiling.
    /// Default = one attempt (5.8.6 as written).
    pub delivery: antares_notifier::DeliveryPolicy,
    /// Retry chains of failed notifications running at once
    /// (`bounds::RETRY_CHAINS`): each holds its payload for the policy's
    /// whole age, so a fast-failing endpoint under a write stream could
    /// otherwise grow them without limit. Native only: wasm32 sends once.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) retry_slots: Arc<tokio::sync::Semaphore>,
    /// splitEntities merges of inbound notifications running at once
    /// (`bounds::SPLIT_MERGES`): a merge runs after the source was
    /// answered, so its slot is taken before, and a notification that
    /// finds none free is answered 503.
    pub split_merges: Arc<tokio::sync::Semaphore>,
}

impl std::ops::Deref for AppState {
    type Target = Shared;

    fn deref(&self) -> &Shared {
        &self.shared
    }
}

impl std::ops::DerefMut for AppState {
    fn deref_mut(&mut self) -> &mut Shared {
        // the memoised in-process router captured the settings about to
        // change: a later call must build one over the new ones
        self.inbound = Arc::new(std::sync::OnceLock::new());
        Arc::make_mut(&mut self.shared)
    }
}

impl AppState {
    /// This state's broker, told apart from the other brokers of the
    /// process: its narrowed copies share it, and no live broker shares it
    /// with another.
    pub(crate) fn broker(&self) -> usize {
        Arc::as_ptr(&self.shared).addr()
    }

    /// Whether `other` is this state: the same broker.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.broker() == other.broker()
    }

    /// The built-in store: in-memory, or — under the reserved harness
    /// variable `ANTARES_TEST_STORE=file` — a fresh on-disk redb store per
    /// state, so the same test binary proves the durable backend without a
    /// second copy of every test. The broker's own boot path never calls
    /// this; it composes from `ANTARES_STORE` in `with_drivers`.
    #[cfg(feature = "test-kit")]
    pub fn new(host_alias: String) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if std::env::var("ANTARES_TEST_STORE").as_deref() == Ok("file") {
            let dir = std::env::temp_dir()
                .join("antares-test-store")
                .join(uuid::Uuid::new_v4().simple().to_string());
            // reachable only through the harness variable read above; a
            // harness that cannot open its own store has nothing to run
            #[allow(clippy::expect_used)]
            let store = Store::open_file(&dir).expect("open the redb test store");
            return Self::with_store(host_alias, Arc::new(AnyStore::Mem(store)), "file");
        }
        Self::with_store(
            host_alias,
            Arc::new(AnyStore::Mem(Store::default())),
            "memory",
        )
    }

    /// Convenience over the built-in backends: one `AnyStore` serves as
    /// both drivers.
    #[cfg(feature = "test-kit")]
    pub fn with_store(host_alias: String, store: Arc<AnyStore>, store_name: &str) -> Self {
        let temporal: Arc<dyn TemporalDriver> = store.clone();
        Self::with_drivers(host_alias, store, temporal, store_name)
    }

    pub fn with_drivers(
        host_alias: String,
        store: Arc<dyn CurrentStateDriver>,
        temporal: Arc<dyn TemporalDriver>,
        store_name: &str,
    ) -> Self {
        // One policy value, read once, shared by every outbound path —
        // the gate (scheme/breakers) and the clients (DNS pinning, redirect
        // cap) can never disagree about what is allowed.
        let egress_policy = antares_jsonld::EgressPolicy::from_env();
        // Cached-@context rows are the ONE source of truth for 5.13
        // existence — wire the write-through HERE so every composition
        // (native binary, wasm, tests) gets it; a composition that forgets
        // the writer is the "expiry checked in some paths" disease with
        // @contexts instead of expiry.
        let loader = Arc::new(Loader::new());
        {
            let store = store.clone();
            loader.set_cache_writer(Arc::new(move |tenant, url, ctx_value| {
                let store = store.clone();
                Box::pin(async move {
                    if hosted_row_id(&*store, tenant, url).await.is_some() {
                        return; // broker-local (Hosted/Implicit) URLs are not Cached entries
                    }
                    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, url.as_bytes());
                    // A refetch (staleness, delete+reload) must keep the row's
                    // identity and hit counters — only the body is new — and
                    // it swaps the body under the row lock, so a bump racing
                    // it keeps its count. Only a row that is not there is
                    // written whole.
                    // The row this writes is `Cached` and belongs to no Tenant
                    // (ADR-0021), but the call still acts for the Tenant whose
                    // resolution triggered the fetch: that is what lets the guard
                    // above see this Tenant's own Hosted rows.
                    let id = id.to_string();
                    let body = serde_json::json!({"@context": ctx_value});
                    let refetched = store
                        .context_mutate(
                            tenant,
                            &id,
                            Box::new(|row| {
                                row.as_object_mut()
                                    .ok_or(())?
                                    .insert("body".into(), body.clone());
                                Ok(())
                            }),
                        )
                        .await;
                    if matches!(refetched, Ok(Some(Ok(())))) {
                        return;
                    }
                    let doc = serde_json::json!({
                        "url": url,
                        "localId": id,
                        "kind": "Cached",
                        "createdAt": now_iso(),
                        "numberOfHits": 0,
                        "lastUsage": null,
                        "body": body,
                    });
                    if let Err(e) = store.context_put(tenant, &id, doc).await {
                        // a client-named @context URL may carry userinfo
                        tracing::warn!(
                            "@context write-through failed for {}: {e}",
                            antares_notifier::redact_userinfo(url)
                        );
                    }
                })
            }));
        }
        // 5.13.3.5: hit counters live in the SHARED row, not per instance
        // — behind a load balancer per-instance counters split-brain.
        // A bump that finds the row gone reports
        // a cross-instance delete; the loader then drops its warm copies so
        // the delete is honoured everywhere (5.13.5.4). Pinned core contexts
        // have no row and are never evicted.
        {
            let store = store.clone();
            loader.set_usage_bump(Arc::new(move |tenant, url| {
                let store = store.clone();
                Box::pin(async move {
                    if Loader::is_pinned_core(url) {
                        return true;
                    }
                    let id = match hosted_row_id(&*store, tenant, url).await {
                        Some(id) => id,
                        None => uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, url.as_bytes())
                            .to_string(),
                    };
                    // under the row lock: a bump racing a delete leaves the row
                    // deleted, and two racing bumps both count
                    let bumped = store
                        .context_mutate(
                            tenant,
                            &id,
                            Box::new(|row| {
                                let o = row.as_object_mut().ok_or(())?;
                                let hits = o
                                    .get("numberOfHits")
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(0)
                                    .saturating_add(1);
                                o.insert("numberOfHits".into(), serde_json::json!(hits));
                                o.insert("lastUsage".into(), serde_json::json!(now_iso()));
                                Ok(())
                            }),
                        )
                        .await;
                    match bumped {
                        Ok(Some(Ok(()))) => true,
                        // a row that cannot carry the counters is left
                        // uncounted, and still exists: it must not be evicted
                        Ok(Some(Err(()))) => true,
                        Ok(None) => false,
                        // a store hiccup must never evict a healthy cache entry
                        Err(e) => {
                            tracing::warn!(
                                "@context hit bump failed for {}: {e}",
                                antares_notifier::redact_userinfo(url)
                            );
                            true
                        }
                    }
                })
            }));
        }
        // 5.13.1: an @context this broker HOSTS is served from its row, not
        // fetched. Its warm copy in the loader is only a cache — a restart
        // reloads Cached rows alone, and the bounded cache may evict it at
        // any moment — and the URL under it is minted from the request Host
        // header, so a miss would otherwise send the broker to whatever
        // address a client put there for the term mappings of its own
        // Tenant's payloads. The row carries the owner, so 5.5.10 still
        // decides who may resolve it.
        {
            let store = store.clone();
            loader.set_local_lookup(Arc::new(move |tenant, url| {
                let store = store.clone();
                Box::pin(async move {
                    // A miss for a named Tenant still asks the DEFAULT one: a
                    // fetch of this URL would reach the serve endpoint with no
                    // NGSILD-Tenant, get the default Tenant's row and cache it
                    // for everyone. Found here, it keeps its owner.
                    let default = antares_model::TenantId::default();
                    let (_, row) = match hosted_row(&*store, tenant, url).await {
                        Some(found) => found,
                        None if tenant.is_some_and(|t| *t != default) => {
                            hosted_row(&*store, Some(&default), url).await?
                        }
                        None => return None,
                    };
                    // Ownership is one rule for the whole broker (ADR-0021): a
                    // Cached row is a copy of a public document and belongs to no
                    // Tenant, everything else belongs to its `owner` — with the
                    // DEFAULT Tenant for a row written before that member
                    // existed, which is the Tenant that lists, serves and deletes
                    // it.
                    let owner = antares_store::context_row_owner(&row)
                        .and_then(|o| antares_model::TenantId::new_internal(o).ok());
                    Some((
                        owner,
                        row.pointer("/body/@context").cloned().unwrap_or_default(),
                    ))
                })
            }));
        }
        // 5.8.1.4: this URL is handed to peer brokers as the notification
        // endpoint for distributed subscriptions — the default must carry
        // the HTTP port or peers dial port 80 (ETSI-matrix ADV_02 shape).
        // An empty setting is no setting.
        let public_url = std::env::var("ANTARES_PUBLIC_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| match std::env::var("ANTARES_HTTP_PORT") {
                Ok(p) if p != "80" => format!("http://{host_alias}:{p}"),
                _ => format!("http://{host_alias}"),
            });
        let temporal_name = temporal.supported().then(|| store_name.to_owned());
        // 6.3.8 is the mandatory binding; clause 7's MQTT one is optional and
        // registers only when compiled in. Both go through the registry, so
        // notification delivery never names a transport.
        // it sends POSTs only (notifications, snapshot pushes): it follows
        // no redirect that would turn one into a GET
        let http = outbound_client(
            antares_jsonld::post_client_builder(egress_policy),
            std::time::Duration::from_secs(slow_factor().saturating_mul(5)),
        );
        let mut sinks = antares_notifier::SinkRegistry::default();
        sinks.register(Box::new(antares_notifier::HttpSink::new(http.clone())));
        #[cfg(feature = "mqtt")]
        sinks.register(Box::new(antares_notifier::mqtt::MqttSink::default()));
        Self {
            inbound: Arc::new(std::sync::OnceLock::new()),
            shared: Arc::new(Shared {
                store,
                temporal,
                store_name: store_name.to_owned(),
                temporal_name,
                loader,
                started: Instant::now(),
                started_at: now_iso(),
                host_alias,
                default_limit: *crate::bounds::DEFAULT_LIMIT,
                max_limit: *crate::bounds::MAX_LIMIT,
                temporal_instance_limit: crate::bounds::temporal_instance_limit(),
                temporal_default_instances: crate::bounds::temporal_default_instances(),
                max_answer_bytes: crate::bounds::MAX_ANSWER_BYTES,
                http: http.clone(),
                fed_http: outbound_client(
                    antares_jsonld::client_builder(egress_policy),
                    std::time::Duration::from_secs(slow_factor().saturating_mul(8)),
                ),
                sinks: Arc::new(sinks),
                forward_transport: Arc::new(std::sync::OnceLock::new()),
                surfaces: Arc::new(vec![Box::new(crate::Admin)]),
                limits: Arc::new(crate::bounds::LimitStats::default()),
                tenant_bytes: Arc::default(),
                known_tenants: Arc::default(),
                mem_stats: None,
                bus_stats: None,
                egress: Arc::new(crate::egress::Egress::new(egress_policy)),
                policy: None,
                admin_auth: None,
                draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                pending_changes: Arc::default(),
                sub_sync: None,
                sub_mirror: None,
                change_flush: None,
                reg_sync: None,
                reg_fail_sync: None,
                reg_mirror: None,
                metrics_render: None,
                csource_notification: None,
                nats: false,
                temporal_record: TemporalRecord::All,
                profile: Profile::default(),
                provenance_from: None,
                subject_required: false,
                history_off: HistoryOff::default(),
                public_url,
                snapshot_cap: crate::bounds::MAX_SNAPSHOTS_PER_TENANT,
                delivery: antares_notifier::DeliveryPolicy::default(),
                #[cfg(not(target_arch = "wasm32"))]
                retry_slots: Arc::new(tokio::sync::Semaphore::new(crate::bounds::RETRY_CHAINS)),
                split_merges: Arc::new(tokio::sync::Semaphore::new(crate::bounds::SPLIT_MERGES)),
            }),
        }
    }

    /// Attach a policy engine (ADR-0020). One engine per broker, chosen at
    /// startup: an engine that could be swapped per request would make what
    /// a caller may see a function of when they asked. Call before the
    /// state is shared.
    #[must_use]
    pub fn with_policy(mut self, engine: Arc<dyn crate::policy::PolicyEngine>) -> Self {
        self.policy = Some(engine);
        self
    }

    /// Puts every `/q` route except health and readiness (and metrics, when
    /// `auth` leaves them open) behind `auth`'s bearer secret. Set before
    /// the router is built: the admin surface reads it when it mounts.
    #[must_use]
    pub fn with_admin_auth(mut self, auth: crate::admin_auth::AdminAuth) -> Self {
        self.admin_auth = Some(Arc::new(auth));
        self
    }

    /// The engine `/q/health` reports. No engine reports the built-in name:
    /// the decision an operator reads is the one the broker takes.
    pub fn policy_name(&self) -> &str {
        self.policy
            .as_ref()
            .map_or(crate::policy::BUILT_IN_NAME, |e| e.name())
    }

    /// Register one more notification binding (6.3.8). A deployment adds a
    /// sink for a scheme this workspace does not ship; endpoints naming that
    /// scheme then validate and deliver through it. Call before the state is
    /// shared — a clone already handed out keeps the registry it was made
    /// with.
    ///
    /// Not behind `test-kit`, unlike the mirror accessors beside it: this is
    /// the sink seam itself (ADR-0016), the call `docs/src/extending.md`
    /// tells a deployment to make, and `examples/plugin-example` is the host
    /// that proves it from outside. A release library without it has no
    /// notification binding seam at all.
    #[must_use]
    pub fn with_sink(mut self, sink: Box<dyn antares_notifier::NotificationSink>) -> Self {
        match Arc::get_mut(&mut self.sinks) {
            Some(reg) => reg.register(sink),
            None => tracing::warn!("sink registry already shared; binding not registered"),
        }
        self
    }

    /// Register the transport every federation forward asks before the
    /// socket. A
    /// forward it answers `None` for goes over HTTP as before. Every clone
    /// of this state shares the one slot, before or after this call. The
    /// transport usually holds such a clone, so it lives as long as the
    /// state's last clone does: register it in a host that keeps its state
    /// for the life of the process, as the broker does.
    ///
    /// # Errors
    /// When a transport is already registered: a second one would leave
    /// the choice between them to registration order.
    pub fn with_forward_transport(
        self,
        transport: Arc<dyn crate::ForwardTransport>,
    ) -> Result<Self, String> {
        self.forward_transport
            .set(transport)
            .map_err(|_| "a forward transport is already registered".to_owned())?;
        Ok(self)
    }

    /// Mount one more HTTP surface (`/q`, `/x`, or below `/x`). A prefix
    /// outside those, or one that overlaps a surface already mounted, is an
    /// error the caller is expected to make fatal: a surface that could
    /// shadow a spec resource would make conformance a function of
    /// deployment configuration, and two surfaces on one prefix would leave
    /// the winner to route-matching order. Call before the state is shared.
    pub fn with_surface(mut self, s: Box<dyn crate::ApiSurface>) -> Result<Self, String> {
        crate::surface::check_prefix(s.prefix())?;
        if let Some(clash) = self
            .surfaces
            .iter()
            .find(|m| crate::surface::overlaps(m.prefix(), s.prefix()))
        {
            return Err(format!(
                "api surface {:?} claims {:?}, already served by {:?} at {:?}",
                s.name(),
                s.prefix(),
                clash.name(),
                clash.prefix()
            ));
        }
        match Arc::get_mut(&mut self.surfaces) {
            Some(v) => v.push(s),
            None => return Err("api surfaces already shared; register before serving".into()),
        }
        Ok(self)
    }

    /// Replace the mounted surfaces with a deployment's own selection —
    /// what a binary reads out of its configuration, rather than what the
    /// default mounting put there. Same prefix rules as `with_surface`, and
    /// a selection may leave admin out: `/q` is then not served at all.
    pub fn with_surfaces(mut self, list: Vec<Box<dyn crate::ApiSurface>>) -> Result<Self, String> {
        self.surfaces = Arc::new(Vec::new());
        for s in list {
            self = self.with_surface(s)?;
        }
        Ok(self)
    }

    /// Serve one request through this broker's own router, in process.
    ///
    /// This is the seam a façade for another standard (SensorThings, OGC
    /// API, WFS, OData) is built on: the façade is an [`crate::ApiSurface`]
    /// under `/x/<standard>` that translates its own request into an NGSI-LD
    /// one and calls this. There is no second data path — the inner request
    /// takes the same route as one off the socket, so negotiation, the
    /// bounds wall, tenancy, the policy seam, history and notifications all
    /// apply exactly once and exactly as they do for an NGSI-LD client.
    ///
    /// `caller` is the outer request's headers, and the ones that decide
    /// WHICH data an operation runs against are copied into the inner
    /// request when it does not set them itself:
    ///
    /// - `NGSILD-Tenant` (6.3.14) — a façade that forgot it would answer
    ///   every caller out of the default tenant, so it is not left to the
    ///   façade to remember;
    /// - `NGSILD-Snapshot` (6.3.22) — for the same reason: a façade called
    ///   inside a snapshot request must not quietly serve live data;
    /// - `Link` (6.3.5) — the `@context` the caller supplied, so a term
    ///   means the same thing on both sides of the translation;
    /// - every header `ANTARES_POLICY_SUBJECT_HEADERS` names, so the policy
    ///   engine is asked about the caller rather than about the façade.
    ///
    /// All values of a copied header are carried, never just the first: a
    /// repeated `NGSILD-Tenant` is `BadRequestData` (6.3.14), and a façade
    /// must not be the place where a repeat is laundered into a single valid
    /// value.
    ///
    /// `&self` on purpose — an inner call runs while the outer handler is
    /// suspended on it, and the router clone is an `Arc` bump over the same
    /// state. The router itself is built once per state, on the first call:
    /// building one costs about 1.5 ms, which no façade should pay per
    /// request. After that first call the state counts as shared, so
    /// `with_surface` and the other builders refuse — which is the rule
    /// they already state.
    pub async fn call(
        &self,
        caller: &axum::http::HeaderMap,
        req: axum::http::Request<axum::body::Body>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        // A façade route that translates into a request its own surface
        // serves would call itself for as long as the stack lasts, and
        // every frame builds a router. The chain is counted per task, so a
        // façade over a façade is served and a loop is not.
        let depth = in_process_depth();
        if depth >= crate::bounds::MAX_IN_PROCESS_CALL_DEPTH {
            return crate::negotiate::ApiError::from(antares_model::NgsiError::InternalError(
                format!(
                    "in-process call depth exceeded {}",
                    crate::bounds::MAX_IN_PROCESS_CALL_DEPTH
                ),
            ))
            .into_response();
        }
        let router = self.inbound.get_or_init(|| {
            // Every layer of a built router captured an `AppState` clone, so
            // the memo owns states. The clone it is built from must NOT be
            // able to reach THIS cell: a state that could would hold itself
            // alive for the life of the process and pin its store handle
            // with it — a file store would keep its lock after the host
            // dropped everything. A fresh cell means the memo of a nested
            // façade call hangs off this one and dies with it.
            let mut inner = self.clone();
            inner.inbound = Arc::new(std::sync::OnceLock::new());
            crate::router(inner)
        });
        let (mut parts, body) = req.into_parts();
        for name in &PROPAGATED {
            if parts.headers.contains_key(name) {
                continue;
            }
            for v in caller.get_all(name) {
                parts.headers.append(name.clone(), v.clone());
            }
        }
        for name in crate::policy::SUBJECT_HEADERS.iter() {
            let Ok(name) = axum::http::HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            if parts.headers.contains_key(&name) {
                continue;
            }
            for v in caller.get_all(&name) {
                parts.headers.append(name.clone(), v.clone());
            }
        }
        let req = axum::http::Request::from_parts(parts, body);
        match INPROCESS_DEPTH
            .scope(
                depth.saturating_add(1),
                tower::ServiceExt::oneshot(router.clone(), req),
            )
            .await
        {
            Ok(r) => r,
            // `Router`'s error is `Infallible`; the arm stays honest rather
            // than unwrapping (the workspace denies unwrap outside tests).
            Err(_) => crate::negotiate::ApiError::from(antares_model::NgsiError::InternalError(
                "the in-process router failed".into(),
            ))
            .into_response(),
        }
    }

    /// [`AppState::call`] on a task of its own, at the caller's in-process
    /// depth. A chain of calls each awaiting the next polls every frame
    /// inside the one before it, and a few federation handlers deep that
    /// is more stack than a worker thread has; on its own task each frame
    /// is polled from the scheduler, as a request over HTTP is. Dropping
    /// the returned future (a forward's timeout) aborts the task.
    ///
    /// The new task inherits no view: the call runs through `view` when one
    /// is given ([`crate::policy::through_view`]), so the engine decides a
    /// forward under a grant's view as a request through that view,
    /// and never by the view of the request that triggered the forward.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn call_on_task(
        &self,
        view: Option<&str>,
        caller: axum::http::HeaderMap,
        req: axum::http::Request<axum::body::Body>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        /// Aborts the task when the forward waiting on it is dropped.
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let st = self.clone();
        let view = view.map(str::to_owned);
        let task = tokio::spawn(INPROCESS_DEPTH.scope(in_process_depth(), async move {
            match view {
                Some(id) => crate::policy::through_view(&id, st.call(&caller, req)).await,
                None => st.call(&caller, req).await,
            }
        }));
        let _abort = AbortOnDrop(task.abort_handle());
        task.await.unwrap_or_else(|_| {
            crate::negotiate::ApiError::from(antares_model::NgsiError::InternalError(
                "the in-process call failed".into(),
            ))
            .into_response()
        })
    }

    /// Temporal auto-recording happens synchronously in the write path in
    /// EVERY bus mode (read-your-writes) — but only when the loaded
    /// temporal driver actually records anything.
    pub fn record_locally(&self) -> bool {
        self.temporal.supported()
    }

    /// Fire the subscription-sync hook for one written row. `kind` decides
    /// what the mirror does with it: a Subscription is indexed as a document,
    /// a Context Source Registration Subscription only wakes the interval
    /// sweep (5.11.7) — it is matched against registrations, not entities.
    ///
    /// On the bus the write waits, up to [`MIRROR_SYNC_WAIT`], for the mirror
    /// bucket to hold the row: answered first, a Subscription could reach
    /// the matcher pods after a change the client wrote right after the 201,
    /// and that change then notified nobody. A bus that does not answer in
    /// time leaves the sync to its own retries, as before.
    pub(crate) async fn sub_changed(
        &self,
        tenant: &antares_model::TenantId,
        kind: antares_store::Kind,
        id: &str,
        doc: Option<&serde_json::Value>,
    ) {
        let Some(h) = &self.sub_sync else { return };
        mirrored(h(tenant, kind, id, doc)).await;
    }

    /// 5.2.34: stamp the per-registration cooldown locally AND on the other
    /// api pods (no-op half in local mode). Keyed per tenant — the id alone
    /// is client-chosen per tenant (5.5.10) and must not gate a neighbour.
    pub(crate) fn reg_cooldown_stamp(
        &self,
        tenant: &antares_model::TenantId,
        reg_id: &str,
        ok: bool,
    ) {
        let key = crate::egress::reg_key(tenant.as_str(), reg_id);
        self.egress.reg_record(&key, ok);
        if let Some(h) = &self.reg_fail_sync {
            // the broadcast carries the COMPOSED key; receiving pods stamp it
            // verbatim, so their lookups agree without re-deriving anything
            h(&key, ok);
        }
    }

    /// Fire the registration-delta hook. The write awaits the answer with
    /// [`mirrored`] before it responds, outside the registration write lock:
    /// answered first, the client's next request could reach an api pod that
    /// did not know the registration, and a Retrieve Entity was then a 404
    /// where the single source should have been asked.
    pub(crate) fn reg_changed(
        &self,
        tenant: &antares_model::TenantId,
        id: &str,
        doc: Option<&serde_json::Value>,
    ) -> MirrorSync {
        self.reg_sync.as_ref().and_then(|h| h(tenant, id, doc))
    }
}

/// Outbound timeouts stretch 10× under a sanitizer: the one switch, kept by
/// the crate whose clients every outbound request uses.
pub use antares_jsonld::slow_factor;

/// The ONE outbound-client construction for this crate (timeouts at
/// construction). Title-case headers are an http1 knob and timeouts are
/// client-level knobs — both native-only; the browser's fetch supplies its
/// own transport on wasm32.
fn outbound_client(
    builder: reqwest::ClientBuilder,
    total: std::time::Duration,
) -> antares_jsonld::HttpClient {
    let b = antares_jsonld::with_timeouts(
        builder,
        std::time::Duration::from_secs(slow_factor().saturating_mul(2)),
        total,
    );
    // the suite's notification receiver asserts header names
    // case-sensitively ("Link", "X-Additional-Key")
    #[cfg(not(target_arch = "wasm32"))]
    let b = b.http1_title_case_headers();
    // reqwest fails to build only when the process cannot initialise its TLS
    // backend: no outbound request of any kind can be made after that
    #[allow(clippy::expect_used)]
    let c = b.build().expect("http client");
    antares_jsonld::wrap_client(c)
}

/// 5.13.1: an @context this broker HOSTS (Hosted or ImplicitlyCreated) is
/// identified by its stored row, never by the URL's shape — a peer broker or
/// an attacker can serve a document under the same resource path, and such a
/// URL is external to us (a Cached entry). The row records the URL it was
/// minted under, so that is what decides: a URL whose trailing segment names
/// a stored row but whose origin is somebody else's names a document this
/// broker does not host, and the stored row — another Tenant's, as often as
/// not — must not be read, counted or rewritten for it. Returns the local
/// row id when the URL is the one the row was minted under.
async fn hosted_row(
    store: &dyn CurrentStateDriver,
    tenant: Option<&antares_model::TenantId>,
    url: &str,
) -> Option<(String, serde_json::Value)> {
    let (_, seg) = url.rsplit_once("/ngsi-ld/v1/jsonldContexts/")?;
    let seg = seg.split(['?', '#']).next().unwrap_or(seg);
    if seg.is_empty() || seg.contains('/') {
        return None;
    }
    let row = store
        .context_get(tenant, seg)
        .await
        .ok()
        .flatten()
        .filter(|row| row["url"].as_str() == Some(url))?;
    Some((seg.to_owned(), row))
}

async fn hosted_row_id(
    store: &dyn CurrentStateDriver,
    tenant: Option<&antares_model::TenantId>,
    url: &str,
) -> Option<String> {
    hosted_row(store, tenant, url).await.map(|(id, _)| id)
}

/// Server-managed timestamp, ISO 8601 UTC with milliseconds.
pub fn now_iso() -> String {
    time::OffsetDateTime::now_utc().to_utc_millis()
}

#[cfg(test)]
mod jsonld_context_locality_5_13 {
    use super::*;

    /// Serve one @context document under `path` on a loopback port, counting
    /// fetches (the negative half: a warm copy must NOT be refetched).
    fn context_server(path: &str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = fetches.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = r#"{"@context":{"peerTemp":"http://example.org/peerTemp"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                use std::io::{Read, Write};
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}{path}"), fetches)
    }

    fn fetch_count(c: &Arc<std::sync::atomic::AtomicUsize>) -> usize {
        c.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 5.13.1: a Cached @context is one this broker fetched from elsewhere.
    /// Which URLs this broker HOSTS is a property of the stored rows, not of
    /// the URL path, so a peer's @context served under the same resource path
    /// is persisted as Cached and never mistaken for a row deleted through
    /// another instance (5.13.5.4).
    #[tokio::test]
    async fn a_peer_context_url_under_the_local_path_is_cached() {
        let st = AppState::new("me".into());
        let (url, fetches) = context_server("/ngsi-ld/v1/jsonldContexts/peer-ctx");
        let user = serde_json::json!(url);
        st.loader.resolve(&user).await.expect("resolve");
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, url.as_bytes()).to_string();
        let row = st
            .store
            .context_get(None, &id)
            .await
            .expect("store")
            .expect("the fetched @context is persisted as a Cached row");
        assert_eq!(row["kind"], "Cached");
        assert_eq!(row["url"], serde_json::json!(url));
        st.loader.resolve(&user).await.expect("resolve again");
        assert_eq!(
            fetch_count(&fetches),
            1,
            "a warm, still-existing @context must not be refetched"
        );
        assert_eq!(
            st.store
                .context_get(None, &id)
                .await
                .expect("store")
                .expect("row")["numberOfHits"],
            serde_json::json!(2),
            "both counted uses land on the shared row (5.13.3.5)"
        );
    }

    /// the default Tenant's Hosted @context is not fetched for
    /// another Tenant through the broker's own (tenant-less) serve URL.
    #[tokio::test]
    async fn a_default_tenant_context_is_not_fetched_for_another_tenant() {
        let st = AppState::new("me".into());
        let owner = antares_model::TenantId::default();
        let (url, fetches) = context_server("/ngsi-ld/v1/jsonldContexts/local-d");
        st.store
            .context_put(
                Some(&owner),
                "local-d",
                serde_json::json!({
                    "url": url, "localId": "local-d", "kind": "Hosted",
                    "owner": owner.as_str(), "createdAt": now_iso(),
                    "body": {"@context": {"peerTemp": "http://example.org/peerTemp"}},
                }),
            )
            .await
            .expect("seed hosted row");
        let beta = antares_model::TenantId::new("beta").expect("tenant");
        let user = serde_json::json!(url);
        for _ in 0..2 {
            let e = st.loader.resolve_for(&beta, &user).await;
            assert!(
                matches!(e, Err(antares_model::NgsiError::LdContextNotAvailable(_))),
                "{e:?}"
            );
        }
        assert_eq!(fetch_count(&fetches), 0, "never fetched over HTTP");
        st.loader
            .resolve_for(&owner, &user)
            .await
            .expect("owner resolves");
    }

    /// a Cached @context serves every Tenant, so a named Tenant
    /// may neither delete nor reload it; the default Tenant may.
    #[tokio::test]
    async fn only_the_default_tenant_deletes_a_cached_context() {
        let st = AppState::new("me".into());
        let (url, _) = context_server("/shared.jsonld");
        let alpha = antares_model::TenantId::new("alpha").expect("tenant");
        st.loader
            .resolve_for(&alpha, &serde_json::json!(url))
            .await
            .expect("cached");
        let path = format!(
            "/ngsi-ld/v1/jsonldContexts/{}",
            url.replace(':', "%3A").replace('/', "%2F")
        );
        let send = |method: &str, uri: String, tenant: Option<&str>| {
            let mut b = axum::http::Request::builder().method(method).uri(uri);
            if let Some(t) = tenant {
                b = b.header("NGSILD-Tenant", t);
            }
            let req = b.body(axum::body::Body::empty()).expect("request");
            tower::ServiceExt::oneshot(crate::router(st.clone()), req)
        };
        for uri in [path.clone(), format!("{path}?reload=true")] {
            let refused = send("DELETE", uri, Some("beta")).await.expect("response");
            assert_eq!(refused.status(), axum::http::StatusCode::FORBIDDEN);
        }
        let details = send("GET", format!("{path}?details=true"), None)
            .await
            .expect("response");
        assert_eq!(
            details.status(),
            axum::http::StatusCode::OK,
            "the row is kept"
        );
        let deleted = send("DELETE", path, None).await.expect("response");
        assert_eq!(deleted.status(), axum::http::StatusCode::NO_CONTENT);
    }

    /// a Tenant purge drops its Hosted @context from the loader
    /// too, so the name recreated is not served the old term mappings.
    #[tokio::test]
    async fn a_purged_tenants_hosted_context_resolves_no_more() {
        let st = AppState::new("me".into());
        let t = antares_model::TenantId::new("purgectx").expect("tenant");
        let (url, fetches) = context_server("/ngsi-ld/v1/jsonldContexts/local-p");
        st.store
            .context_put(
                Some(&t),
                "local-p",
                serde_json::json!({
                    "url": url, "localId": "local-p", "kind": "Hosted",
                    "owner": t.as_str(), "createdAt": now_iso(),
                    "body": {"@context": {"peerTemp": "http://example.org/peerTemp"}},
                }),
            )
            .await
            .expect("seed hosted row");
        let user = serde_json::json!(url);
        st.loader
            .resolve_for(&t, &user)
            .await
            .expect("owner resolves");
        let req = |m: &str, uri: &str, body: &str| {
            axum::http::Request::builder()
                .method(m)
                .uri(uri)
                .header("NGSILD-Tenant", "purgectx")
                .header("Content-Type", "application/json")
                .header("Content-Length", body.len())
                .body(axum::body::Body::from(body.to_owned()))
                .expect("request")
        };
        let entity = r#"{"id": "urn:ngsi-ld:Room:p", "type": "Room"}"#;
        let made = tower::ServiceExt::oneshot(
            crate::router(st.clone()),
            req("POST", "/ngsi-ld/v1/entities", entity),
        )
        .await
        .expect("response");
        assert_eq!(made.status(), axum::http::StatusCode::CREATED);
        let purged = tower::ServiceExt::oneshot(
            crate::router(st.clone()),
            req("DELETE", "/q/tenants/purgectx", ""),
        )
        .await
        .expect("response");
        assert_eq!(purged.status(), axum::http::StatusCode::NO_CONTENT);
        // the purge released the loader's entry for the row while it still
        // listed it; run after the store purge it listed nothing
        assert!(st.loader.usage_get(&url).await.is_none());
        assert_eq!(fetch_count(&fetches), 0);
    }

    /// 5.13.3.5 counts uses of an @context this broker hosts on its own
    /// stored row — no second, Cached copy of the same document, and no
    /// fetch of its URL: the row holds the document (5.13.1 "Hosted").
    #[tokio::test]
    async fn a_hosted_context_is_counted_on_its_own_row() {
        let st = AppState::new("me".into());
        let owner = antares_model::TenantId::default();
        let (url, fetches) = context_server("/ngsi-ld/v1/jsonldContexts/local-1");
        // no `owner` member: a row written before it existed belongs to the
        // default Tenant, which is the one resolving below
        st.store
            .context_put(
                Some(&owner),
                "local-1",
                serde_json::json!({
                    "url": url,
                    "localId": "local-1",
                    "kind": "Hosted",
                    "createdAt": now_iso(),
                    "body": {"@context": {"peerTemp": "http://example.org/peerTemp"}},
                }),
            )
            .await
            .expect("seed hosted row");
        let user = serde_json::json!(url);
        st.loader.resolve_for(&owner, &user).await.expect("resolve");
        st.loader
            .resolve_for(&owner, &user)
            .await
            .expect("resolve again");
        let cached = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, url.as_bytes()).to_string();
        assert!(
            st.store
                .context_get(None, &cached)
                .await
                .expect("store")
                .is_none(),
            "a hosted @context must not be duplicated as a Cached row"
        );
        assert_eq!(
            st.store
                .context_get(Some(&owner), "local-1")
                .await
                .expect("store")
                .expect("row")["numberOfHits"],
            serde_json::json!(2)
        );
        assert_eq!(
            fetch_count(&fetches),
            0,
            "a hosted @context is read from its row, never fetched over the network"
        );
    }

    /// 5.13.1: what this broker HOSTS comes from its own store, not from the
    /// network. The in-process copy is a cache, and a miss — a restart (only
    /// `Cached` rows are preloaded) or an eviction from the bounded document
    /// cache — must not turn into an outbound GET of a URL a client chose:
    /// the URL is minted from the request's `Host` header when
    /// `ANTARES_PUBLIC_URL` is unset, so a spoofed one would send the broker
    /// to the spoofer for the term mappings that expand that Tenant's
    /// payloads. 5.5.10 still holds through the store: the row's owner is
    /// the only Tenant it resolves for.
    #[tokio::test]
    async fn a_hosted_context_resolves_from_the_store_after_its_copy_is_gone() {
        let st = AppState::new("me".into());
        let alpha = antares_model::TenantId::new("alpha").expect("tenant");
        let beta = antares_model::TenantId::new("beta").expect("tenant");
        // a dead port: anything resolved can only have come from the row
        let url = "http://127.0.0.1:9/ngsi-ld/v1/jsonldContexts/hosted-1";
        st.store
            .context_put(
                Some(&alpha),
                "hosted-1",
                serde_json::json!({
                    "url": url,
                    "localId": "hosted-1",
                    "kind": "Hosted",
                    "createdAt": now_iso(),
                    "owner": "alpha",
                    "body": {"@context": {"secret": "https://alpha.example/secret"}},
                }),
            )
            .await
            .expect("seed hosted row");
        let user = serde_json::json!(url);
        let ctx = st
            .loader
            .resolve_for(&alpha, &user)
            .await
            .expect("the owning Tenant resolves its stored @context");
        assert_eq!(ctx.expand_key("secret"), "https://alpha.example/secret");
        let err = st
            .loader
            .resolve_for(&beta, &user)
            .await
            .expect_err("another Tenant may not resolve it (5.5.10)");
        assert!(
            matches!(err, antares_model::NgsiError::LdContextNotAvailable(_)),
            "got {err:?}"
        );
    }

    /// 5.13.1 + 5.5.10: a stored @context with no `owner` member is not
    /// ownerless. `contexts.rs` `row_visible` reads a row written before that
    /// member existed as the DEFAULT Tenant's — it is listed, served and
    /// deleted through that Tenant alone — so resolving one must answer the
    /// same way. Read as "belongs to no Tenant" it would expand every other
    /// Tenant's payloads with the default Tenant's private term mappings.
    #[tokio::test]
    async fn a_stored_context_without_an_owner_belongs_to_the_default_tenant() {
        let st = AppState::new("me".into());
        let default = antares_model::TenantId::new("default").expect("tenant");
        let other = antares_model::TenantId::new("beta").expect("tenant");
        let url = "http://127.0.0.1:9/ngsi-ld/v1/jsonldContexts/legacy-1";
        st.store
            .context_put(
                Some(&default),
                "legacy-1",
                serde_json::json!({
                    "url": url,
                    "localId": "legacy-1",
                    "kind": "Hosted",
                    "createdAt": now_iso(),
                    "body": {"@context": {"legacy": "https://legacy.example/term"}},
                }),
            )
            .await
            .expect("seed a row from before the owner member");
        let user = serde_json::json!(url);
        let ctx = st
            .loader
            .resolve_for(&default, &user)
            .await
            .expect("the Tenant the row belongs to resolves it");
        assert_eq!(ctx.expand_key("legacy"), "https://legacy.example/term");
        let err = st
            .loader
            .resolve_for(&other, &user)
            .await
            .expect_err("no other Tenant may resolve it (5.5.10)");
        assert!(
            matches!(err, antares_model::NgsiError::LdContextNotAvailable(_)),
            "got {err:?}"
        );
    }

    /// 5.13.1 again, with the local id of a row that exists: what this broker
    /// hosts is the row MINTED under that URL, so a document served from
    /// somewhere else under the same resource path — with the local id of a
    /// Hosted @context another Tenant added — is external. It becomes a
    /// Cached row of its own, and the Tenant's row is neither read for its
    /// mappings nor counted against.
    #[tokio::test]
    async fn a_peer_url_reusing_a_stored_local_id_leaves_that_row_alone() {
        let st = AppState::new("me".into());
        let (url, _) = context_server("/ngsi-ld/v1/jsonldContexts/alpha-1");
        let row = serde_json::json!({
            "url": "https://broker.example/ngsi-ld/v1/jsonldContexts/alpha-1",
            "localId": "alpha-1",
            "kind": "Hosted",
            "createdAt": now_iso(),
            "owner": "alpha",
            "body": {"@context": {"a": "http://example.org/a"}},
        });
        let alpha = antares_model::TenantId::new("alpha").expect("tenant");
        st.store
            .context_put(Some(&alpha), "alpha-1", row.clone())
            .await
            .expect("seed hosted row");
        st.loader
            .resolve_for(&antares_model::TenantId::default(), &serde_json::json!(url))
            .await
            .expect("resolve");
        assert_eq!(
            st.store
                .context_get(Some(&alpha), "alpha-1")
                .await
                .expect("store")
                .expect("row"),
            row,
            "another Tenant's row must be untouched by a peer URL"
        );
        let cached = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, url.as_bytes()).to_string();
        assert_eq!(
            st.store
                .context_get(None, &cached)
                .await
                .expect("store")
                .expect("row")["kind"],
            serde_json::json!("Cached"),
            "the fetched document is this broker's Cached copy (5.13.1)"
        );
    }
}

#[cfg(all(test, feature = "test-kit"))]
mod clone_cost {
    use super::*;

    /// every middleware layer and extractor of a request clones the
    /// state; a clone copies no String, no client and no handle.
    #[test]
    fn a_clone_shares_the_per_process_part() {
        let a = AppState::new("antares-test".into());
        let b = a.clone();
        assert!(std::ptr::eq(&a.http, &b.http), "the HTTP client is copied");
        assert!(std::ptr::eq(&a.fed_http, &b.fed_http));
        assert!(std::ptr::eq(a.public_url.as_ptr(), b.public_url.as_ptr()));
        assert!(std::ptr::eq(a.store_name.as_ptr(), b.store_name.as_ptr()));
    }

    /// A setting written before serving is the writer's own: a state cloned
    /// earlier keeps what it had, as it did when every field was copied.
    #[test]
    fn a_write_after_a_clone_is_not_seen_by_the_clone() {
        let a = AppState::new("antares-test".into());
        let mut c = a.clone();
        c.max_limit = 7;
        assert_eq!((a.max_limit, c.max_limit), (1000, 7));
        assert!(!std::ptr::eq(&a.http, &c.http));
    }

    /// a setting written after an in-process call reaches the
    /// next call; the memoised router of the clone was built over the old
    /// settings and answered `limit=5` as if `max_limit` were still 1000.
    #[tokio::test]
    async fn a_write_after_a_call_reaches_the_next_call() {
        let call = |st: &AppState| {
            let req = axum::http::Request::get("/ngsi-ld/v1/entities?type=T&limit=5")
                .body(axum::body::Body::empty())
                .expect("request");
            let st = st.clone();
            async move { st.call(&axum::http::HeaderMap::new(), req).await.status() }
        };
        let a = AppState::new("antares-test".into());
        assert_eq!(call(&a).await, axum::http::StatusCode::OK);
        let mut c = a.clone();
        c.max_limit = 1;
        assert_eq!(call(&c).await, axum::http::StatusCode::FORBIDDEN);
    }
}

/// What a mirror sync hook answers: a receiver that fires once the bus holds
/// the row, `None` when there is nothing to wait for.
pub type MirrorSync = Option<tokio::sync::oneshot::Receiver<()>>;

/// How long a Subscription or Registration write waits for the bus to hold it
/// ([`mirrored`]). A put answers in milliseconds; the bound only matters while
/// the bus is unreachable.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MIRROR_SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait, up to [`MIRROR_SYNC_WAIT`], for a sync hook's row to reach the bus.
/// A sync that gave up ends the wait; one that is late goes on by itself.
pub(crate) async fn mirrored(synced: MirrorSync) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(synced) = synced {
        let _ = tokio::time::timeout(MIRROR_SYNC_WAIT, synced).await;
    }
    #[cfg(target_arch = "wasm32")]
    drop(synced);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod mirror_sync_wait {
    use super::*;
    use std::time::{Duration, Instant};

    /// A Subscription write returns once the bus mirror holds the row, so a
    /// change the client writes after the 201 cannot reach a matcher pod
    /// ahead of the Subscription; a sync that gave up ends the wait at once.
    #[tokio::test]
    async fn a_subscription_write_waits_for_the_mirror_to_hold_it() {
        let tenant = antares_model::TenantId::default();
        let mut st = AppState::new("antares".into());
        st.sub_sync = Some(Arc::new(|_, _, _, _| {
            let (landed, synced) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = landed.send(());
            });
            Some(synced)
        }));
        let t = Instant::now();
        st.sub_changed(&tenant, antares_store::Kind::Subscription, "urn:x:1", None)
            .await;
        assert!(
            t.elapsed() >= Duration::from_millis(300),
            "answered before the mirror held the row"
        );

        st.sub_sync = Some(Arc::new(|_, _, _, _| {
            let (_gave_up, synced) = tokio::sync::oneshot::channel::<()>();
            Some(synced)
        }));
        let t = Instant::now();
        st.sub_changed(&tenant, antares_store::Kind::Subscription, "urn:x:1", None)
            .await;
        assert!(
            t.elapsed() < MIRROR_SYNC_WAIT,
            "a sync that gave up held the write for the whole bound"
        );
    }

    /// The same for a Registration: create, update and delete each answer
    /// once the bus holds the change, so the client's next request finds
    /// every api pod told of it.
    #[tokio::test]
    async fn a_registration_write_waits_for_the_bus_to_hold_it() {
        use tower::ServiceExt;
        let mut st = AppState::new("antares".into());
        st.reg_sync = Some(Arc::new(|_, _, _| {
            let (landed, synced) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = landed.send(());
            });
            Some(synced)
        }));
        let reg = serde_json::json!({
            "id": "urn:ngsi-ld:ContextSourceRegistration:wait",
            "type": "ContextSourceRegistration",
            "information": [{"entities": [{"type": "Vehicle"}]}],
            "endpoint": "http://csr.example.test"
        });
        let one = "/ngsi-ld/v1/csourceRegistrations/urn:ngsi-ld:ContextSourceRegistration:wait";
        for (method, uri, body, status) in [
            (
                "POST",
                "/ngsi-ld/v1/csourceRegistrations",
                reg.to_string(),
                201,
            ),
            (
                "PATCH",
                one,
                r#"{"endpoint":"http://b.example.test"}"#.into(),
                204,
            ),
            ("DELETE", one, String::new(), 204),
        ] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Content-Length", body.len())
                .body(axum::body::Body::from(body))
                .expect("request");
            let t = Instant::now();
            let res = crate::router(st.clone())
                .oneshot(req)
                .await
                .expect("response");
            assert_eq!(res.status().as_u16(), status, "{method}");
            assert!(
                t.elapsed() >= Duration::from_millis(300),
                "{method} answered before the bus held the change"
            );
        }
    }
}
