// SPDX-License-Identifier: EUPL-1.2
//! Remote @context loading and caching (feature `fetch`); the pinned core
//! contexts it serves first live in `pinned`.

use crate::context::Context;
use crate::pinned::{
    check_depth, check_url_count, core_context, is_pinned, merge_context_value,
    merge_document_object, pinned, CORE_CONTEXT, MAX_CONTEXT_BYTES,
};
use antares_model::datetime::DateTimeExt;
use antares_model::{NgsiError, TenantId};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
// std Instant panics on wasm32; web-time is the std re-export
// natively and performance.now() in the browser.
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;
// moka's clock panics on wasm32 (std Instant); the browser build swaps
// in the FIFO minicache behind the same call surface.
#[cfg(target_arch = "wasm32")]
use crate::minicache::Cache as BoundedCache;
#[cfg(not(target_arch = "wasm32"))]
use moka::sync::Cache as BoundedCache;

/// Usage bookkeeping for one externally-referenced @context URL (5.13.3.5:
/// localId, createdAt, numberOfHits, lastUsage of "Cached" entries).
#[derive(Clone, Debug)]
pub struct CtxUsage {
    /// The @context URL as the client referenced it.
    pub url: String,
    /// Broker-generated `localId` for the Cached entry.
    pub local_id: String,
    /// First reference (`createdAt`).
    pub created_at: String,
    /// Most recent reference (`lastUsage`).
    pub last_usage: String,
    /// Number of references (`numberOfHits`).
    pub hits: u64,
}

/// Name resolution runs before the HTTP client exists, so none of its
/// timeouts cover it: an unresponsive resolver would hold the request path
/// open indefinitely. A lookup that does not answer within this bound is a
/// DENIAL — the policy never passes a destination it could not check.
const DNS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Outbound deadlines stretch 10× when the test binary runs under a
/// sanitizer (ANTARES_TEST_SANITIZER, set by the strict workflow):
/// ThreadSanitizer slows every thread, and hundreds of tests sharing one
/// runner pushed loopback fetches past their limits. Production is 1.
/// Read once per process: it is asked on every delivery and every check.
pub fn slow_factor() -> u64 {
    static FACTOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FACTOR.get_or_init(|| {
        if std::env::var_os("ANTARES_TEST_SANITIZER").is_some() {
            10
        } else {
            1
        }
    })
}

/// `ANTARES_CONTEXT_RESOLVE_TIMEOUT_MS`: a positive integer of
/// milliseconds, else 30 000. Each fetch already has its own 10 s bound,
/// but one resolution may make `MAX_CONTEXT_URLS` of them one after the
/// other, each after waiting for a permit, so without a bound of its own a
/// client-chosen @context tree holds its request for minutes.
fn resolve_deadline_from(env: Option<&str>) -> std::time::Duration {
    let ms = env
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(30_000);
    std::time::Duration::from_millis(ms.saturating_mul(slow_factor()))
}

/// Egress policy hook for @context fetches: scheme allowlist is
/// enforced in `fetch`; this adds the private-range deny (loopback,
/// RFC 1918, link-local incl. the 169.254.169.254 metadata range, ULA).
/// Private egress is ALLOWED by default (notifications must reach private
/// nets out of the box — dev boxes, compose stacks and the ETSI/IOP mocks
/// all live there); `ANTARES_EGRESS_ALLOW_PRIVATE=false`
/// turns the deny on for internet-exposed deployments.
/// The DNS-pinning resolver and redirect cap that enforce it on the wire
/// are `PolicyResolver` / `client_builder` below.
/// `ANTARES_EGRESS_PRIVATE_HOSTS` names the in-cluster peers a deployment
/// that denies private egress still reaches.
#[derive(Clone, Copy, Debug)]
pub struct EgressPolicy {
    /// Whether fetches to private/loopback/link-local ranges are allowed.
    pub allow_private: bool,
    /// Host names (lower case, no trailing dot) that may resolve to a
    /// private address although `allow_private` is false. Never loopback,
    /// `0.0.0.0/8` or instance metadata, and never an address literal.
    pub private_hosts: &'static [String],
}

/// Programmatic stand-in for `ANTARES_EGRESS_ALLOW_PRIVATE` — wasm32 has
/// NO process environment (`std::env::var` always errs there), so the
/// browser/Node embedder sets this before constructing the broker.
static ALLOW_PRIVATE_OVERRIDE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Grant egress to private/loopback ranges for policies created AFTER this
/// call. The wasm constructor path — wasm32 has no process environment — and
/// the way a test grants itself loopback: an atomic store is the same switch
/// as the environment variable with no write a concurrent reader can land in
/// the middle of. Native deployments use `ANTARES_EGRESS_ALLOW_PRIVATE`.
pub fn allow_private_egress(v: bool) {
    ALLOW_PRIVATE_OVERRIDE.store(v, std::sync::atomic::Ordering::Relaxed);
}

impl EgressPolicy {
    /// Policy from `ANTARES_EGRESS_ALLOW_PRIVATE` or the programmatic
    /// override. One of several `from_env` constructors in the workspace
    /// (the notifier's retry policy is another): each reads its own keys for
    /// its own type, so the shared name is the convention, not a copy.
    pub fn from_env() -> Self {
        // read once per process: the list is a deployment's, not a request's
        static HOSTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        Self {
            allow_private: Self::allow_private_from(
                std::env::var("ANTARES_EGRESS_ALLOW_PRIVATE")
                    .ok()
                    .as_deref(),
            ) || ALLOW_PRIVATE_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed),
            private_hosts: HOSTS.get_or_init(|| {
                Self::private_hosts_from(
                    std::env::var("ANTARES_EGRESS_PRIVATE_HOSTS")
                        .ok()
                        .as_deref(),
                )
            }),
        }
    }

    /// `ANTARES_EGRESS_PRIVATE_HOSTS`: comma-separated host names, compared
    /// case-insensitively and without a trailing dot; empty members and
    /// spaces are dropped. An address literal is no name and is dropped too:
    /// an address is judged by its range alone.
    pub fn private_hosts_from(v: Option<&str>) -> Vec<String> {
        v.unwrap_or_default()
            .split(',')
            .map(Self::host_key)
            .filter(|h| {
                !h.is_empty()
                    && h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_err()
            })
            .collect()
    }

    /// A host name as the list holds it: trimmed, lower case, no trailing dot.
    fn host_key(host: &str) -> String {
        host.trim().trim_end_matches('.').to_ascii_lowercase()
    }

    /// Whether egress may dial `ip`, which `host` resolved to. Instance
    /// metadata never; a private address only with `allow_private`, or for a
    /// host the operator listed in `private_hosts`, and then never the local
    /// host itself (loopback, `0.0.0.0/8`): the broker's own ports are no
    /// peer, whatever name points there.
    pub fn admits(&self, host: &str, ip: std::net::IpAddr) -> bool {
        if Self::ip_is_metadata(ip) {
            return false;
        }
        if self.allow_private || !Self::ip_is_private(ip) {
            return true;
        }
        let key = Self::host_key(host);
        key.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
            && self.private_hosts.contains(&key)
            && !Self::ip_is_local_host(ip)
    }

    /// The addresses that reach the host itself: IPv4 loopback and
    /// `0.0.0.0/8` (which a Linux stack routes to the local host), IPv6
    /// loopback and unspecified, in every IPv6 spelling of the IPv4 ones.
    pub fn ip_is_local_host(ip: std::net::IpAddr) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.octets()[0] == 0,
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || Self::embedded_v4(v6)
                        .is_some_and(|v4| Self::ip_is_local_host(std::net::IpAddr::V4(v4)))
            }
        }
    }

    /// Read the switch in the one grammar every `ANTARES_*` switch reads: a
    /// security control that only understands one spelling hands the
    /// operator the opposite of the intent when the value is `FALSE`, `off`
    /// or `no`, or carries stray whitespace. An empty value is the unset
    /// default.
    fn allow_private_from(v: Option<&str>) -> bool {
        // an unknown spelling denies: the broker refuses to start on one, a
        // library user reading this past that check gets the safe side
        antares_model::parse_switch("ANTARES_EGRESS_ALLOW_PRIVATE", v, true).unwrap_or(false)
    }

    /// The IPv4 destination an IPv6 address stands for. Four spellings
    /// reach one and the same host: `::ffff:a.b.c.d` (IPv4-mapped),
    /// `::a.b.c.d` (IPv4-compatible, RFC 4291), `64:ff9b::a.b.c.d` (the
    /// well-known NAT64 prefix, RFC 6052, which an IPv6-only deployment
    /// translates straight back to IPv4) and `2002:a.b.c.d::/48` (6to4,
    /// RFC 3056, where the two segments after the prefix ARE the IPv4
    /// address a 6to4 tunnel forwards to, whatever the rest of the address
    /// holds). Both classifiers below unwrap through this one function, so a
    /// range denied in one spelling is denied in every spelling.
    fn embedded_v4(v6: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
        let s = v6.segments();
        let v4 = |hi: u16, lo: u16| std::net::Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
        if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
            return Some(v4(s[6], s[7]));
        }
        if s[0] == 0x2002 {
            return Some(v4(s[1], s[2]));
        }
        v6.to_ipv4_mapped().or_else(|| v6.to_ipv4())
    }

    /// The cloud instance-metadata endpoints — the IPv4 link-local range
    /// (169.254.0.0/16, RFC 3927) shared by AWS, Azure, GCP and OCI,
    /// `100.100.100.200`, which sits in carrier-grade NAT rather than
    /// link-local, the IMDS-over-IPv6 ULA `fd00:ec2::254`, and every IPv6
    /// spelling of the IPv4 ones. Refused whatever `allow_private` says: no
    /// development box, compose stack or conformance mock lives there, so
    /// denying it costs nothing, while reaching it from a client-supplied
    /// @context URL or notification endpoint is the classic credential-theft
    /// SSRF.
    pub fn ip_is_metadata(ip: std::net::IpAddr) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => v4.is_link_local() || v4.octets() == [100, 100, 100, 200],
            std::net::IpAddr::V6(v6) => {
                v6.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254]
                    || Self::embedded_v4(v6)
                        .is_some_and(|v4| Self::ip_is_metadata(std::net::IpAddr::V4(v4)))
            }
        }
    }

    /// The ranges the private-egress deny covers. IPv4: loopback, RFC 1918,
    /// link-local, `0.0.0.0/8`, carrier-grade NAT, the IETF assignment and
    /// benchmarking blocks, and everything reserved above `240.0.0.0`.
    /// IPv6: loopback, unspecified, `fc00::/7` unique-local and `fe80::/10`
    /// link-local, with an embedded IPv4 destination judged as its IPv4
    /// self. Public because every client-supplied destination is judged by
    /// this one classifier — the @context fetch here and the MQTT endpoint
    /// in `antares-notifier` — so a range added to it cannot be missing from
    /// one of the bindings.
    pub fn ip_is_private(ip: std::net::IpAddr) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    // 0.0.0.0/8 "this network", which a Linux stack routes to
                    // the local host; subsumes the unspecified address
                    || o[0] == 0
                    // 100.64.0.0/10 carrier-grade NAT (RFC 6598), where a
                    // cloud provider's internal services live
                    || (o[0] == 100 && (64..128).contains(&o[1]))
                    // 192.0.0.0/24 IETF protocol assignments (RFC 6890)
                    || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                    // 198.18.0.0/15 benchmarking (RFC 2544)
                    || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                    // 240.0.0.0/4 reserved; subsumes the broadcast address
                    || o[0] >= 240
            }
            std::net::IpAddr::V6(v6) => {
                // an IPv4 destination in IPv6 spelling is the same host —
                // judge it as its IPv4 self, or ::ffff:127.0.0.1 and
                // 64:ff9b::a9fe:a9fe slip past the IPv6 checks
                if Self::embedded_v4(v6)
                    .is_some_and(|v4| Self::ip_is_private(std::net::IpAddr::V4(v4)))
                {
                    return true;
                }
                v6.is_loopback()
                    || v6.is_unspecified()
                    // fc00::/7 unique-local + fe80::/10 link-local
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        }
    }

    /// Judge one destination against the policy. The instance-metadata
    /// ranges are refused whatever the switch says; the private ranges are
    /// refused only under `allow_private: false`, which ADR-0010 makes the
    /// internet-facing posture rather than the default. A host given as a
    /// name is resolved once, and any private address in the answer denies
    /// the fetch.
    pub async fn check_host(&self, host: &str, port: u16) -> Result<(), String> {
        self.check_host_within(host, port, DNS_TIMEOUT.saturating_mul(slow_factor() as u32))
            .await
    }

    async fn check_host_within(
        &self,
        host: &str,
        port: u16,
        dns_timeout: std::time::Duration,
    ) -> Result<(), String> {
        // What this function can judge: a host given as a literal address,
        // in any spelling. A metadata address is refused before the
        // private-egress switch is consulted, so a deployment that allows
        // private egress (the default) cannot be steered at its own instance
        // credentials by IP. A host given as a NAME is only resolved here
        // when private egress is denied; with it allowed the name passes and
        // the verdict on what it resolves to belongs to the transport, which
        // judges the addresses it is about to dial: `PolicyResolver` for
        // every reqwest client, `checked_addr` for MQTT. Both drop a
        // metadata address whatever the switch says. A binding that dials
        // without such a filter is not covered by this check alone.
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
            if Self::ip_is_metadata(ip) {
                return Err(format!("egress to {ip} denied (instance metadata)"));
            }
        }
        if self.allow_private {
            return Ok(());
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Err(format!("egress to {host} denied (private range)"));
        }
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
            if Self::ip_is_private(ip) {
                return Err(format!("egress to {ip} denied (private range)"));
            }
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // The lookup runs under its own deadline and a lookup that does
            // not answer is a DENIAL: a destination the policy could not
            // check is never allowed through, and the request path never
            // waits on the resolver.
            let addrs = tokio::time::timeout(dns_timeout, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| format!("resolving {host}: timed out"))?
                .map_err(|e| format!("resolving {host}: {e}"))?;
            for a in addrs {
                if !self.admits(host, a.ip()) {
                    // The denial reaches the client verbatim in the RFC 7807
                    // `detail`; naming the resolved address would turn the
                    // request parameter into an internal-DNS oracle.
                    return Err(format!("egress to {host} denied (private range)"));
                }
            }
        }
        // wasm32: a page cannot resolve DNS — the browser does, and its
        // same-origin/CORS machinery is the egress boundary there.
        #[cfg(target_arch = "wasm32")]
        let _ = (port, dns_timeout);
        Ok(())
    }
}

/// axum handlers require `Send` futures and axum state requires
/// `Send + Sync`, but reqwest's wasm client and futures are neither — the
/// browser build is single-threaded, so `send_wrapper` bridges the gap
/// soundly (it still panics at runtime on any actual cross-thread use).
/// Natively these are the identity types.
#[cfg(not(target_arch = "wasm32"))]
pub type HttpClient = reqwest::Client;
#[cfg(target_arch = "wasm32")]
#[allow(missing_docs)] // documented on the native arm above
pub type HttpClient = send_wrapper::SendWrapper<reqwest::Client>;

/// Wrap a reqwest client as [`HttpClient`] (identity natively).
pub fn wrap_client(c: reqwest::Client) -> HttpClient {
    #[cfg(not(target_arch = "wasm32"))]
    {
        c
    }
    #[cfg(target_arch = "wasm32")]
    {
        send_wrapper::SendWrapper::new(c)
    }
}

/// Run one whole HTTP interaction (build → send → read body) as a unit
/// whose future is Send on every target. Native: the identity. The inputs
/// must move INTO the future and only Send data may come out.
#[cfg(not(target_arch = "wasm32"))]
pub fn http_interaction<F: std::future::Future>(fut: F) -> F {
    fut
}
#[cfg(target_arch = "wasm32")]
#[allow(missing_docs)] // documented on the native arm above
pub fn http_interaction<F: std::future::Future>(fut: F) -> send_wrapper::SendWrapper<F> {
    send_wrapper::SendWrapper::new(fut)
}

/// The recursion box for `merge_entry` — Send on every target: the only
/// un-Send piece (reqwest's wasm fetch) is already fenced inside
/// `http_interaction`, so the box itself can stay Send and the axum handler
/// futures above it keep their required Send bound.
type BoxFut<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Redirect cap: a fetch may not be bounced more than this many times.
/// Each hop is a fresh destination the policy has to clear, so the cap is what
/// keeps an open redirector from walking us into a private range.
pub const MAX_REDIRECTS: usize = 3;

/// DNS pinning. `check_host` resolves a name to decide whether egress is
/// allowed, but reqwest would resolve it *again* at connect time — a window in
/// which the answer can change (DNS rebinding). Installing the policy as the
/// client's resolver closes it: the addresses the connector dials are the ones
/// this filter passed, so the check and the connect see the same answer by
/// construction. Redirect hops go through it too.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct PolicyResolver(EgressPolicy);

#[cfg(not(target_arch = "wasm32"))]
impl reqwest::dns::Resolve for PolicyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.0;
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let kept: Vec<std::net::SocketAddr> =
                addrs.filter(|a| policy.admits(&host, a.ip())).collect();
            if kept.is_empty() {
                return Err(format!("egress to {host} denied (private range)").into());
            }
            Ok(Box::new(kept.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// One rustls crypto provider per process, installed before the first
/// client is built. reqwest is compiled provider-less (`rustls-no-provider`)
/// because its own `rustls` feature would pull aws-lc-rs beside ring, and a
/// provider-less client PANICS at build time with none installed. ring is
/// the workspace's only provider, so a second call here would be the same
/// choice; the result is discarded because another crate installing the same
/// provider first is success, not a conflict.
///
/// `client_builder` calls it, so every client this workspace builds is
/// covered. It is public because a DEPENDENCY can build a client too — the
/// OTLP exporter does, from inside `opentelemetry-http` — and a binary must
/// therefore install the provider before it wires anything up. The browser
/// owns TLS behind `fetch`, so on wasm32 this is a no-op by design.
#[cfg(not(target_arch = "wasm32"))]
pub fn install_crypto_provider() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        // rustls deprecates ring for its missing post-quantum key exchange;
        // the alternative is aws-lc-rs, whose C build stays out of the tree
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(target_arch = "wasm32")]
#[allow(missing_docs)] // documented on the native arm above
pub fn install_crypto_provider() {}

/// The one outbound-client constructor: every reqwest client in the
/// broker — @context fetches, notifications, federation forwards — is built
/// from this, so the policy cannot be forgotten at a call site. Timeouts stay
/// the caller's choice; the security-relevant settings do not.
///
/// `ANTARES_EXTRA_CA_FILE`: optional PEM bundle of ADDITIONAL trust anchors
/// (private CAs, corporate proxies — and servers that ship an incomplete
/// chain, as forge.etsi.org does). Verification itself is never
/// disableable; this only widens what it trusts, per deployment.
/// Read once per builder call — the wiring constructs clients at startup.
#[cfg(not(target_arch = "wasm32"))]
pub fn client_builder(policy: EgressPolicy) -> reqwest::ClientBuilder {
    policed_builder(policy, false)
}

/// [`client_builder`] for a client that sends POSTs (notifications,
/// snapshot pushes): it follows only the redirects that keep the method
/// and the body, 307 and 308. A 301, 302 or 303 would turn the POST into a
/// body-less GET, whose 2xx says nothing about the payload, so that answer
/// is handed back to the caller as it is, a non-2xx it books as a failure.
#[cfg(not(target_arch = "wasm32"))]
pub fn post_client_builder(policy: EgressPolicy) -> reqwest::ClientBuilder {
    policed_builder(policy, true)
}

#[cfg(not(target_arch = "wasm32"))]
fn policed_builder(policy: EgressPolicy, keep_method: bool) -> reqwest::ClientBuilder {
    // SSRF: `PolicyResolver` only fires for HOSTNAME targets — reqwest
    // dials IP-LITERAL URLs directly, so a `302 Location: http://169.254.169.254/`
    // would skip the egress check on every hop. The custom redirect policy
    // re-checks each hop's URL: an IP literal in a private range is refused,
    // hostnames still clear through the resolver at connect. Hop count capped.
    let allow_private = policy.allow_private;
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        // previous() includes the initial URL, so `> MAX_REDIRECTS` matches
        // Policy::limited(MAX_REDIRECTS): 1 initial request + MAX_REDIRECTS hops.
        if attempt.previous().len() > MAX_REDIRECTS {
            // same shape as Policy::limited: a redirect error, is_redirect()==true
            return attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"));
        }
        if keep_method
            && !matches!(
                attempt.status(),
                reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
            )
        {
            return attempt.stop();
        }
        // `Url` hands back an IPv6 host bracketed (`[::1]`), which
        // `IpAddr::from_str` rejects — trim as `check_host` does, or every
        // IPv6 literal hop skips the check.
        if let Ok(ip) = attempt
            .url()
            .host_str()
            .unwrap_or("")
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
        {
            if EgressPolicy::ip_is_metadata(ip)
                || (!allow_private && EgressPolicy::ip_is_private(ip))
            {
                // stop (don't follow) — the caller sees a non-2xx and fails the
                // fetch, but we never connected to the private target.
                return attempt.stop();
            }
        }
        attempt.follow()
    });
    install_crypto_provider();
    // No proxy from the environment (`HTTP_PROXY`, `HTTPS_PROXY`,
    // `ALL_PROXY`): a proxy resolves the TARGET name itself, so the
    // resolver above would only ever judge the proxy's name, and the DNS
    // pin, the private-range deny and the metadata deny would all be off
    // the path. A caller that adds `.proxy(..)` on top owns that choice,
    // and the proxy then has to enforce the same deny.
    let mut b = reqwest::Client::builder()
        .no_proxy()
        .redirect(redirect)
        .dns_resolver(std::sync::Arc::new(PolicyResolver(policy)));
    match extra_ca_certs(std::env::var("ANTARES_EXTRA_CA_FILE").ok().as_deref()) {
        Ok(certs) => {
            for c in certs {
                b = b.add_root_certificate(c);
            }
        }
        // the broker refused this at startup (`check_extra_ca_file`); a
        // file broken since then is reported, and widens nothing
        Err(e) => eprintln!("{e}"),
    }
    b
}

/// The certificates of `ANTARES_EXTRA_CA_FILE` (`path`), none when unset.
/// An unreadable file, or one holding no PEM certificate, is an error that
/// names the variable and the path.
#[cfg(not(target_arch = "wasm32"))]
fn extra_ca_certs(path: Option<&str>) -> Result<Vec<reqwest::Certificate>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let pem = std::fs::read(path)
        .map_err(|e| format!("ANTARES_EXTRA_CA_FILE {path}: unreadable ({e})"))?;
    match reqwest::Certificate::from_pem_bundle(&pem) {
        Ok(certs) if !certs.is_empty() => Ok(certs),
        Ok(_) => Err(format!(
            "ANTARES_EXTRA_CA_FILE {path}: holds no PEM certificate"
        )),
        Err(e) => Err(format!(
            "ANTARES_EXTRA_CA_FILE {path}: not a PEM bundle ({e})"
        )),
    }
}

/// `ANTARES_EXTRA_CA_FILE` read the way every outbound client reads it: the
/// broker calls this before it starts, so a bundle that cannot widen the
/// trust store fails the start like every other bad config value instead
/// of surfacing as failed TLS to every private-CA peer.
///
/// # Errors
/// The file is unreadable or holds no PEM certificate.
#[cfg(not(target_arch = "wasm32"))]
pub fn check_extra_ca_file() -> Result<(), String> {
    extra_ca_certs(std::env::var("ANTARES_EXTRA_CA_FILE").ok().as_deref()).map(|_| ())
}

/// wasm32: the browser owns TLS trust, redirects and name resolution —
/// reqwest's wasm `ClientBuilder` exposes none of those knobs, and the page's
/// CORS sandbox is the egress boundary. The policy still gates URLs via
/// `check_host` before any fetch.
#[cfg(target_arch = "wasm32")]
pub fn client_builder(_policy: EgressPolicy) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
}

/// wasm32: the browser owns TLS trust; there is no bundle to check.
#[cfg(target_arch = "wasm32")]
pub fn check_extra_ca_file() -> Result<(), String> {
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[allow(missing_docs)] // documented on the native arm above
pub fn post_client_builder(policy: EgressPolicy) -> reqwest::ClientBuilder {
    client_builder(policy)
}

/// Client timeouts are native knobs; the browser's fetch has no
/// client-level equivalent, so on wasm32 this is a no-op by design.
#[cfg(not(target_arch = "wasm32"))]
pub fn with_timeouts(
    b: reqwest::ClientBuilder,
    connect: std::time::Duration,
    total: std::time::Duration,
) -> reqwest::ClientBuilder {
    b.connect_timeout(connect).timeout(total)
}

#[cfg(target_arch = "wasm32")]
#[allow(missing_docs)] // documented on the native arm above
pub fn with_timeouts(
    b: reqwest::ClientBuilder,
    _connect: std::time::Duration,
    _total: std::time::Duration,
) -> reqwest::ClientBuilder {
    b
}

/// How long a context fetch waits before its one retry. A connection that
/// fails at once — a resolver or a route not answering yet, the first
/// outbound request of a freshly started container — tends to fail again at
/// once, and recovers within a fraction of a second rather than within the
/// microseconds an immediate retry leaves it. The pause is paid only after a
/// connection already carried no response.
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// Wait `d` on whichever timer the target has.
#[cfg(not(target_arch = "wasm32"))]
async fn pause(d: std::time::Duration) {
    tokio::time::sleep(d).await;
}

#[cfg(target_arch = "wasm32")]
async fn pause(d: std::time::Duration) {
    gloo_timers::future::TimeoutFuture::new(u32::try_from(d.as_millis()).unwrap_or(u32::MAX)).await;
}

/// Hard wall-clock bound for an outbound interaction. Native clients carry
/// their timeouts at construction, so this passes through; on wasm32 the
/// browser fetch has no client-level timeout (and reqwest's AbortController
/// timer does not arm inside a dedicated worker), so an unresolved fetch
/// would pend FOREVER — and a pending context fetch holds its resolve
/// permit, which eventually stalls ALL context resolution (a stopped context
/// server once froze a whole Robot run for over an hour this way, every later
/// fetch queued behind the leaked permits). `None` = deadline exceeded.
#[cfg(not(target_arch = "wasm32"))]
pub async fn io_deadline<T>(fut: impl std::future::Future<Output = T>, _ms: u32) -> Option<T> {
    Some(fut.await)
}

#[cfg(target_arch = "wasm32")]
#[allow(missing_docs)] // documented on the native arm above
pub async fn io_deadline<T>(fut: impl std::future::Future<Output = T>, ms: u32) -> Option<T> {
    use futures_util::future::{select, Either};
    use futures_util::pin_mut;
    let t = gloo_timers::future::TimeoutFuture::new(ms);
    pin_mut!(fut);
    match select(fut, t).await {
        Either::Left((v, _)) => Some(v),
        Either::Right(_) => None,
    }
}

/// `fut` bounded by `d` on whichever timer the target has; `None` = the
/// deadline passed first, and `fut` was dropped.
#[cfg(not(target_arch = "wasm32"))]
async fn within<T>(fut: impl std::future::Future<Output = T>, d: std::time::Duration) -> Option<T> {
    tokio::time::timeout(d, fut).await.ok()
}

#[cfg(target_arch = "wasm32")]
async fn within<T>(fut: impl std::future::Future<Output = T>, d: std::time::Duration) -> Option<T> {
    // the gloo timer is !Send; wrapped like an HTTP interaction so the
    // handlers that resolve a @context stay Send
    http_interaction(io_deadline(
        fut,
        u32::try_from(d.as_millis()).unwrap_or(u32::MAX),
    ))
    .await
}

/// Ceiling on a header-supplied cache lifetime: one year. The values are
/// remote input; unclamped, `Instant::now() + duration` overflows (and
/// panics) on a hostile max-age or Expires.
const MAX_CONTEXT_TTL: std::time::Duration = std::time::Duration::from_secs(31_536_000);

/// 6.3.16: cache lifetime of a downloaded @context comes from its response
/// headers. `None` = no explicit lifetime (cache until evicted/reloaded).
fn ttl_from_headers(
    cache_control: Option<&str>,
    expires: Option<&str>,
) -> Option<std::time::Duration> {
    if let Some(cc) = cache_control {
        let cc = cc.to_ascii_lowercase();
        if cc.contains("no-store") || cc.contains("no-cache") {
            return Some(std::time::Duration::ZERO);
        }
        // 6.3.16: "a max-age or s-maxage response directive"; the broker is a
        // shared cache, so s-maxage takes precedence when both are present
        // (RFC 7234 5.2.2.9).
        for prefix in ["s-maxage=", "max-age="] {
            if let Some(v) = cc
                .split(',')
                .filter_map(|d| d.trim().strip_prefix(prefix))
                .next()
            {
                if let Ok(secs) = v.trim().parse::<u64>() {
                    return Some(std::time::Duration::from_secs(secs).min(MAX_CONTEXT_TTL));
                }
            }
        }
    }
    if let Some(exp) = expires {
        // RFC 7234 5.3: "A cache recipient MUST interpret invalid date
        // formats, especially the value "0", as representing a time in the
        // past (i.e., already expired)". A past Expires is stale too.
        let Some(when) = http_date(exp) else {
            return Some(std::time::Duration::ZERO);
        };
        let delta = when.since(time::OffsetDateTime::now_utc());
        return Some(
            std::time::Duration::try_from(delta)
                .unwrap_or(std::time::Duration::ZERO)
                .min(MAX_CONTEXT_TTL),
        );
    }
    None
}

/// An HTTP-date (RFC 7231 7.1.1.1): the IMF-fixdate, and the two obsolete
/// formats a recipient "MUST accept", RFC 850 and asctime, all in GMT.
fn http_date(v: &str) -> Option<time::OffsetDateTime> {
    let v = v.trim();
    let rfc2822 = &time::format_description::well_known::Rfc2822;
    if let Ok(d) = time::OffsetDateTime::parse(v, rfc2822) {
        return Some(d);
    }
    let parts: Vec<&str> = v
        .split([' ', ',', '-', ':'])
        .filter(|p| !p.is_empty())
        .collect();
    let (day, month, year, h, m, s) = match *parts.as_slice() {
        [_, d, mon, y, h, m, s, "GMT"] if y.len() == 2 => {
            // a two-digit year is one of 1970 to 2069
            let y = y.parse::<i32>().ok()?;
            let century = if y < 70 { 2000 } else { 1900 };
            (d, mon, y.checked_add(century)?, h, m, s)
        }
        [_, mon, d, h, m, s, y] => (d, mon, y.parse().ok()?, h, m, s),
        _ => return None,
    };
    let month = MONTHS.iter().position(|n| *n == month)?;
    let month = u8::try_from(month.checked_add(1)?).ok()?;
    let month = time::Month::try_from(month).ok()?;
    let date = time::Date::from_calendar_date(year, month, day.parse().ok()?).ok()?;
    let at = date.with_hms(h.parse().ok()?, m.parse().ok()?, s.parse().ok()?);
    Some(at.ok()?.assume_utc())
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Cap on usage-registry entries (client-supplied URLs); past it, adding a
/// new URL evicts the least recently used entry.
const MAX_USAGE_ENTRIES: usize = 4096;

/// The merged-context cache is keyed by the SERIALIZED user @context, which
/// an `application/ld+json` body may carry inline up to the body cap — 256
/// multi-megabyte keys (plus the term maps built from them) are no memory
/// bound at all. Past this length the merge is simply not cached: no network
/// is involved, the fetched documents stay warm, and the attacker's lever
/// disappears.
const MAX_MERGED_KEY_BYTES: usize = 8 * 1024;

/// Byte budget of the fetched-document cache. Entry count alone is not a
/// memory bound when one entry may be MAX_CONTEXT_BYTES.
const MAX_FETCHED_CACHE_BYTES: u64 = 16 * 1024 * 1024;

/// Entry ceiling, charged through the byte budget: every entry costs at
/// least MAX_FETCHED_CACHE_BYTES/MAX_FETCHED_ENTRIES of it, so a flood of
/// tiny documents cannot turn a byte budget into an unbounded map.
const MAX_FETCHED_ENTRIES: u64 = 256;

/// Heap bytes the merged-context cache may hold across all its entries,
/// each entry weighed by [`Context::heap_bytes`]: its term map, compaction
/// inverse and prefix index. A term costs ~500 bytes there, so the earlier
/// budget of 2 million TERMS let the cache pin ~1 GiB, which a broker held
/// for 45 min after each start. 64 MiB keeps the 184-term core
/// context merged with a model context of a few thousand terms warm for
/// every entry (~0.25 MiB each); a larger context is rebuilt from the warm
/// fetched-document cache on a miss.
const MAX_MERGED_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Entry ceiling of the merged-context cache, charged through the byte
/// budget exactly as the fetched cache charges its byte budget.
const MAX_MERGED_ENTRIES: u64 = 256;

/// The merged-context cache, bounded by the heap its entries hold rather
/// than by entries. The same budget on wasm32: the minicache takes moka's
/// weigher.
fn merged_cache() -> BoundedCache<String, Arc<Context>> {
    let floor = (MAX_MERGED_CACHE_BYTES / MAX_MERGED_ENTRIES) as u32;
    BoundedCache::builder()
        .max_capacity(MAX_MERGED_CACHE_BYTES)
        .weigher(move |key: &String, ctx: &Arc<Context>| {
            u32::try_from(ctx.heap_bytes().saturating_add(key.len()))
                .unwrap_or(u32::MAX)
                .max(floor)
        })
        .build()
}

/// The fetched-document cache, bounded by BYTES: the weight of an entry is
/// the size of the document it holds (floored, see above). A browser page
/// that loads hostile @contexts holds 16 MiB of them at most, as the broker
/// does.
fn fetched_cache() -> BoundedCache<String, FetchedDoc> {
    // what one entry costs of the budget at minimum
    let floor = (MAX_FETCHED_CACHE_BYTES / MAX_FETCHED_ENTRIES) as u32;
    BoundedCache::builder()
        .max_capacity(MAX_FETCHED_CACHE_BYTES)
        .weigher(move |_url: &String, doc: &FetchedDoc| {
            u32::try_from(doc.value.to_string().len())
                .unwrap_or(u32::MAX)
                .max(floor)
        })
        .build()
}

#[derive(Clone)]
struct FetchedDoc {
    value: Arc<Value>,
    /// 6.3.16 expiry deadline; `None` = cache until evicted.
    stale_at: Option<Instant>,
    /// The Tenant this document belongs to, for the locally stored kinds
    /// (5.13.1 "Hosted": "@contexts that are explicitly added by users";
    /// "ImplicitlyCreated": created as a side effect of an operation). 5.5.10:
    /// "If a Tenant is specified for an NGSI-LD operation, the operation
    /// shall only be applied to information related to the specified
    /// Tenant" — so those mappings expand that Tenant's payloads only.
    /// `None` = a "Cached" copy of a document the broker downloaded from a
    /// public URL, which belongs to no Tenant and is shared by all of them.
    owner: Option<TenantId>,
}

impl FetchedDoc {
    /// Does this document resolve for `tenant`? A document owned by no Tenant
    /// resolves for everyone; one owned by a Tenant resolves for that Tenant
    /// alone, and for a resolution with no Tenant in scope it does not resolve
    /// at all. The store answers the same question about the row this document
    /// was read from (ADR-0021), so a `None` that saw every owner here would
    /// be a rule the two layers disagree on.
    fn serves(&self, tenant: Option<&TenantId>) -> bool {
        match (&self.owner, tenant) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(owner), Some(t)) => owner == t,
        }
    }

    /// 6.3.16 lifetime reached.
    fn is_stale(&self) -> bool {
        self.stale_at.is_some_and(|t| Instant::now() >= t)
    }
}

/// The @context loader: fetches, caches and merges @contexts under the
/// egress policy, with the core context pinned.
pub struct Loader {
    http: HttpClient,
    policy: EgressPolicy,
    /// URL → parsed `@context` member of the fetched document (+ 6.3.16 TTL
    /// and, for locally stored @contexts, the owning Tenant).
    /// Bounded LRU — every cache has a max size.
    fetched: BoundedCache<String, FetchedDoc>,
    /// cache key (serialized user context) → merged+frozen Context (the
    /// parsed-context LRU — the centerpiece, size-capped at 256).
    merged: BoundedCache<String, Arc<Context>>,
    /// Core context, pre-merged and PINNED outside the LRU (never evicted).
    core_only: Arc<Context>,
    /// URL → usage stats for every external @context referenced by requests
    /// (5.13 Cached-entry bookkeeping). Client-supplied URLs must never grow
    /// state without limit: capped at `MAX_USAGE_ENTRIES`, and admitting a
    /// new URL past the cap evicts the entry with the oldest lastUsage.
    usage: RwLock<HashMap<String, CtxUsage>>,
    /// merged-cache key → every URL that resolution touched (so cache hits
    /// still bump numberOfHits for nested references).
    merged_urls: BoundedCache<String, Arc<Vec<String>>>,
    /// Bounded concurrency on cold context FETCHES (one permit per network
    /// fetch, not per resolution) — a burst of exotic-context requests can't
    /// blow the JSON working-set budget.
    resolve_permits: tokio::sync::Semaphore,
    /// One whole resolution's wall-clock bound: every fetch it makes, the
    /// waits for their permits and the store hooks they call
    /// (`ANTARES_CONTEXT_RESOLVE_TIMEOUT_MS`).
    resolve_deadline: std::sync::RwLock<std::time::Duration>,
    /// Write-through: freshly fetched remote contexts are handed to this
    /// hook (the broker persists them as kind='Cached' rows) so the cache
    /// survives a restart. Set once at wiring; None in tests.
    cache_writer: std::sync::RwLock<Option<CacheWriter>>,
    /// Shared-store hit counter: bump the persisted row on every counted
    /// use; a missing row reports a cross-instance delete. `None` in
    /// compositions without a store (bare loader tests).
    usage_bump: std::sync::RwLock<Option<UsageBump>>,
    /// Store-backed lookup for the @contexts this broker hosts. Set once at
    /// wiring; None in tests.
    local_lookup: std::sync::RwLock<Option<LocalLookup>>,
}

/// Request header marking a broker-internal @context fetch (this loader
/// resolving a URL, possibly through the fleet's own LB). The serve endpoint
/// skips its serve-hit bump for these — the resolving instance counts the
/// use itself (5.13.3.5, one client use = one hit).
pub const INTERNAL_FETCH_HEADER: &str = "x-antares-ctx-fetch";

/// What a store-backed hook hands back. Boxed because the store behind it
/// is asynchronous and the hook is held as a trait object.
pub type HookFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// (the Tenant the resolution acts for, url, parsed `@context` value) —
/// called on every fresh remote fetch. The row it writes is `Cached` and so
/// belongs to no Tenant, but reaching the store to write it is a call the
/// store answers per Tenant (ADR-0021).
pub type CacheWriter = std::sync::Arc<
    dyn for<'a> Fn(Option<&'a TenantId>, &'a str, &'a Value) -> HookFuture<'a, ()> + Send + Sync,
>;
/// (Tenant, url) -> "the shared row still exists" (after bumping its hit
/// counter). A Hosted row is only bumped by the Tenant that owns it, which
/// is also the only Tenant whose resolutions reach it.
pub type UsageBump = std::sync::Arc<
    dyn for<'a> Fn(Option<&'a TenantId>, &'a str) -> HookFuture<'a, bool> + Send + Sync,
>;
/// (Tenant, url) -> the `@context` value of the row this broker HOSTS under
/// it, with the Tenant that owns it (5.13.1 Hosted/ImplicitlyCreated;
/// `None` = owned by no Tenant). The store is where a broker-local @context
/// comes from — see [`Loader::set_local_lookup`].
pub type LocalLookup = std::sync::Arc<
    dyn for<'a> Fn(
            Option<&'a TenantId>,
            &'a str,
        ) -> HookFuture<'a, Option<(Option<TenantId>, Value)>>
        + Send
        + Sync,
>;

impl Default for Loader {
    fn default() -> Self {
        Self::new()
    }
}

impl Loader {
    /// A loader with the policy from the environment and default timeouts.
    pub fn new() -> Self {
        Self::with_policy(EgressPolicy::from_env())
    }

    /// A loader with an explicit policy over a freshly built HTTP client.
    #[allow(clippy::expect_used)]
    pub fn with_policy(policy: EgressPolicy) -> Self {
        // TLS backend initialisation is the only failure reqwest reports
        // here; without it no @context can ever be fetched.
        let client = with_timeouts(
            client_builder(policy),
            std::time::Duration::from_secs(5u64.saturating_mul(slow_factor())),
            std::time::Duration::from_secs(10u64.saturating_mul(slow_factor())),
        )
        .build()
        .expect("reqwest client");
        Self::with_client(policy, client)
    }
}

impl Loader {
    /// A loader over the caller's own HTTP client — a gateway with its own
    /// proxy, allowlist or TLS setup fetches @contexts through it. `policy`
    /// still clears every URL before the fetch (`check_host`), but the
    /// transport belongs to the caller: the DNS pin (`PolicyResolver`) and
    /// the per-hop redirect cap live in `client_builder`, so a client built
    /// any other way resolves names unfiltered and follows redirects under
    /// reqwest's own default. Start from `client_builder(policy)` and add
    /// the timeouts, proxy and trust anchors to it to keep both. Every
    /// cache is per instance, nothing here is process-global.
    pub fn with_client(policy: EgressPolicy, client: reqwest::Client) -> Self {
        let core = core_context();
        Self {
            http: wrap_client(client),
            policy,
            fetched: fetched_cache(),
            merged: merged_cache(),
            core_only: Arc::new(core),
            usage: RwLock::new(HashMap::new()),
            merged_urls: BoundedCache::new(MAX_MERGED_ENTRIES),
            resolve_permits: tokio::sync::Semaphore::new(32),
            resolve_deadline: std::sync::RwLock::new(resolve_deadline_from(
                std::env::var("ANTARES_CONTEXT_RESOLVE_TIMEOUT_MS")
                    .ok()
                    .as_deref(),
            )),
            cache_writer: std::sync::RwLock::new(None),
            usage_bump: std::sync::RwLock::new(None),
            local_lookup: std::sync::RwLock::new(None),
        }
    }

    /// Replace the bound on one whole resolution (see
    /// `ANTARES_CONTEXT_RESOLVE_TIMEOUT_MS`).
    pub fn set_resolve_deadline(&self, d: std::time::Duration) {
        *self
            .resolve_deadline
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = d;
    }

    /// Install the hook that persists a fetched @context (url, document).
    pub fn set_cache_writer(&self, w: CacheWriter) {
        *self
            .cache_writer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(w);
    }

    /// Wire the store as the source of the @contexts this broker HOSTS
    /// (5.13.1 Hosted and ImplicitlyCreated). The in-process copy those
    /// resources leave behind is a CACHE: it is lost on a restart (only
    /// `Cached` rows are preloaded) and evictable from the bounded document
    /// cache at any time. Without this hook such a miss becomes an outbound
    /// GET of a URL the broker minted from a request's `Host` header — a
    /// client can then name the host its own @context is fetched from, and
    /// with it the term mappings that expand its Tenant's payloads. The row
    /// carries the owning Tenant, so 5.5.10 still decides who resolves it.
    pub fn set_local_lookup(&self, f: LocalLookup) {
        *self
            .local_lookup
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(f);
    }

    /// Wire the shared-store usage bump (5.13.3.5): called on every
    /// counted use of a URL. Returns whether the shared row still exists —
    /// `false` means another instance deleted the @context, and this
    /// instance must drop its warm copies so the delete is honoured here.
    pub fn set_usage_bump(&self, f: UsageBump) {
        *self
            .usage_bump
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(f);
    }

    /// Boot preload: re-seed a Cached entry persisted by the writer —
    /// the parsed doc goes into the fetch cache, the bookkeeping identity
    /// (localId/createdAt) into the usage registry, so 5.13 listings look
    /// the same across a restart.
    pub async fn seed_cached(&self, url: &str, local_id: &str, created_at: &str, ctx_value: Value) {
        self.fetched.insert(
            url.to_owned(),
            FetchedDoc {
                value: Arc::new(ctx_value),
                stale_at: None,
                // 5.13.1 "Cached": a copy of a public document, no Tenant
                owner: None,
            },
        );
        self.usage.write().await.insert(
            url.to_owned(),
            CtxUsage {
                url: url.to_owned(),
                local_id: local_id.to_owned(),
                created_at: created_at.to_owned(),
                last_usage: created_at.to_owned(),
                hits: 0,
            },
        );
    }

    fn now() -> String {
        time::OffsetDateTime::now_utc().to_utc_millis()
    }

    /// Bump usage stats (numberOfHits / lastUsage, 5.13.3.5) for one URL —
    /// in this instance's registry AND, via the usage_bump hook, in the
    /// shared store row (per-instance counters split-brain behind a
    /// load balancer). Returns true when the hook reported the row GONE
    /// (deleted through another instance): local copies are evicted so the
    /// next resolution refetches and re-creates the entry.
    pub async fn bump_url(&self, tenant: Option<&TenantId>, url: &str) -> bool {
        let now = Self::now();
        {
            let mut map = self.usage.write().await;
            if let Some(u) = map.get_mut(url) {
                u.hits = u.hits.saturating_add(1);
                u.last_usage = now;
            } else {
                // hold the size bound: admitting a new URL past the cap
                // evicts the entry with the oldest lastUsage (RFC 3339
                // strings order chronologically)
                if map.len() >= MAX_USAGE_ENTRIES {
                    if let Some(oldest) = map
                        .values()
                        .min_by(|a, b| a.last_usage.cmp(&b.last_usage))
                        .map(|u| u.url.clone())
                    {
                        map.remove(&oldest);
                    }
                }
                map.insert(
                    url.to_owned(),
                    CtxUsage {
                        url: url.to_owned(),
                        // deterministic (uuid5 of the URL): the same identity
                        // names this entry in the usage registry, the persisted
                        // Cached row (write-through) and across restarts — an
                        // API delete can therefore always find the row (5.13.5).
                        local_id: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, url.as_bytes())
                            .to_string(),
                        created_at: now.clone(),
                        last_usage: now,
                        hits: 1,
                    },
                );
            }
        }
        // the hook is cloned out of the lock before it is awaited: a
        // std guard held across an await is not Send
        let bump = self
            .usage_bump
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let row_exists = match bump {
            Some(f) => f(tenant, url).await,
            None => true,
        };
        if row_exists {
            return false;
        }
        self.usage.write().await.remove(url);
        self.evict(url).await;
        true
    }

    /// Usage entries of every external @context referenced so far.
    pub async fn usage_list(&self) -> Vec<CtxUsage> {
        self.usage.read().await.values().cloned().collect()
    }

    /// Find a usage entry by original URL or by its generated localId.
    pub async fn usage_get(&self, id: &str) -> Option<CtxUsage> {
        let map = self.usage.read().await;
        map.get(id)
            .or_else(|| map.values().find(|u| u.local_id == id))
            .cloned()
    }

    /// Drop a URL's usage entry and evict it from the caches.
    pub async fn usage_remove(&self, url: &str) {
        self.usage.write().await.remove(url);
        self.evict(url).await;
    }

    /// 5.13.5.4 Delete and Reload: re-download a Cached @context from its
    /// original URL, replacing the stored copy only on success. Any error —
    /// download failure or invalid content per 5.5.4 — is
    /// LdContextNotAvailable and "the operation ends without removing the
    /// existing @context".
    pub async fn refetch(&self, url: &str) -> Result<(), NgsiError> {
        let old = self.fetched.get(url);
        self.fetched.invalidate(url); // force a network fetch
        match self.fetch(url, None).await {
            Ok(_) => {
                // merged contexts built on the old copy are stale
                self.invalidate_merged_using(url);
                Ok(())
            }
            Err(e) => {
                if let Some(old) = old {
                    self.fetched.insert(url.to_owned(), old);
                }
                Err(match e {
                    NgsiError::BadRequestData(m) => NgsiError::LdContextNotAvailable(m),
                    other => other,
                })
            }
        }
    }

    /// Core-only context (no user @context supplied).
    pub fn core(&self) -> Arc<Context> {
        Arc::clone(&self.core_only)
    }

    /// Resolve a user-supplied `@context` value (string URL, object, or array)
    /// into a merged Context with the core context merged last. No Tenant in
    /// scope: a locally stored @context a Tenant owns does not resolve, so a
    /// resolution serving a request must use `resolve_for` instead (5.5.10).
    pub async fn resolve(&self, user: &Value) -> Result<Arc<Context>, NgsiError> {
        self.resolve_counted(None, user, true).await
    }

    /// Resolve WITHOUT counting usage hits — for broker-internal resolutions
    /// (notification building), which are not client @context usage (053_08).
    pub async fn resolve_quiet(&self, user: &Value) -> Result<Arc<Context>, NgsiError> {
        self.resolve_counted(None, user, false).await
    }

    /// 5.5.10: resolve within one Tenant — "the operation shall only be
    /// applied to information related to the specified Tenant", so an
    /// @context another Tenant stored locally (5.13.1) does not resolve here.
    pub async fn resolve_for(
        &self,
        tenant: &TenantId,
        user: &Value,
    ) -> Result<Arc<Context>, NgsiError> {
        self.resolve_counted(Some(tenant), user, true).await
    }

    /// `resolve_for` without counting usage hits.
    pub async fn resolve_quiet_for(
        &self,
        tenant: &TenantId,
        user: &Value,
    ) -> Result<Arc<Context>, NgsiError> {
        self.resolve_counted(Some(tenant), user, false).await
    }

    /// [`Self::resolve_uncapped`] under the one deadline a resolution has.
    /// 5.5.6: an @context that cannot be retrieved in time is not available.
    async fn resolve_counted(
        &self,
        tenant: Option<&TenantId>,
        user: &Value,
        count: bool,
    ) -> Result<Arc<Context>, NgsiError> {
        let deadline = *self
            .resolve_deadline
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match within(self.resolve_uncapped(tenant, user, count), deadline).await {
            Some(r) => r,
            None => Err(NgsiError::LdContextNotAvailable(format!(
                "@context resolution exceeded its {} ms deadline",
                deadline.as_millis()
            ))),
        }
    }

    async fn resolve_uncapped(
        &self,
        tenant: Option<&TenantId>,
        user: &Value,
        count: bool,
    ) -> Result<Arc<Context>, NgsiError> {
        let key = user.to_string();
        // urls already counted on the merged-hit path — the fallthrough
        // rebuild below must not bump them a second time.
        let mut counted: Vec<String> = Vec::new();
        if let Some(hit) = self
            .merged
            .get(&key)
            .filter(|_| self.merged_hit_is_usable(&key, tenant))
        {
            if count {
                // cache hit: bump every URL this context resolution involves.
                // A bump that finds the shared row GONE means another
                // instance deleted this @context — do NOT serve the warm
                // copy; fall through and rebuild (refetch re-creates it).
                let urls = self.merged_urls.get(&key);
                let mut deleted_elsewhere = false;
                for url in urls.iter().flat_map(|u| u.iter()) {
                    if self.bump_url(tenant, url).await {
                        deleted_elsewhere = true;
                    } else {
                        counted.push(url.clone());
                    }
                }
                if !deleted_elsewhere {
                    return Ok(hit);
                }
            } else {
                return Ok(hit);
            }
        }
        let mut ctx = Context::default();
        let urls = std::sync::Mutex::new(Vec::new());
        self.merge_entry(&mut ctx, user, 0, &urls, None, tenant)
            .await?;
        let urls = urls.into_inner().unwrap_or_default();
        if count {
            for url in &urls {
                if counted.contains(url) {
                    continue; // already bumped on the merged-hit path
                }
                // only after successful resolution. A bump that reports the
                // shared row GONE (deleted through another instance) while
                // the fetch above was served from this instance's warm doc
                // cache means the write-through never ran — a counted use
                // re-creates the entry (5.13.5.4): refetch (bump_url just
                // evicted the warm copy) so the row exists, then count on it.
                if self.bump_url(tenant, url).await && self.fetch(url, tenant).await.is_ok() {
                    let _ = self.bump_url(tenant, url).await;
                }
            }
        }
        // Core context last: its (protected) terms win — CIM 009 4.4.
        // CORE_CONTEXT is a PINNED entry and every entry parses: pinned by
        // `every_pinned_context_parses_and_carries_an_at_context`. A request
        // reaches this line, so a broken pin is a 500, never a panic.
        let core = pinned(CORE_CONTEXT)
            .ok_or_else(|| NgsiError::InternalError("the core @context is not pinned".into()))?;
        merge_context_value(&mut ctx, &core)?;
        ctx.freeze();
        ctx.source = user.clone();
        let arc = Arc::new(ctx);
        if key.len() <= MAX_MERGED_KEY_BYTES {
            self.merged_urls.insert(key.clone(), Arc::new(urls));
            self.merged.insert(key, Arc::clone(&arc));
        }
        Ok(arc)
    }

    /// A merged-context cache hit is usable only while every document it was
    /// built from is still fresh (6.3.16: "implementations shall periodically
    /// invalidate the "Cached" @contexts according to the headers mentioned
    /// above" — a merged context is only as fresh as its sources) and still
    /// resolves for this Tenant (5.5.10): the cache is keyed by the user
    /// @context alone, which two Tenants can send verbatim, so a merge built
    /// from one Tenant's locally stored @context must not be handed to
    /// another.
    fn merged_hit_is_usable(&self, key: &str, tenant: Option<&TenantId>) -> bool {
        match self.merged_urls.get(key) {
            // the documents behind this entry are unknown: it can be shown
            // neither fresh nor in-Tenant, so it is rebuilt
            None => false,
            Some(urls) => urls.iter().all(|url| match self.fetched.get(url) {
                Some(doc) => doc.serves(tenant) && !doc.is_stale(),
                // Dropped from the document cache (it is a bounded LRU, and
                // a locally stored @context is as evictable as any other):
                // its OWNER is now unknown, and unknown is not public, so the
                // entry is rebuilt — a rebuild re-reads the ownership and
                // refuses what this Tenant may not have. A pinned core
                // context has no cache entry by design and belongs to no
                // Tenant, so it never forces one.
                None => Self::is_pinned_core(url),
            }),
        }
    }

    fn merge_entry<'a>(
        &'a self,
        ctx: &'a mut Context,
        entry: &'a Value,
        depth: usize,
        urls: &'a std::sync::Mutex<Vec<String>>,
        // JSON-LD 1.1 (section 3.1): a relative context IRI inside a fetched context
        // document resolves against THAT document's URL. The ETSI compound
        // context references "ngsi-ld-test-suite.jsonld" relatively — without
        // this every request using it dies with LdContextNotAvailable.
        base: Option<std::sync::Arc<String>>,
        tenant: Option<&'a TenantId>,
    ) -> BoxFut<'a, Result<(), NgsiError>> {
        Box::pin(async move {
            // 5.5.6: an @context that "is invalid" is BadRequestData; 504
            // LdContextNotAvailable is reserved for one that "is not
            // available". Both caps are reached from client-supplied
            // structure alone, so a client must not be able to mint gateway
            // errors on demand; they are the ones `resolve_with` applies.
            check_depth(depth)?;
            match entry {
                Value::Array(items) => {
                    for item in items {
                        self.merge_entry(
                            ctx,
                            item,
                            depth.saturating_add(1),
                            urls,
                            base.clone(),
                            tenant,
                        )
                        .await?;
                    }
                    Ok(())
                }
                Value::String(url) => {
                    let resolved: String =
                        if url.starts_with("http://") || url.starts_with("https://") {
                            url.clone()
                        } else if let Some(b) = base.as_deref() {
                            reqwest::Url::parse(b)
                                .and_then(|b| b.join(url))
                                .map(String::from)
                                .map_err(|e| {
                                    NgsiError::LdContextNotAvailable(format!(
                                        "cannot resolve @context URL {url} against {b}: {e}"
                                    ))
                                })?
                        } else {
                            url.clone()
                        };
                    // Cap enforced before the network is touched: once the
                    // resolution has already fetched MAX_CONTEXT_URLS
                    // documents, the next reference fails instead of
                    // extending the crawl. Poisoned lock fails closed.
                    check_url_count(urls.lock().map(|u| u.len()).unwrap_or(usize::MAX))?;
                    let doc = self.fetch(&resolved, tenant).await?;
                    if let Ok(mut u) = urls.lock() {
                        u.push(resolved.clone());
                    }
                    self.merge_entry(
                        ctx,
                        &doc,
                        depth.saturating_add(1),
                        urls,
                        Some(std::sync::Arc::new(resolved)),
                        tenant,
                    )
                    .await
                }
                Value::Object(obj) => {
                    merge_document_object(ctx, obj, base.as_deref().map(String::as_str))
                }
                Value::Null => Ok(()),
                _ => Err(NgsiError::BadRequestData("invalid @context entry".into())),
            }
        })
    }

    /// Is `url` one of the built-in (pinned) core context URLs?
    pub fn is_pinned_core(url: &str) -> bool {
        is_pinned(url)
    }

    /// Fetch a remote context document, returning its `@context` member.
    /// 5.13.1: Cached @contexts are invalidated per the protocol's explicit
    /// expiration indications — cache hits honour the 6.3.16 lifetime, stale
    /// entries are re-fetched, and a changed body invalidates the
    /// merged-context cache.
    async fn fetch(&self, url: &str, tenant: Option<&TenantId>) -> Result<Arc<Value>, NgsiError> {
        if let Some(v) = pinned(url) {
            return Ok(v);
        }
        let err = |m: String| NgsiError::LdContextNotAvailable(m);
        let mut stale_value: Option<Arc<Value>> = None;
        if let Some(hit) = self.fetched.get(url) {
            if !hit.serves(tenant) {
                // 5.5.10 + 5.13.1: this URL names an @context another Tenant
                // stored locally, so for this Tenant it does not exist — and
                // fetching it would only reach the same entry back through
                // the broker's own (Tenant-gated) serve endpoint.
                return Err(err(format!("@context {url} is not available")));
            }
            if hit.is_stale() {
                stale_value = Some(Arc::clone(&hit.value));
            } else {
                return Ok(hit.value);
            }
        }
        // A URL this broker hosts is served from its row, never fetched:
        // the warm copy is only a cache (see `set_local_lookup`).
        let lookup = self
            .local_lookup
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let hosted = match lookup {
            Some(f) => f(tenant, url).await,
            None => None,
        };
        if let Some((owner, value)) = hosted {
            let doc = FetchedDoc {
                value: Arc::new(value),
                stale_at: None, // hosted locally: no 6.3.16 lifetime
                owner,
            };
            if !doc.serves(tenant) {
                return Err(err(format!("@context {url} is not available")));
            }
            let arc = Arc::clone(&doc.value);
            self.fetched.insert(url.to_owned(), doc);
            return Ok(arc);
        }
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(err(format!("unsupported @context URL: {url}")));
        }
        // SSRF hook: deny private destinations unless configured.
        let parsed = reqwest::Url::parse(url).map_err(|e| err(format!("bad URL {url}: {e}")))?;
        let host = parsed.host_str().unwrap_or_default().to_owned();
        let port = parsed.port_or_known_default().unwrap_or(443);
        self.policy
            .check_host(&host, port)
            .await
            .map_err(|e| err(format!("fetching {url}: {e}")))?;
        // Bounded concurrency on cold fetching. The permit covers this ONE
        // network fetch and is released before the crawl recurses into the
        // document's own references — held across a whole recursive
        // resolution instead, a handful of slow context trees would stall
        // every cold resolution in the process.
        // `acquire` fails only on a closed semaphore, which nothing closes.
        // If that ever changed, proceeding without the permit costs the
        // concurrency bound and not the fetch, so it is not worth a panic.
        let permit = self.resolve_permits.acquire().await.ok();
        // The whole HTTP interaction is one Send unit (http_interaction);
        // only Send data (ttl + bytes) crosses back out.
        let send = || {
            self.http
                .get(url)
                .header("Accept", "application/ld+json, application/json")
                // marks this as a broker-internal context resolution: the
                // serving instance must not add a serve-hit on top of this
                // instance's own bump_url (053_08 fleet double-count)
                .header(INTERNAL_FETCH_HEADER, "1")
                .send()
        };
        let interact = async {
            // 5.5.6 turns an @context that "is not available" into
            // LdContextNotAvailable, and one connection that carried no
            // response has not established that: a refused or dropped
            // connection is asked once more, after `RETRY_PAUSE`. Only the
            // send is repeated — a response that did arrive is the answer
            // whatever its status, and a read that failed part-way already
            // cost the bytes. The client timeout and the redirect cap are
            // answers in themselves and are not retried, and both attempts
            // share the deadline below.
            let resp = match send().await {
                Ok(r) => r,
                Err(e) if e.is_timeout() || e.is_redirect() => {
                    return Err(err(format!("fetching {url}: {e}")));
                }
                Err(_) => {
                    pause(RETRY_PAUSE).await;
                    send()
                        .await
                        .map_err(|e| err(format!("fetching {url}: {e}")))?
                }
            };
            if !resp.status().is_success() {
                return Err(err(format!("fetching {url}: HTTP {}", resp.status())));
            }
            let ttl = ttl_from_headers(
                resp.headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                resp.headers().get("expires").and_then(|v| v.to_str().ok()),
            );
            // Bounded response size (504 LdContextNotAvailable on breach).
            if resp
                .content_length()
                .is_some_and(|l| l as usize > MAX_CONTEXT_BYTES)
            {
                return Err(err(format!("{url}: @context document too large")));
            }
            // A declared Content-Length is advisory only — a chunked body
            // has none. Natively the body is accumulated chunk by chunk and
            // refused the moment it would pass the cap, so an oversized
            // response is never buffered in full first.
            #[cfg(not(target_arch = "wasm32"))]
            let bytes = {
                let mut resp = resp;
                let mut buf: Vec<u8> = Vec::new();
                while let Some(chunk) = resp
                    .chunk()
                    .await
                    .map_err(|e| err(format!("reading {url}: {e}")))?
                {
                    if buf.len().saturating_add(chunk.len()) > MAX_CONTEXT_BYTES {
                        return Err(err(format!("{url}: @context document too large")));
                    }
                    buf.extend_from_slice(&chunk);
                }
                buf
            };
            // wasm: the browser fetch hands over the body whole; the
            // post-read size check below still applies.
            #[cfg(target_arch = "wasm32")]
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| err(format!("reading {url}: {e}")))?
                .to_vec();
            Ok((ttl, bytes))
        };
        let (ttl, bytes) = http_interaction(async {
            match io_deadline(interact, 10_000).await {
                Some(r) => r,
                None => Err(err(format!("fetching {url}: deadline exceeded"))),
            }
        })
        .await?;
        if bytes.len() > MAX_CONTEXT_BYTES {
            return Err(err(format!("{url}: @context document too large")));
        }
        // 5.5.6: unavailability is LdContextNotAvailable, but a RETRIEVED
        // remote @context whose content is invalid is BadRequestData.
        let doc: Value = serde_json::from_slice(&bytes)
            .map_err(|e| NgsiError::BadRequestData(format!("{url} is not a JSON document: {e}")))?;
        let ctx_val = doc
            .get("@context")
            .cloned()
            .ok_or_else(|| NgsiError::BadRequestData(format!("{url} has no @context member")))?;
        let arc = Arc::new(ctx_val);
        if stale_value.is_some_and(|old| *old != *arc) {
            // Refreshed content differs: merged contexts built on the old
            // copy are invalid.
            self.invalidate_merged_using(url);
        }
        self.fetched.insert(
            url.to_owned(),
            FetchedDoc {
                value: Arc::clone(&arc),
                // past the clock's range the copy is stale at once, not never
                stale_at: ttl.map(|d| {
                    let now = Instant::now();
                    now.checked_add(d).unwrap_or(now)
                }),
                // 5.13.1 "Cached": downloaded from a public URL, no Tenant
                owner: None,
            },
        );
        // The fetch and its parse are done: the permit bounds those, and
        // holding it across the write-through below would let a slow store
        // stall every Tenant's cold @context behind it.
        drop(permit);
        // Write-through: persist what was just fetched.
        let writer = self
            .cache_writer
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(w) = writer {
            w(tenant, url, &arc).await;
        }
        Ok(arc)
    }

    /// Insert a locally-hosted context (jsonldContexts API) so later
    /// resolutions of `url` need no network round-trip. Bound to no Tenant:
    /// every resolution sees it.
    pub async fn put_local(&self, url: String, context_value: Value) {
        self.insert_local(None, url, context_value)
    }

    /// The same for an @context a client stored THROUGH a Tenant (5.13.1
    /// "Hosted"/"ImplicitlyCreated"): per 5.5.10 those mappings apply to that
    /// Tenant's operations only, so another Tenant naming the same URL
    /// resolves nothing.
    pub async fn put_local_for(&self, tenant: &TenantId, url: String, context_value: Value) {
        self.insert_local(Some(tenant.clone()), url, context_value)
    }

    fn insert_local(&self, owner: Option<TenantId>, url: String, context_value: Value) {
        self.fetched.insert(
            url.clone(),
            FetchedDoc {
                value: Arc::new(context_value),
                stale_at: None, // hosted locally: no 6.3.16 lifetime
                owner,
            },
        );
        self.invalidate_merged_using(&url);
    }

    /// Drop the merged contexts built from `url` — and only those. One added,
    /// reloaded or deleted @context must not throw away every Tenant's
    /// parsed contexts and make them all re-fetch the world; a merge whose
    /// sources are unknown is dropped, since it cannot be shown unaffected.
    fn invalidate_merged_using(&self, url: &str) {
        let stale: Vec<String> = self
            .merged
            .iter()
            .filter(|(key, _)| match self.merged_urls.get(key.as_str()) {
                Some(urls) => urls.iter().any(|u| u == url),
                None => true,
            })
            .map(|(key, _)| (*key).clone())
            .collect();
        for key in stale {
            self.merged.invalidate(&key);
            self.merged_urls.invalidate(&key);
        }
    }

    /// Cache occupancy (entries per cache). Feeds /q/health, and is what
    /// the security regression tests assert the cache size caps against.
    pub fn cache_stats(&self) -> serde_json::Value {
        self.fetched.run_pending_tasks();
        self.merged.run_pending_tasks();
        self.merged_urls.run_pending_tasks();
        serde_json::json!({
            "fetched": self.fetched.entry_count(),
            "merged": self.merged.entry_count(),
            "mergedUrls": self.merged_urls.entry_count(),
        })
    }

    /// Drop the fetched document for `url` and every merged context using it.
    pub async fn evict(&self, url: &str) {
        self.fetched.invalidate(url);
        self.invalidate_merged_using(url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the request head before a loopback server answers: closing a
    /// socket with unread request bytes sends RST, and the client may see the
    /// reset before the response.
    async fn read_head(sock: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// RFC 7231 7.1.1.1: "A recipient that parses a timestamp value in an
    /// HTTP header field MUST accept all three HTTP-date formats."
    #[test]
    fn http_date_reads_all_three_formats() {
        let want = time::OffsetDateTime::from_unix_timestamp(784_111_777).ok();
        for v in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(super::http_date(v), want, "{v}");
        }
        for v in [
            "0",
            "-1",
            "",
            "Sunday, 31-Feb-94 08:49:37 GMT",
            "Sun Nov 6 25:49:37 1994",
        ] {
            assert_eq!(super::http_date(v), None, "{v:?}");
        }
    }

    /// 4.4: "the Core @context is protected and shall remain immutable and
    /// invariant during expansion or compaction of terms. […] implementations
    /// shall consider the Core @context as if it were in the last position of
    /// the @context array." A user context redefining a core term must not
    /// win, while its own new terms still apply.
    #[tokio::test]
    async fn core_terms_are_protected_from_user_redefinition() {
        let loader = Loader::new();
        let user = serde_json::json!({
            "Property": "https://evil.example/Property",
            "observedAt": "https://evil.example/observedAt",
            "speed": "https://example.org/speed"
        });
        let ctx = loader.resolve(&user).await.expect("resolve");
        assert_eq!(
            ctx.expand_key("Property"),
            "https://uri.etsi.org/ngsi-ld/Property"
        );
        assert_eq!(
            ctx.expand_key("observedAt"),
            "https://uri.etsi.org/ngsi-ld/observedAt"
        );
        assert_eq!(ctx.expand_key("speed"), "https://example.org/speed");
    }

    /// The resolver is the enforcement point, so a name that
    /// resolves into a private range must fail at DNS time — that is what
    /// makes a rebinding answer between check and connect harmless.
    #[tokio::test]
    async fn policy_resolver_filters_private_answers() {
        use reqwest::dns::Resolve;
        use std::str::FromStr;
        let deny = PolicyResolver(EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        });
        let name = reqwest::dns::Name::from_str("localhost").expect("name");
        assert!(deny.resolve(name).await.is_err());

        let allow = PolicyResolver(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let name = reqwest::dns::Name::from_str("localhost").expect("name");
        let addrs = allow.resolve(name).await.expect("allowed");
        assert!(addrs.count() > 0);
    }

    /// a host the operator lists reaches a private address with
    /// private egress denied, an unlisted one does not, and no listing opens
    /// the local host or instance metadata. An address literal is no name.
    #[test]
    fn listed_hosts_reach_private_peers_and_nothing_else() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().expect("ip");
        let hosts: &'static [String] = vec![
            "gateway.ctx.svc.cluster.local".to_owned(),
            "peer".to_owned(),
            "localhost".to_owned(),
            "10.0.0.5".to_owned(),
        ]
        .leak();
        let p = EgressPolicy {
            allow_private: false,
            private_hosts: hosts,
        };
        assert!(p.admits("gateway.ctx.svc.cluster.local", ip("10.43.0.12")));
        assert!(p.admits("Gateway.CTX.svc.cluster.local.", ip("10.43.0.12")));
        assert!(p.admits("peer", ip("fd00::12")));
        assert!(
            p.admits("unlisted", ip("93.184.216.34")),
            "public stays open"
        );
        assert!(!p.admits("unlisted", ip("10.43.0.12")));
        assert!(!p.admits("gateway.ctx.svc.cluster.local.evil", ip("10.43.0.12")));
        for local in [
            "127.0.0.1",
            "127.9.9.9",
            "0.0.0.0",
            "::1",
            "::",
            "::ffff:127.0.0.1",
        ] {
            assert!(!p.admits("peer", ip(local)), "{local}");
            assert!(!p.admits("localhost", ip(local)), "{local}");
        }
        for metadata in ["169.254.169.254", "100.100.100.200", "fd00:ec2::254"] {
            assert!(!p.admits("peer", ip(metadata)), "{metadata}");
        }
        // a literal is judged by its range, even when the list carries it
        assert!(!p.admits("10.0.0.5", ip("10.0.0.5")));
        assert!(!p.admits("[fd00::12]", ip("fd00::12")));
        // unset is today's behaviour
        let open = EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        };
        assert!(open.admits("anything", ip("10.43.0.12")));
        assert!(!open.admits("anything", ip("169.254.169.254")));
    }

    #[test]
    fn the_private_hosts_list_parses_names_only() {
        assert_eq!(
            EgressPolicy::private_hosts_from(Some(
                " Gateway.ctx.svc.cluster.local. , ,peer,,10.0.0.1,[::1], ::1 "
            )),
            vec![
                "gateway.ctx.svc.cluster.local".to_owned(),
                "peer".to_owned()
            ]
        );
        assert!(EgressPolicy::private_hosts_from(None).is_empty());
        assert!(EgressPolicy::private_hosts_from(Some(" , ")).is_empty());
    }

    /// A listed name still dials nothing on the local host: the resolver and
    /// the pre-flight check both refuse `localhost` listed.
    #[tokio::test]
    async fn a_listed_name_never_opens_the_local_host() {
        use reqwest::dns::Resolve;
        use std::str::FromStr;
        let hosts: &'static [String] = vec!["localhost".to_owned()].leak();
        let p = EgressPolicy {
            allow_private: false,
            private_hosts: hosts,
        };
        let name = reqwest::dns::Name::from_str("localhost").expect("name");
        assert!(PolicyResolver(p).resolve(name).await.is_err());
        assert!(p.check_host("localhost", 80).await.is_err());
    }

    /// 5.5.6: "When a remote JSON-LD @context referenced by an incoming
    /// request is not available … LdContextNotAvailable. If the remote
    /// JSON-LD @context is invalid … BadRequestData." Unreachable → 503/504
    /// class; fetched-but-invalid content (not JSON, or no @context member)
    /// → BadRequestData.
    #[tokio::test]
    async fn clause_5_5_6_unavailable_vs_invalid_remote_context() {
        let serve = |body: &'static str| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    use tokio::io::AsyncWriteExt;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    read_head(&mut sock).await;
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                }
            });
            addr
        };
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        // unreachable → LdContextNotAvailable
        let err = loader
            .resolve(&Value::String("http://127.0.0.1:9/ctx.jsonld".into()))
            .await
            .expect_err("unreachable context");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "unavailable → LdContextNotAvailable, got {err:?}"
        );
        // served but not a JSON document → BadRequestData
        let addr = serve("this is { not json").await;
        let err = loader
            .resolve(&Value::String(format!("http://{addr}/ctx.jsonld")))
            .await
            .expect_err("non-JSON context document");
        assert!(
            matches!(err, NgsiError::BadRequestData(_)),
            "invalid (non-JSON) → BadRequestData, got {err:?}"
        );
        // served JSON without an @context member → BadRequestData
        let addr = serve(r#"{"note": "no context here"}"#).await;
        let err = loader
            .resolve(&Value::String(format!("http://{addr}/ctx.jsonld")))
            .await
            .expect_err("JSON without @context member");
        assert!(
            matches!(err, NgsiError::BadRequestData(_)),
            "invalid (no @context member) → BadRequestData, got {err:?}"
        );
    }

    /// reqwest is compiled provider-less, and a client built while no rustls
    /// crypto provider is installed does not error — it PANICS inside
    /// `build()`. The one constructor installs ring first, so every client in
    /// the broker is buildable; a feature change that drops the install fails
    /// here instead of at the first outbound request in production.
    #[test]
    fn a_client_builds_with_no_crypto_provider_installed_beforehand() {
        assert!(
            client_builder(EgressPolicy {
                allow_private: true,
                private_hosts: &[],
            })
            .build()
            .is_ok(),
            "the outbound-client constructor must install a crypto provider"
        );
    }

    /// The redirect cap is only real if it is installed on the client an open
    /// redirector actually talks to — so bounce one against a server that
    /// always redirects to itself and assert the client gives up.
    #[tokio::test]
    async fn client_builder_caps_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hops.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/loop\r\nContent-Length: 0\r\n\r\n"
                );
                use tokio::io::AsyncWriteExt;
                read_head(&mut sock).await;
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let client = client_builder(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        })
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("client");
        let err = client
            .get(format!("http://{addr}/start"))
            .send()
            .await
            .expect_err("redirect loop must not be followed forever");
        assert!(err.is_redirect(), "gave up for the redirect-cap reason");
        assert_eq!(
            hops.load(std::sync::atomic::Ordering::SeqCst),
            MAX_REDIRECTS + 1,
            "one initial request plus MAX_REDIRECTS hops"
        );
    }

    /// A trust bundle that cannot widen anything is an error naming the
    /// variable, never a line on stderr the broker boots past.
    #[test]
    fn an_unusable_extra_ca_file_is_an_error() {
        assert!(extra_ca_certs(None).expect("unset").is_empty());
        let e = extra_ca_certs(Some("/nonexistent/ca.pem")).expect_err("missing");
        assert!(e.contains("ANTARES_EXTRA_CA_FILE"), "{e}");
        let dir = std::env::temp_dir().join(format!("antares-extra-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let junk = dir.join("junk.pem");
        std::fs::write(&junk, "no certificate in here").expect("write");
        let e = extra_ca_certs(junk.to_str()).expect_err("no PEM");
        assert!(e.contains("ANTARES_EXTRA_CA_FILE"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A POST that meets a 302 must not be re-sent as a body-less GET and
    /// reported by its 2xx: the POST client hands the 302 back, while a 307
    /// (which keeps the method and the body) is still followed. The GET
    /// client follows both, as an @context fetch needs.
    #[tokio::test]
    async fn post_client_follows_only_method_keeping_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = head.lines().next().unwrap_or_default().to_owned();
                let resp = if line.contains("/found") {
                    format!("HTTP/1.1 302 Found\r\nLocation: http://{addr}/target\r\nContent-Length: 0\r\n\r\n")
                } else if line.contains("/temporary") {
                    format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/target\r\nContent-Length: 0\r\n\r\n")
                } else {
                    // the target answers 200 to any method, naming it
                    let method = line.split(' ').next().unwrap_or_default().to_owned();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{method}",
                        method.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        let policy = EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        };
        let post = post_client_builder(policy)
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("client");
        let r = post
            .post(format!("http://{addr}/found"))
            .body("payload")
            .send()
            .await
            .expect("answer");
        assert_eq!(
            r.status().as_u16(),
            302,
            "a 302 is handed back, not followed"
        );
        let r = post
            .post(format!("http://{addr}/temporary"))
            .body("payload")
            .send()
            .await
            .expect("answer");
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(r.text().await.expect("body"), "POST", "307 keeps the POST");
        // negative: the GET client still follows a 302
        let get = client_builder(policy)
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("client");
        let r = get
            .get(format!("http://{addr}/found"))
            .send()
            .await
            .expect("answer");
        assert_eq!(r.status().as_u16(), 200, "a GET follows a 302");
    }

    // SSRF: a redirect to a private IP LITERAL is refused per hop even
    // though reqwest's DNS PolicyResolver never sees IP literals. With
    // allow_private=false the redirect target (127.0.0.1) must not be followed.
    #[tokio::test]
    async fn redirect_to_private_ip_literal_is_blocked() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                // redirect to a private IP literal (self)
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/internal\r\nContent-Length: 0\r\n\r\n"
                );
                use tokio::io::AsyncWriteExt;
                read_head(&mut sock).await;
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        let client = client_builder(EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        })
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("client");
        // the initial IP-literal request connects (resolver never runs for it),
        // gets the 302, and the policy STOPS instead of following to the private
        // hop — so the server is hit exactly once and we get the 3xx back.
        let resp = client
            .get(format!("http://{addr}/start"))
            .send()
            .await
            .expect("stop returns the 3xx, not an error");
        assert_eq!(resp.status().as_u16(), 302, "redirect was not followed");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "only the initial request; the private-IP hop was refused"
        );
    }

    // SSRF: the same refusal for the IPv6 spelling of a literal. `Url`
    // returns an IPv6 host BRACKETED (`[::1]`), which `IpAddr::from_str`
    // rejects, so a hop check that parses `host_str()` as it comes waves the
    // whole IPv6 literal space through — including `[::ffff:169.254.169.254]`.
    // The redirect target here is a second server on IPv6 loopback: it must
    // never be reached.
    #[tokio::test]
    async fn redirect_to_private_ipv6_literal_is_blocked() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let target = tokio::net::TcpListener::bind("[::1]:0")
            .await
            .expect("bind v6");
        let target_addr = target.local_addr().expect("addr");
        let reached = Arc::new(AtomicUsize::new(0));
        let hit = reached.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = target.accept().await {
                hit.fetch_add(1, Ordering::SeqCst);
                use tokio::io::AsyncWriteExt;
                read_head(&mut sock).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });

        let entry = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let entry_addr = entry.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = entry.accept().await {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://[::1]:{}/internal\r\nContent-Length: 0\r\n\r\n",
                    target_addr.port()
                );
                use tokio::io::AsyncWriteExt;
                read_head(&mut sock).await;
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let client = client_builder(EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        })
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("client");
        let resp = client
            .get(format!("http://{entry_addr}/start"))
            .send()
            .await
            .expect("stop returns the 3xx, not an error");
        assert_eq!(resp.status().as_u16(), 302, "redirect was not followed");
        assert_eq!(
            reached.load(Ordering::SeqCst),
            0,
            "the IPv6-literal hop was followed into loopback"
        );
    }

    #[tokio::test]
    async fn core_context_has_ngsi_terms() {
        let l = Loader::new();
        let c = l.core();
        assert_eq!(
            c.expand_key("location"),
            "https://uri.etsi.org/ngsi-ld/location"
        );
        assert_eq!(
            c.expand_key("unknownTerm"),
            "https://uri.etsi.org/ngsi-ld/default-context/unknownTerm"
        );
        assert_eq!(
            c.compact_iri("https://uri.etsi.org/ngsi-ld/location"),
            "location"
        );
    }

    #[test]
    fn cache_lifetime_from_headers() {
        // 6.3.16: Cache-Control wins, no-store/no-cache = immediately stale,
        // Expires as the fallback, neither = cache until evicted.
        assert_eq!(
            ttl_from_headers(Some("max-age=60"), None),
            Some(std::time::Duration::from_secs(60))
        );
        assert_eq!(
            ttl_from_headers(Some("public, max-age=5, immutable"), None),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            ttl_from_headers(Some("no-store"), None),
            Some(std::time::Duration::ZERO)
        );
        // 6.3.16 names "a max-age or s-maxage response directive"; the broker
        // is a shared cache, so s-maxage wins over max-age when both appear.
        assert_eq!(
            ttl_from_headers(Some("s-maxage=120"), None),
            Some(std::time::Duration::from_secs(120))
        );
        assert_eq!(
            ttl_from_headers(Some("max-age=60, s-maxage=120"), None),
            Some(std::time::Duration::from_secs(120))
        );
        assert_eq!(ttl_from_headers(None, None), None);
        let past = ttl_from_headers(None, Some("Tue, 01 Jan 2019 00:00:00 GMT"));
        assert_eq!(
            past,
            Some(std::time::Duration::ZERO),
            "past Expires = stale"
        );
        let future = ttl_from_headers(None, Some("Fri, 01 Jan 2100 00:00:00 GMT"));
        assert!(future.expect("parsed") > std::time::Duration::from_secs(3600));
        // RFC 7234 5.3: an invalid Expires, "0" above all, is already expired,
        // never "no lifetime" (which would cache until evicted).
        for bad in ["0", "-1", "soon", ""] {
            assert_eq!(
                ttl_from_headers(None, Some(bad)),
                Some(std::time::Duration::ZERO),
                "Expires: {bad:?} = stale"
            );
        }
        // the obsolete HTTP-date formats a recipient must accept still parse
        for obsolete in ["Friday, 01-Jan-38 00:00:00 GMT", "Fri Jan  1 00:00:00 2100"] {
            assert!(
                ttl_from_headers(None, Some(obsolete)).expect("a lifetime")
                    > std::time::Duration::from_secs(3600),
                "{obsolete:?} is a future date"
            );
        }
        // Header values are remote input; an unclamped lifetime overflows
        // Instant arithmetic when added to now(). Both paths clamp to a year.
        let year = std::time::Duration::from_secs(31_536_000);
        assert_eq!(
            ttl_from_headers(Some("max-age=18446744073709551615"), None),
            Some(year),
            "huge max-age clamps to one year"
        );
        assert_eq!(
            ttl_from_headers(None, Some("Fri, 01 Jan 2100 00:00:00 GMT")),
            Some(year),
            "far-future Expires clamps to one year"
        );
    }

    #[tokio::test]
    async fn egress_policy_denies_private_ranges() {
        let deny = EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        };
        for host in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.9",
            "172.16.5.5",
            "169.254.169.254",
            "localhost",
            "::1",
            "0.0.0.0",
            // IPv4-mapped IPv6 forms of private targets must not slip
            // past the v6 arm — same destinations, different spelling.
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.1.2.3",
        ] {
            assert!(
                deny.check_host(host, 80).await.is_err(),
                "{host} must be denied"
            );
        }
        assert!(
            deny.check_host("93.184.216.34", 443).await.is_ok(),
            "public IP allowed"
        );
        assert!(
            deny.check_host("::ffff:8.8.8.8", 443).await.is_ok(),
            "IPv4-mapped public IP allowed"
        );
        let allow = EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        };
        assert!(allow.check_host("127.0.0.1", 80).await.is_ok());
        // ...but the instance-metadata range is refused even then: allowing
        // private egress is a development convenience, handing out cloud
        // credentials is not part of it.
        for host in [
            "169.254.169.254",
            "169.254.170.2",
            "::ffff:169.254.169.254",
            "::169.254.169.254",
        ] {
            let err = allow
                .check_host(host, 80)
                .await
                .expect_err("{host} must be denied whatever the private-egress setting");
            assert!(err.contains("metadata"), "{host}: {err}");
        }
    }

    /// 5.13.5.4 Delete and Reload: on reload the broker re-downloads BEFORE
    /// removing — a failed or invalid download raises LdContextNotAvailable
    /// and "the operation ends without removing the existing @context"; a
    /// successful download replaces it.
    #[tokio::test]
    async fn clause_5_13_5_4_reload_keeps_existing_on_failure_replaces_on_success() {
        // switchable mock: Some(body) → 200 with that body, None → 500
        let body = Arc::new(std::sync::Mutex::new(Some(
            r#"{"@context":{"speed":"https://a.example/speed"}}"#.to_string(),
        )));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let served = body.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::AsyncWriteExt;
                let b = served.lock().expect("lock").clone();
                let resp = match b {
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nContent-Length: {}\r\n\r\n{b}",
                        b.len()
                    ),
                    None => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n"
                        .to_string(),
                };
                read_head(&mut sock).await;
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let url = format!("http://{addr}/ctx.jsonld");
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let ctx = loader
            .resolve(&Value::String(url.clone()))
            .await
            .expect("initial fetch");
        assert_eq!(ctx.expand_key("speed"), "https://a.example/speed");

        // download fails → LdContextNotAvailable, the existing copy stays
        // usable even through a fresh (uncached) resolution shape
        *body.lock().expect("lock") = None;
        let err = loader.refetch(&url).await.expect_err("failed reload");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "download failure → LdContextNotAvailable, got {err:?}"
        );
        let ctx = loader
            .resolve(&serde_json::json!([url.clone()]))
            .await
            .expect("existing copy kept after failed reload");
        assert_eq!(ctx.expand_key("speed"), "https://a.example/speed");

        // invalid content → LdContextNotAvailable (5.13.5.4 — not the 5.5.6
        // BadRequestData used outside reload), existing copy kept
        *body.lock().expect("lock") = Some(r#"{"note":"no @context member"}"#.to_string());
        let err = loader.refetch(&url).await.expect_err("invalid reload");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "invalid content → LdContextNotAvailable, got {err:?}"
        );
        let ctx = loader
            .resolve(&Value::String(url.clone()))
            .await
            .expect("existing copy kept after invalid reload");
        assert_eq!(ctx.expand_key("speed"), "https://a.example/speed");

        // success → "the existing @context is replaced with the newly
        // downloaded one"
        *body.lock().expect("lock") =
            Some(r#"{"@context":{"speed":"https://b.example/speed"}}"#.to_string());
        loader.refetch(&url).await.expect("successful reload");
        let ctx = loader
            .resolve(&Value::String(url))
            .await
            .expect("resolve after reload");
        assert_eq!(ctx.expand_key("speed"), "https://b.example/speed");
    }

    /// The response-size cap must trip WHILE the body is being read, not
    /// after the whole thing was buffered: a chunked response (no
    /// Content-Length) that never terminates would otherwise be
    /// accumulated in full before the check. The server here streams 8 MiB
    /// and closes without the final 0-chunk — the resolve must fail with
    /// the size error (cap hit mid-read), never with a read/decode error.
    #[tokio::test]
    async fn oversized_chunked_context_is_refused_at_the_cap() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                // drain the request head: closing a socket with unread data
                // pending sends RST, which discards body bytes the client
                // has not consumed yet and turns the test nondeterministic
                let mut reqbuf = vec![0u8; 4096];
                let _ = sock.read(&mut reqbuf).await;
                if sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nTransfer-Encoding: chunked\r\n\r\n",
                    )
                    .await
                    .is_err()
                {
                    continue;
                }
                let chunk = vec![b'x'; 64 * 1024];
                let head = format!("{:x}\r\n", chunk.len());
                for _ in 0..128 {
                    // stop early once the client hangs up (cap tripped)
                    if sock.write_all(head.as_bytes()).await.is_err()
                        || sock.write_all(&chunk).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        break;
                    }
                }
                // no terminating 0-chunk: the connection just closes
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let err = loader
            .resolve(&Value::String(format!("http://{addr}/big.jsonld")))
            .await
            .expect_err("oversized chunked body must be refused");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("too large"),
            "cap must fire during the read, got {msg}"
        );
    }

    /// 5.5.6: an @context is fetched again when the first connection carried
    /// no response at all. "Not available" is a statement about the document,
    /// and a connection dropped before a status line has not established it —
    /// the server here closes the first connection without writing a byte and
    /// answers the second, so the resolve returns the document. Exactly one
    /// extra attempt: a server that is really down must not be hammered.
    #[tokio::test]
    async fn a_dropped_connection_is_retried_before_the_context_is_unavailable() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    // close before any response: reqwest reports a send
                    // error, the shape a dropped connection takes
                    drop(sock);
                    continue;
                }
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"@context":{"a":"https://example.org/a"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        loader
            .resolve(&Value::String(format!("http://{addr}/c.jsonld")))
            .await
            .expect("one dropped connection is not an unavailable @context");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "the drop is retried once and no more"
        );
    }

    /// A connection that fails at once tends to fail again at once: a
    /// resolver or a route that is not answering yet recovers within a
    /// fraction of a second, not within the microseconds an immediate retry
    /// leaves it. The second attempt therefore starts no sooner than
    /// `RETRY_PAUSE` after the first connection was dropped.
    #[tokio::test]
    async fn the_second_attempt_waits_before_it_connects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accepted = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
        let seen = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let first = {
                    let mut at = seen.lock().expect("lock");
                    at.push(std::time::Instant::now());
                    at.len() == 1
                };
                if first {
                    drop(sock);
                    continue;
                }
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"@context":{"a":"https://example.org/a"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        loader
            .resolve(&Value::String(format!("http://{addr}/c.jsonld")))
            .await
            .expect("the second attempt is answered");
        let at = accepted.lock().expect("lock").clone();
        assert_eq!(at.len(), 2, "one retry: {at:?}");
        assert!(
            at[1] - at[0] >= RETRY_PAUSE,
            "the retry connected {:?} after the drop, sooner than {RETRY_PAUSE:?}",
            at[1] - at[0]
        );
    }

    /// The retry is bounded: a host that refuses every connection is reported
    /// as unavailable after the second attempt, never tried a third time.
    #[tokio::test]
    async fn a_host_that_never_answers_is_unavailable_after_one_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                drop(sock);
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let e = loader
            .resolve(&Value::String(format!("http://{addr}/c.jsonld")))
            .await
            .expect_err("a host that answers nothing is unavailable");
        assert!(
            matches!(e, NgsiError::LdContextNotAvailable(_)),
            "5.5.6: an unreachable @context is LdContextNotAvailable, got {e:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "two attempts in total, not a loop"
        );
    }

    /// The per-resolution fetch cap must stop the crawl BEFORE the network
    /// is hit past the limit — a hostile context listing many siblings
    /// must not trigger them all and only then be rejected.
    #[tokio::test]
    async fn fetch_cap_stops_crawl_before_the_limit_is_passed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = if req.starts_with("GET /root") {
                    let children: Vec<String> = (0..40)
                        .map(|i| format!("\"http://{addr}/c{i}.jsonld\""))
                        .collect();
                    format!("{{\"@context\":[{}]}}", children.join(","))
                } else {
                    r#"{"@context":{"a":"https://example.org/a"}}"#.to_string()
                };
                // Connection: close → one request per connection, so the
                // accept counter equals the number of fetches made.
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let err = loader
            .resolve(&Value::String(format!("http://{addr}/root.jsonld")))
            .await
            .expect_err("a 40-URL crawl must be rejected");
        assert!(
            matches!(err, NgsiError::BadRequestData(_)),
            "5.5.6: a client-supplied cap breach is invalid input, got {err:?}"
        );
        let n = hits.load(Ordering::SeqCst);
        assert!(n <= 33, "crawl must stop at the cap, made {n} fetches");
    }

    /// A fetch permit bounds the network fetches in flight, not the store:
    /// a write-through that does not return (a slow or stalled store) must
    /// not keep the permit, or 32 of them stall every cold @context of
    /// every Tenant behind the store instead of behind the network.
    #[tokio::test]
    async fn a_slow_write_through_does_not_hold_a_fetch_permit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"@context":{"a":"https://example.org/a"}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let loader = Arc::new(Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        }));
        let stalled = Arc::new(AtomicUsize::new(0));
        let s = Arc::clone(&stalled);
        loader.set_cache_writer(Arc::new(move |_, url, _| {
            let stall = url.contains("/slow/");
            if stall {
                s.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                if stall {
                    std::future::pending::<()>().await;
                }
            })
        }));
        for i in 0..32 {
            let l = Arc::clone(&loader);
            let url = Value::String(format!("http://{addr}/slow/{i}.jsonld"));
            tokio::spawn(async move { l.resolve(&url).await });
        }
        let t0 = Instant::now();
        while stalled.load(Ordering::SeqCst) < 32 {
            assert!(
                t0.elapsed().as_secs() < 10,
                "the 32 fetches never reached the store"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let fast = Value::String(format!("http://{addr}/fast.jsonld"));
        let got =
            tokio::time::timeout(std::time::Duration::from_secs(3), loader.resolve(&fast)).await;
        assert!(
            matches!(got, Ok(Ok(_))),
            "a cold fetch queued behind 32 stalled store writes: {got:?}"
        );
    }

    /// One resolution has one deadline. Each fetch is bounded on its own,
    /// but a client-chosen @context of `MAX_CONTEXT_URLS` references to a
    /// server that answers each one just inside that bound held the request
    /// (and a fetch permit, one at a time) for the sum of them all.
    #[tokio::test]
    async fn a_whole_resolution_is_bounded_by_one_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    // a tarpit: every answer comes, slowly
                    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                    let body = r#"{"@context":{"a":"https://example.org/a"}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        loader.set_resolve_deadline(std::time::Duration::from_millis(1_500));
        let tree = Value::Array(
            (0..8)
                .map(|i| Value::String(format!("http://{addr}/tarpit/{i}.jsonld")))
                .collect(),
        );
        let t0 = Instant::now();
        let got = loader.resolve(&tree).await;
        let took = t0.elapsed();
        assert!(
            matches!(got, Err(NgsiError::LdContextNotAvailable(_))),
            "8 slow references must end in LdContextNotAvailable: {:?}",
            got.as_ref().err()
        );
        assert!(
            took < std::time::Duration::from_millis(3_000),
            "the resolution ran {took:?}, past its 1.5 s deadline"
        );
        // under the deadline the same server resolves
        loader.set_resolve_deadline(std::time::Duration::from_secs(10));
        let one = Value::String(format!("http://{addr}/tarpit/one.jsonld"));
        assert!(loader.resolve(&one).await.is_ok());
    }

    #[test]
    fn the_resolve_deadline_parses_a_positive_millisecond_count() {
        let f = slow_factor();
        let ms = |n: u64| std::time::Duration::from_millis(n * f);
        assert_eq!(resolve_deadline_from(None), ms(30_000));
        assert_eq!(resolve_deadline_from(Some("2500")), ms(2_500));
        for bad in ["0", "-1", "abc", ""] {
            assert_eq!(resolve_deadline_from(Some(bad)), ms(30_000), "{bad:?}");
        }
    }

    /// The usage registry records client-supplied URLs — it must hold a
    /// hard size bound, not grow by one entry per distinct URL forever.
    #[tokio::test]
    async fn usage_registry_is_bounded() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        for i in 0..4100 {
            let _ = loader
                .bump_url(None, &format!("https://ctx.example/{i}.jsonld"))
                .await;
        }
        let list = loader.usage_list().await;
        assert!(
            list.len() <= 4096,
            "usage registry must stay bounded, got {} entries",
            list.len()
        );
        // eviction must sacrifice old entries, never the one just added
        assert!(
            list.iter().any(|u| u.url.ends_with("/4099.jsonld")),
            "the most recently used entry must survive eviction"
        );
    }

    /// Name resolution is on the request path and outside every client
    /// timeout: a resolver that never answers must not hold the caller, and
    /// the unanswered lookup must DENY rather than let the fetch through.
    #[tokio::test]
    async fn unanswered_dns_lookup_denies_instead_of_hanging() {
        let deny = EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        };
        let started = std::time::Instant::now();
        let err = deny
            .check_host_within(
                "ctx.example.invalid",
                443,
                std::time::Duration::from_millis(0),
            )
            .await
            .expect_err("an unanswered lookup must be denied, never allowed");
        // A resolver that answers NXDOMAIN before the zero timeout fires is a denial too.
        assert!(
            err.starts_with("resolving ctx.example.invalid: "),
            "denial names the timeout or the failed lookup: {err}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the caller must not wait on the resolver"
        );
    }

    /// The fetch cache is bounded in BYTES, not just in entries: one entry
    /// may be MAX_CONTEXT_BYTES, so an entry-only bound is no memory bound.
    #[tokio::test]
    async fn fetch_cache_holds_a_byte_budget() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let mib = 1024 * 1024;
        let doc = Value::String("x".repeat(mib));
        for i in 0..40 {
            loader
                .put_local(format!("https://ctx.example/{i}.jsonld"), doc.clone())
                .await;
        }
        let entries = loader.cache_stats()["fetched"].as_u64().expect("count");
        assert!(
            entries <= MAX_FETCHED_CACHE_BYTES / mib as u64,
            "byte budget breached: {entries} entries of 1 MiB"
        );
    }

    /// 6.3.16: "implementations shall periodically invalidate the "Cached"
    /// @contexts according to the headers mentioned above." A repeat
    /// resolution of the same @context value is served from the merged cache,
    /// so the lifetime has to be enforced THERE too or a max-age=0 document is
    /// frozen for the process lifetime.
    #[tokio::test]
    async fn merged_cache_honours_the_context_lifetime() {
        let body = Arc::new(std::sync::Mutex::new(
            r#"{"@context":{"speed":"https://a.example/speed"}}"#.to_string(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let served = body.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let b = served.lock().map(|b| b.clone()).unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/ld+json\r\nCache-Control: max-age=0\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{b}",
                    b.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let url = Value::String(format!("http://{addr}/ctx.jsonld"));
        let ctx = loader.resolve(&url).await.expect("first resolve");
        assert_eq!(ctx.expand_key("speed"), "https://a.example/speed");

        *body.lock().expect("lock") =
            r#"{"@context":{"speed":"https://b.example/speed"}}"#.to_string();
        let ctx = loader.resolve(&url).await.expect("second resolve");
        assert_eq!(
            ctx.expand_key("speed"),
            "https://b.example/speed",
            "an expired @context must be re-resolved, not served from the merged cache"
        );
    }

    /// The merged cache is keyed by the SERIALIZED user @context, which an
    /// `application/ld+json` body may carry inline up to the body cap — an
    /// entry-only bound is no memory bound when one key is megabytes.
    #[tokio::test]
    async fn merged_cache_refuses_oversized_keys() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let mut big = serde_json::Map::new();
        for i in 0..2000 {
            big.insert(
                format!("term{i:06}"),
                Value::String(format!("https://ex.example/{i:06}")),
            );
        }
        let user = Value::Object(big);
        assert!(user.to_string().len() > MAX_MERGED_KEY_BYTES);
        for _ in 0..8 {
            loader.resolve(&user).await.expect("resolve");
        }
        let stats = loader.cache_stats();
        assert_eq!(
            stats["merged"].as_u64().expect("count"),
            0,
            "an oversized inline @context must not be cached: {stats}"
        );
        // negative: a small inline @context still is.
        loader
            .resolve(&serde_json::json!({"a": "https://ex.example/a"}))
            .await
            .expect("resolve");
        assert_eq!(loader.cache_stats()["merged"].as_u64().expect("count"), 1);
    }

    /// The doc comment on `ip_is_metadata` promises the metadata range is
    /// "Refused whatever `allow_private` says" — that has to include the
    /// native IPv6 spelling of the AWS IMDS endpoint, which is a ULA and would
    /// otherwise be waved through by the default private-egress setting.
    #[tokio::test]
    async fn metadata_endpoint_is_denied_in_every_spelling() {
        let allow = EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        };
        for host in [
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "::169.254.169.254",
            "fd00:ec2::254",
            "[fd00:ec2::254]",
        ] {
            let err = allow
                .check_host(host, 80)
                .await
                .expect_err("the metadata endpoint must be denied");
            assert!(err.contains("metadata"), "{host}: {err}");
        }
    }

    /// The metadata deny is unconditional, so it has to cover every
    /// provider's endpoint and not only the `169.254.169.254` the big four
    /// share. `100.100.100.200` sits in carrier-grade NAT, which the default
    /// `allow_private: true` posture does not deny, and an IPv6-only
    /// deployment reaches the link-local endpoint through the NAT64 prefix.
    #[tokio::test]
    async fn metadata_deny_covers_the_cgnat_and_nat64_spellings() {
        let allow = EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        };
        for host in [
            "100.100.100.200",
            "[::ffff:100.100.100.200]",
            // 64:ff9b::169.254.169.254
            "[64:ff9b::a9fe:a9fe]",
        ] {
            let err = allow
                .check_host(host, 80)
                .await
                .expect_err("the metadata endpoint must be denied");
            assert!(err.contains("metadata"), "{host}: {err}");
        }
    }

    /// The merged-context cache is charged by the HEAP an entry holds, not
    /// by its terms or by counting entries: a merged Context costs ~500
    /// bytes per term (term map, compaction inverse, prefix index), and the
    /// earlier budget of 2 million terms let it pin ~1 GiB on a deployment.
    /// Contexts of 8 000 terms, a large domain vocabulary, are inserted past
    /// the budget; what the cache then holds stays inside it.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_merged_cache_is_bounded_by_heap_bytes() {
        let big = |n: usize| {
            let mut m = serde_json::Map::new();
            for i in 0..n {
                m.insert(
                    format!("someAttribute{i:06}"),
                    Value::String(format!("https://smartdatamodels.org/dataModel.X/a{i}")),
                );
            }
            let mut c = Context::default();
            c.merge_object(&m).expect("merge");
            c.freeze();
            Arc::new(c)
        };
        let cache = merged_cache();
        // one entry far under the floor still costs the floor, so a flood of
        // tiny contexts cannot turn the byte budget into an unbounded map
        cache.insert("small".into(), big(1));
        cache.run_pending_tasks();
        let floor = MAX_MERGED_CACHE_BYTES / MAX_MERGED_ENTRIES;
        assert_eq!(
            cache.weighted_size(),
            floor,
            "a small entry costs the floor"
        );
        // a large one costs the heap it holds: ~500 bytes a term
        let one = big(8_000);
        let bytes = one.heap_bytes() as u64;
        assert!(
            (8_000 * 400..=8_000 * 700).contains(&bytes),
            "8 000 terms estimated at {bytes} bytes"
        );
        // past the budget the cache evicts rather than growing
        for i in 0..64 {
            cache.insert(format!("f{i}"), big(8_000));
        }
        cache.run_pending_tasks();
        let held: u64 = cache.iter().map(|(_, c)| c.heap_bytes() as u64).sum();
        assert!(
            held <= MAX_MERGED_CACHE_BYTES,
            "the cache holds {held} bytes of contexts, budget {MAX_MERGED_CACHE_BYTES}"
        );
        assert!(
            cache.weighted_size() <= MAX_MERGED_CACHE_BYTES,
            "weighted size {} passed the budget",
            cache.weighted_size()
        );
    }

    /// 6to4 (IETF RFC 3056) is the fourth spelling that carries an IPv4
    /// destination inside an IPv6 address: `2002:V4ADDR::/48`, where the two
    /// segments after the prefix ARE the target IPv4 address. A host with a
    /// 6to4 tunnel routes `[2002:a9fe:a9fe::]` to 169.254.169.254, so the
    /// unconditional metadata deny has to unwrap it like the other three.
    #[tokio::test]
    async fn metadata_and_private_denies_cover_the_6to4_spelling() {
        let allow = EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        };
        for host in [
            // 2002:169.254.169.254::
            "[2002:a9fe:a9fe::]",
            "[2002:a9fe:a9fe:1:2:3:4:5]",
            // 2002:100.100.100.200::
            "[2002:6464:64c8::]",
        ] {
            let err = allow
                .check_host(host, 80)
                .await
                .expect_err("the metadata endpoint must be denied");
            assert!(err.contains("metadata"), "{host}: {err}");
        }
        let deny = EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        };
        for host in [
            // 2002:127.0.0.1::
            "[2002:7f00:1::]",
            // 2002:10.1.1.1::
            "[2002:a01:101::]",
            // 2002:192.168.0.1::
            "[2002:c0a8:1::]",
        ] {
            let err = deny
                .check_host(host, 80)
                .await
                .expect_err("a 6to4 address standing for a private IPv4 must be denied");
            assert!(err.contains("denied"), "{host}: {err}");
        }
        // the prefix alone denies nothing: 2002:5db8:d822:: stands for the
        // public 93.184.216.34 and stays reachable
        deny.check_host("[2002:5db8:d822::]", 80)
            .await
            .expect("a 6to4 address for a public IPv4 is public");
    }

    /// ADR-0010 makes `allow_private: false` the internet-facing posture, so
    /// the classifier has to cover the ranges an internal service actually
    /// sits on: carrier-grade NAT (RFC 6598), `0.0.0.0/8`, which a Linux
    /// stack routes to the local host, the IETF assignment and benchmarking
    /// blocks, the reserved space above `240.0.0.0`, and the NAT64 prefix
    /// (RFC 6052), which translates straight back to an IPv4 target.
    #[tokio::test]
    async fn private_deny_covers_the_ranges_internal_services_sit_on() {
        let deny = EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        };
        for host in [
            "100.64.0.1",
            "100.127.255.254",
            "0.1.2.3",
            "192.0.0.8",
            "198.18.0.1",
            "240.0.0.1",
            "[::ffff:100.64.0.1]",
            // 64:ff9b::10.1.1.1
            "[64:ff9b::a01:101]",
        ] {
            let err = deny
                .check_host(host, 80)
                .await
                .expect_err("an internal-range destination must be denied");
            assert!(err.contains("denied"), "{host}: {err}");
        }
        // the widening stops at the public internet: 100.128.0.0 is the first
        // address above carrier-grade NAT and stays reachable.
        for host in ["93.184.216.34", "100.128.0.1", "[2606:2800:220::1]"] {
            deny.check_host(host, 80)
                .await
                .unwrap_or_else(|e| panic!("{host} is public and must pass: {e}"));
        }
    }

    /// The denial text is returned to the client verbatim in the RFC 7807
    /// `detail`, so naming the address a hostname resolved to turns the
    /// request parameter into an internal-DNS oracle.
    #[tokio::test]
    async fn private_range_denial_does_not_name_the_resolved_address() {
        let deny = EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        };
        // A NAME that resolves privately takes the resolver path — the one
        // that used to embed the answer. Where the name does not resolve the
        // message is the lookup error, which leaks nothing.
        let err = deny
            .check_host("ip6-localhost", 80)
            .await
            .expect_err("a name resolving into a private range is denied");
        assert!(
            !err.contains("::1") && !err.contains("127.0.0.1"),
            "leaked the resolved address: {err}"
        );
        for host in ["10.1.2.3", "127.0.0.1"] {
            // an IP LITERAL is the client's own input — echoing it back leaks
            // nothing it did not already know.
            let err = deny.check_host(host, 80).await.expect_err("denied");
            assert!(err.contains("private range"), "{host}: {err}");
        }
    }

    /// 5.5.6 assigns 504 LdContextNotAvailable to a remote @context that "is
    /// not available" and BadRequestData to one that "is invalid". Nested
    /// arrays and an over-long reference tree are entirely client-supplied and
    /// touch no network, so they are the invalid case — a client must not be
    /// able to mint gateway errors on demand.
    #[tokio::test]
    async fn client_side_context_caps_are_bad_request_not_gateway_errors() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let mut nested = serde_json::json!(["x"]);
        for _ in 0..12 {
            nested = Value::Array(vec![nested]);
        }
        let err = loader
            .resolve(&nested)
            .await
            .expect_err("a too-deep @context must be rejected");
        assert!(
            matches!(err, NgsiError::BadRequestData(_)),
            "an over-nested @context is invalid input, got {err:?}"
        );
    }

    /// A security switch that only understands one spelling silently gives
    /// the operator the opposite of the intent.
    #[test]
    fn egress_switch_ignores_case_and_whitespace() {
        for v in [
            "false", "FALSE", "False", " false ", "0", " 0\t", "off", "OFF", "no", " No ",
        ] {
            assert!(
                !EgressPolicy::allow_private_from(Some(v)),
                "{v:?} must turn the private-egress deny ON"
            );
        }
        for v in ["true", "1", "", "yes"] {
            assert!(
                EgressPolicy::allow_private_from(Some(v)),
                "{v:?} must leave private egress allowed"
            );
        }
        assert!(
            EgressPolicy::allow_private_from(None),
            "unset means allowed"
        );
        for v in ["of", "fasle", "deny"] {
            assert!(
                !EgressPolicy::allow_private_from(Some(v)),
                "{v:?} is no switch value and must not allow private egress"
            );
        }
    }

    /// The published posture is part of the switch. SECURITY.md told a reader
    /// private ranges were denied by default while this function allows them,
    /// which reads as an SSRF guard that is on when it is off — and an
    /// operator auditing the broker from that page would never set the
    /// variable. The default lives in one place, here, so the two documents
    /// that state it are checked against it here too.
    #[test]
    fn the_documented_egress_default_is_the_compiled_one() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let book = std::fs::read_to_string(format!("{root}/docs/src/configuration.md"))
            .expect("the configuration chapter");
        let row = book
            .lines()
            .find(|l| l.starts_with("| `ANTARES_EGRESS_ALLOW_PRIVATE` |"))
            .expect("the variable has no row in the configuration table");
        let stated = row
            .split('|')
            .nth(2)
            .expect("the default column")
            .trim()
            .trim_matches('`');
        assert_eq!(
            stated.parse::<bool>().ok(),
            Some(EgressPolicy::allow_private_from(None)),
            "the chapter states {stated:?} as the default"
        );

        let policy =
            std::fs::read_to_string(format!("{root}/SECURITY.md")).expect("the security policy");
        assert!(
            !policy.contains("private-range deny by default"),
            "SECURITY.md claims a deny-by-default this switch does not implement"
        );
        assert!(
            policy.contains("ANTARES_EGRESS_ALLOW_PRIVATE=false"),
            "SECURITY.md must name the switch that turns the deny on"
        );
    }

    /// A locally hosted @context is stored "for the Tenant" that added it
    /// (5.13.1, 5.13.2.4) and 5.5.10 makes the Tenant the boundary an
    /// operation applies within: another Tenant naming the same URL must not
    /// have its payload expanded by those mappings. The URL is on a dead
    /// port, so a resolution that succeeds can only have come from the local
    /// entry — and for a foreign Tenant the @context is simply not available
    /// (5.5.6).
    #[tokio::test]
    async fn clause_5_13_1_hosted_context_is_private_to_its_tenant() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let alpha = TenantId::new("alpha").expect("tenant");
        let beta = TenantId::new("beta").expect("tenant");
        let url = Value::String(
            "http://127.0.0.1:9/ngsi-ld/v1/jsonldContexts/2f2e1a00-0000-4000-8000-000000000001"
                .to_owned(),
        );
        loader
            .put_local_for(
                &alpha,
                url.as_str().expect("url").to_owned(),
                serde_json::json!({"secret": "https://alpha.example/secret"}),
            )
            .await;

        let ctx = loader
            .resolve_for(&alpha, &url)
            .await
            .expect("the owning Tenant resolves its own @context");
        assert_eq!(ctx.expand_key("secret"), "https://alpha.example/secret");

        let err = loader
            .resolve_for(&beta, &url)
            .await
            .expect_err("another Tenant must not resolve a @context it does not own");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "a foreign Hosted @context is not available, got {err:?}"
        );
        // and nothing of the owner's mappings reaches the other Tenant by way
        // of the merged-context cache either
        let ctx = loader
            .resolve_for(
                &beta,
                &serde_json::json!({"other": "https://beta.example/other"}),
            )
            .await
            .expect("resolve");
        assert_eq!(
            ctx.expand_key("secret"),
            "https://uri.etsi.org/ngsi-ld/default-context/secret",
            "the owner's term mapping must not expand another Tenant's payload"
        );
    }

    /// The merged cache is keyed by the user @context alone, so the Tenant
    /// gate on a hit is the ONLY thing keeping one Tenant's locally stored
    /// mappings out of another Tenant's resolution — and it reads the
    /// ownership off the document cache, a bounded LRU that evicts under
    /// load. A source document that is no longer there has unknown
    /// ownership, which is not the same as public: the hit must be rebuilt,
    /// not handed over.
    #[tokio::test]
    async fn an_evicted_source_document_does_not_open_a_merged_hit_to_another_tenant() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let alpha = TenantId::new("alpha").expect("tenant");
        let beta = TenantId::new("beta").expect("tenant");
        // dead port: nothing can be re-fetched, so anything served can only
        // have come from the caches under test
        let url =
            "http://127.0.0.1:9/ngsi-ld/v1/jsonldContexts/3f3e1a00-0000-4000-8000-000000000003";
        let user = Value::String(url.to_owned());
        loader
            .put_local_for(
                &alpha,
                url.to_owned(),
                serde_json::json!({"secret": "https://alpha.example/secret"}),
            )
            .await;
        let ctx = loader
            .resolve_for(&alpha, &user)
            .await
            .expect("the owning Tenant resolves its own @context");
        assert_eq!(ctx.expand_key("secret"), "https://alpha.example/secret");

        // the document leaves the bounded cache; the merged entry it fed
        // stays, as an LRU eviction leaves it
        loader.fetched.invalidate(url);

        match loader.resolve_for(&beta, &user).await {
            Err(_) => {}
            Ok(ctx) => assert_ne!(
                ctx.expand_key("secret"),
                "https://alpha.example/secret",
                "another Tenant's mappings were served from the merged cache"
            ),
        }
    }

    /// Adding one @context must not throw away every Tenant's merged
    /// contexts: the merged entries built FROM the written document are
    /// dropped (a rewritten @context is never served stale) and the rest —
    /// another Tenant's warm context included — stay.
    #[tokio::test]
    async fn hosted_context_write_keeps_unrelated_merged_contexts() {
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let alpha = TenantId::new("alpha").expect("tenant");
        let beta = TenantId::new("beta").expect("tenant");
        let base = "http://127.0.0.1:9/ngsi-ld/v1/jsonldContexts";
        let a_url = format!("{base}/aaaa1111-0000-4000-8000-000000000001");
        let b_url = format!("{base}/bbbb2222-0000-4000-8000-000000000002");
        loader
            .put_local_for(
                &alpha,
                a_url.clone(),
                serde_json::json!({"speed": "https://a.example/v1"}),
            )
            .await;
        loader
            .put_local_for(
                &beta,
                b_url.clone(),
                serde_json::json!({"level": "https://b.example/level"}),
            )
            .await;
        loader
            .resolve_for(&alpha, &Value::String(a_url.clone()))
            .await
            .expect("alpha resolves its own @context");
        loader
            .resolve_for(&beta, &Value::String(b_url.clone()))
            .await
            .expect("beta resolves its own @context");
        assert_eq!(loader.cache_stats()["merged"].as_u64(), Some(2));

        // alpha adds an UNRELATED @context: no merged context was built from
        // it, so nothing may be discarded
        loader
            .put_local_for(
                &alpha,
                format!("{base}/cccc3333-0000-4000-8000-000000000003"),
                serde_json::json!({"other": "https://a.example/other"}),
            )
            .await;
        assert_eq!(
            loader.cache_stats()["merged"].as_u64(),
            Some(2),
            "one Tenant's @context write must not flush another Tenant's merged context"
        );

        // correctness first: rewriting a document a merged context WAS built
        // from drops that entry, so the new mappings are the ones served
        loader
            .put_local_for(
                &alpha,
                a_url.clone(),
                serde_json::json!({"speed": "https://a.example/v2"}),
            )
            .await;
        let ctx = loader
            .resolve_for(&alpha, &Value::String(a_url))
            .await
            .expect("resolve after rewrite");
        assert_eq!(
            ctx.expand_key("speed"),
            "https://a.example/v2",
            "a rewritten @context must never be served from the merged cache"
        );
        let ctx = loader
            .resolve_for(&beta, &Value::String(b_url))
            .await
            .expect("beta's merged context survived");
        assert_eq!(ctx.expand_key("level"), "https://b.example/level");
    }

    #[tokio::test]
    async fn pinned_versions_resolve_without_network() {
        let l = Loader::new();
        for v in ["1.3", "1.4", "1.5", "1.6", "1.7", "1.8", "1.9"] {
            let url = format!("https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v{v}.jsonld");
            let ctx = l.resolve(&Value::String(url)).await.expect("resolve");
            assert_eq!(
                ctx.expand_key("observedAt"),
                "https://uri.etsi.org/ngsi-ld/observedAt"
            );
        }
    }

    /// 4.4, V1.9.1: "The NGSI-LD Core @context is publicly available at
    /// `https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v1.9.jsonld` and
    /// shall contain all the terms as mandated by annex B." A request that
    /// names no @context of its own is answered under that document alone,
    /// so the terms V1.9 added have to expand from the implicit core — not
    /// only when a client spells the v1.9 URL out. Under an older core they
    /// fall through @vocab into the default context, and a member the broker
    /// itself renders (`Snapshot`, `valueType`, `orderBy`) then carries a
    /// name no other implementation reads as the core term.
    #[tokio::test]
    async fn the_implicit_core_context_is_the_one_v1_9_1_names() {
        assert_eq!(
            CORE_CONTEXT,
            "https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v1.9.jsonld"
        );
        let core = Loader::new().core();
        for (term, iri) in [
            ("Snapshot", "https://uri.etsi.org/ngsi-ld/Snapshot"),
            ("EntityMap", "https://uri.etsi.org/ngsi-ld/EntityMap"),
            ("valueType", "https://uri.etsi.org/ngsi-ld/hasValueType"),
            ("objectLists", "https://uri.etsi.org/ngsi-ld/hasObjectLists"),
            ("notifiedAt", "https://uri.etsi.org/ngsi-ld/notifiedAt"),
        ] {
            assert_eq!(
                core.expand_key(term),
                iri,
                "{term} must expand to its Annex B IRI, not through @vocab"
            );
        }
        // TS 104 175 Annex B scopes these, so at top level they are not core
        // terms and expand through @vocab like any other name.
        for term in [
            "orderBy",
            "collation",
            "aggrMethods",
            "status",
            "format",
            "data",
        ] {
            assert_eq!(
                core.expand_key(term),
                format!("https://uri.etsi.org/ngsi-ld/default-context/{term}"),
                "{term} is not a top-level core term"
            );
        }
    }

    /// TS 104 175 Annex B is the document the v1.9 URL resolves to (5.3.2.1
    /// keeps the URL): 149 top-level members, 23 of them carrying a scoped
    /// context, and the 61 CIM 009 top-level terms it scopes are gone from
    /// the top level.
    #[test]
    fn pinned_v1_9_core_matches_ts_104175_annex_b() {
        let core = pinned(CORE_CONTEXT).expect("pinned core");
        let top = core.as_object().expect("an object @context");
        assert_eq!(top.len(), 149, "Annex B top-level members");
        let mut scoped: Vec<&str> = top
            .iter()
            .filter(|(_, d)| d.get("@context").is_some())
            .map(|(t, _)| t.as_str())
            .collect();
        scoped.sort_unstable();
        assert_eq!(
            scoped,
            [
                "Attribute",
                "AttributeList",
                "ContextSourceIdentity",
                "ContextSourceNotification",
                "ContextSourceRegistration",
                "EntityType",
                "EntityTypeInfo",
                "EntityTypeList",
                "Feature",
                "FeatureCollection",
                "Notification",
                "Query",
                "Subscription",
                "endpoint",
                "geoQ",
                "information",
                "management",
                "managementInterval",
                "ngsildproof",
                "notUpdated",
                "notification",
                "observationInterval",
                "temporalQ",
            ]
        );
        for term in [
            "status", "format", "data", "attrs", "join", "timerel", "geometry", "accept",
        ] {
            assert!(!top.contains_key(term), "{term} is scoped only in Annex B");
        }
    }

    /// TS 104 175 5.2.5: a term the core @context defines only inside a
    /// scope may be redefined by a user @context ("still discouraged"); the
    /// top-level core terms stay protected (4.4).
    #[tokio::test]
    async fn a_scoped_core_term_may_be_redefined_by_a_user_context() {
        let ctx = Loader::new()
            .resolve(&serde_json::json!({
                "status": "https://example.org/status",
                "location": "https://example.org/location"
            }))
            .await
            .expect("resolve");
        assert_eq!(ctx.expand_key("status"), "https://example.org/status");
        assert_eq!(ctx.compact_iri("https://example.org/status"), "status");
        assert_eq!(
            ctx.expand_key("location"),
            "https://uri.etsi.org/ngsi-ld/location",
            "a top-level core term stays protected"
        );
    }

    /// Annex B (normative), V1.9.1: the core @context served for the v1.9
    /// URL is that version's document. The terms V1.9 added are the test —
    /// a v1.8 document under the v1.9 name expands every one of them
    /// through the @vocab fallback into the default context instead, and
    /// the broker then does not see a core member at all.
    #[tokio::test]
    async fn the_v1_9_core_context_carries_the_terms_v1_9_added() {
        let l = Loader::new();
        let ctx = l
            .resolve(&Value::String(
                "https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v1.9.jsonld".into(),
            ))
            .await
            .expect("resolve");
        for term in [
            "Snapshot",
            "SnapshotNotification",
            "ExecutionResultDetails",
            // aggrMethods, aggrParams, aggrPeriodDuration, ordering: scoped
            // under temporalQ and Query by TS 104 175 Annex B; collation and
            // orderBy: gone from it
            "lastUsedAt",
            "ngsildproof",
            "problemDetails",
            "resultStatus",
            "snapshotId",
            "snapshotLifetime",
            "snapshotPriority",
            "snapshotStatus",
        ] {
            assert_eq!(
                ctx.expand_key(term),
                format!("https://uri.etsi.org/ngsi-ld/{term}"),
                "{term} must expand to its Annex B IRI, not through @vocab"
            );
        }
        // renamed by the V1.9 annex, and the rename is only visible if the
        // document under the v1.9 name really is the v1.9 one.
        assert_eq!(
            ctx.expand_key("objectLists"),
            "https://uri.etsi.org/ngsi-ld/hasObjectLists"
        );
        let terms = |url: &str| {
            pinned(url)
                .and_then(|c| c.as_object().cloned())
                .expect("pinned document")
        };
        let v19 = terms("https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v1.9.jsonld");
        let v18 = terms("https://uri.etsi.org/ngsi-ld/v1/ngsi-ld-core-context-v1.8.jsonld");
        for gone in ["objectsLists", "geometryProperty"] {
            assert!(v18.contains_key(gone), "{gone} belongs to the v1.8 annex");
            assert!(
                !v19.contains_key(gone),
                "{gone} is not in the V1.9 annex; the v1.9 document is a copy of v1.8"
            );
        }
        assert!(!v18.contains_key("Snapshot"), "v1.8 predates Snapshot");
    }
}

/// The broker's hooks (write-through, usage bump, hosted lookup) and the
/// fetch outcomes a loopback server can produce, against one loader.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod hooks {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    async fn serve() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ttl_hits = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = req.split_whitespace().nth(1).unwrap_or("").to_owned();
                let (headers, body) = match path.as_str() {
                    "/a.jsonld" => ("", r#"{"@context":{"a":"https://e.org/a"}}"#.to_owned()),
                    "/nested.jsonld" => (
                        "",
                        r#"{"@context":["rel.jsonld",{"n":"https://e.org/n"}]}"#.to_owned(),
                    ),
                    "/rel.jsonld" => ("", r#"{"@context":{"r":"https://e.org/r"}}"#.to_owned()),
                    "/ttl.jsonld" => {
                        let i = ttl_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            "Cache-Control: max-age=0\r\n",
                            format!(r#"{{"@context":{{"t":"https://e.org/t{i}"}}}}"#),
                        )
                    }
                    _ => ("", String::new()),
                };
                let resp = if path == "/big" {
                    "HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n{}".to_owned()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn hooks_and_fetch_outcomes() {
        let _ = Loader::default();
        let base = serve().await;
        let loader = Loader::with_policy(EgressPolicy {
            allow_private: true,
            private_hosts: &[],
        });
        let writes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&writes);
        loader.set_cache_writer(Arc::new(move |_, _, _| {
            w.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }));
        // the shared row of every URL is gone while `gone` is set; with
        // `only_a` too, only a.jsonld's
        let gone = Arc::new(AtomicBool::new(false));
        let only_a = Arc::new(AtomicBool::new(false));
        let (g, o) = (Arc::clone(&gone), Arc::clone(&only_a));
        loader.set_usage_bump(Arc::new(move |_, url| {
            let hit = !o.load(Ordering::SeqCst) || url.ends_with("/a.jsonld");
            let exists = !(g.load(Ordering::SeqCst) && hit);
            Box::pin(async move { exists })
        }));
        let alpha = TenantId::new("alpha").expect("tenant");
        let beta = TenantId::new("beta").expect("tenant");
        let owner = alpha.clone();
        loader.set_local_lookup(Arc::new(move |_, url| {
            let hit = url.ends_with("/hosted").then(|| {
                (
                    Some(owner.clone()),
                    serde_json::json!({"h": "https://e.org/h"}),
                )
            });
            Box::pin(async move { hit })
        }));

        let a = Value::String(format!("{base}/a.jsonld"));
        let ctx = loader.resolve(&a).await.expect("fetch");
        assert_eq!(ctx.expand_key("a"), "https://e.org/a");
        assert_eq!(
            writes.load(Ordering::SeqCst),
            1,
            "a fresh fetch is written through"
        );
        loader.resolve(&a).await.expect("merged hit");
        // the shared row was deleted elsewhere: the warm copy is not served,
        // the rebuild fetches it, and the counted use, still finding no row,
        // fetches and writes it once more
        gone.store(true, Ordering::SeqCst);
        loader.resolve(&a).await.expect("rebuilt");
        assert_eq!(writes.load(Ordering::SeqCst), 3);
        // one of two documents gone: the other one is counted once
        let both = serde_json::json!([a.clone(), format!("{base}/rel.jsonld")]);
        gone.store(false, Ordering::SeqCst);
        loader.resolve(&both).await.expect("both");
        gone.store(true, Ordering::SeqCst);
        only_a.store(true, Ordering::SeqCst);
        loader.resolve(&both).await.expect("both rebuilt");
        gone.store(false, Ordering::SeqCst);
        loader.resolve_quiet(&a).await.expect("quiet");
        loader
            .resolve_quiet_for(&alpha, &a)
            .await
            .expect("quiet for");

        let ctx = loader
            .resolve(&Value::String(format!("{base}/nested.jsonld")))
            .await
            .expect("nested");
        assert_eq!(
            ctx.expand_key("r"),
            "https://e.org/r",
            "a relative reference joins its base"
        );
        assert_eq!(ctx.expand_key("n"), "https://e.org/n");

        let err = loader
            .resolve(&Value::String(format!("{base}/big")))
            .await
            .expect_err("too large");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "{err:?}"
        );

        let ttl = Value::String(format!("{base}/ttl.jsonld"));
        assert_eq!(
            loader.resolve(&ttl).await.expect("ttl").expand_key("t"),
            "https://e.org/t0"
        );
        assert_eq!(
            loader
                .resolve(&ttl)
                .await
                .expect("ttl again")
                .expand_key("t"),
            "https://e.org/t1",
            "a stale document is fetched again and the new copy wins"
        );

        let hosted = Value::String(format!("{base}/hosted"));
        let err = loader
            .resolve_for(&beta, &hosted)
            .await
            .expect_err("foreign");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "{err:?}"
        );
        let ctx = loader.resolve_for(&alpha, &hosted).await.expect("own");
        assert_eq!(ctx.expand_key("h"), "https://e.org/h");
        let err = loader
            .resolve(&hosted)
            .await
            .expect_err("no Tenant, an owned copy");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "{err:?}"
        );

        // a reload of a URL with no copy yet: nothing to keep
        let err = loader
            .refetch(&format!("{base}/missing"))
            .await
            .expect_err("empty body");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "{err:?}"
        );
        // the egress policy is asked before any connection
        let strict = Loader::with_policy(EgressPolicy {
            allow_private: false,
            private_hosts: &[],
        });
        let err = strict.resolve(&a).await.expect_err("loopback denied");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "{err:?}"
        );

        let err = loader
            .resolve(&serde_json::json!("rel.jsonld"))
            .await
            .expect_err("relative");
        assert!(
            matches!(err, NgsiError::LdContextNotAvailable(_)),
            "{err:?}"
        );
        let err = loader
            .resolve(&serde_json::json!(5))
            .await
            .expect_err("number");
        assert!(matches!(err, NgsiError::BadRequestData(_)), "{err:?}");
        loader
            .resolve(&Value::Null)
            .await
            .expect("null is the core context");

        loader
            .seed_cached(
                "http://s.example/c",
                "lid-1",
                "2020-01-01T00:00:00Z",
                serde_json::json!({"s": "https://e.org/s"}),
            )
            .await;
        assert_eq!(
            loader.usage_get("lid-1").await.map(|u| u.url),
            Some("http://s.example/c".into())
        );
        assert!(loader.usage_get("http://s.example/c").await.is_some());
        loader.usage_remove("http://s.example/c").await;
        assert!(loader.usage_get("lid-1").await.is_none());

        assert_eq!(ttl_from_headers(Some("max-age=soon"), None), None);
        assert_eq!(
            ttl_from_headers(Some("no-cache"), None),
            Some(std::time::Duration::ZERO)
        );
    }

    #[test]
    fn private_and_embedded_addresses() {
        let private = |s: &str| EgressPolicy::ip_is_private(s.parse().expect("ip"));
        for ip in [
            "169.254.1.1",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(private(ip), "{ip}");
        }
        assert!(private("198.19.0.1"));
        for ip in [
            "8.8.8.8",
            "192.1.0.1",
            "192.0.1.1",
            "198.20.0.1",
            "2001:db8::1",
            "::ffff:8.8.8.8",
            "64:ff9b:1::a00:1",
            "64:1::1",
        ] {
            assert!(!private(ip), "{ip}");
        }
    }
}
