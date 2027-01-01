//! Async DNS resolution integration (cf. the ngx_resolver waiting
//! queue and node-cache semantics): jobs ride a background thread,
//! results are collected by the heartbeat poll, and waiters suspend
//! until resolution lands. The wire protocol lives in
//! [`crate::dns`].
use super::upstream::PeerMeta;
use super::*;
use crate::config;
use crate::config::ProxyTimeouts;
use crate::parse::ParsedRequest;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

/// DNS resolution job (mirrors ngx_resolver's request unit — carried
/// by this project's background thread: `resolver` config → UDP
/// query, unconfigured → system resolver; results are collected via
/// heartbeat polling, deviation noted in docs).
pub(super) struct DnsJob {
    pub(super) id: u64,
    pub(super) host: String,
    pub(super) port: u16,
}

/// DNS resolution result (**full address list + TTL** — mirrors
/// ngx_resolver's multi-address semantics: caching + round-robin +
/// address-level failover are carried by [`DnsCache`]; TTL =
/// the `valid=` override or the response record TTL, None → cache
/// default [`DNS_CACHE_TTL`]).
pub(super) struct DnsResult {
    pub(super) id: u64,
    pub(super) result: io::Result<(Vec<SocketAddr>, Option<std::time::Duration>)>,
}

/// DNS result cache (mirrors ngx_resolver's TTL caching + multi-address
/// round-robin — a scoped implementation):
/// → TTL: entries expire (**per-entry** — `valid=` override or the
///   response record TTL; default [`DNS_CACHE_TTL`], cf.
///   ngx_resolver's node expired computation)
/// → round-robin: multiple addresses for the same host rotate per
///   request (cf. ngx_resolver's multi-address / upstream RR
///   address-level peers)
/// → failover: address-level peer_tries expansion (cf.
///   ngx_http_upstream_round_robin line 519 `peers->tries =
///   ur->naddrs` — multiple addresses = multiple peer budget; connect
///   failure → the retry mechanism rotates to the next address)
pub(super) struct DnsCache {
    pub(super) entries: HashMap<String, (Vec<SocketAddr>, std::time::Instant, std::time::Duration)>,
    /// Round-robin cursor (host → next selection index)
    pub(super) rr: HashMap<String, usize>,
}

/// DNS cache default TTL (fallback when the response carries no TTL
/// info and `valid=` is unset; cf. ngx_resolver's `r->valid == 0` path
/// with a missing response TTL).
pub(super) const DNS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

impl DnsCache {
    pub(super) fn new() -> Self {
        DnsCache {
            entries: HashMap::new(),
            rr: HashMap::new(),
        }
    }

    /// Cache selection (mirrors ngx_resolver's hit path): fresh entry
    /// → round-robin next address + address count (peer_tries budget);
    /// expired/missing → None (the caller dispatches a resolution job).
    pub(super) fn pick(&mut self, host: &str) -> Option<(SocketAddr, usize)> {
        let (addrs, expires, ttl) = self.entries.get(host)?;
        let (ttl, expires) = (*ttl, *expires);
        if expires.elapsed() >= ttl {
            self.entries.remove(host);
            self.rr.remove(host);
            return None;
        }
        let n = addrs.len();
        let idx = {
            let c = self.rr.entry(host.to_string()).or_insert(0);
            let v = *c % n;
            *c += 1;
            v
        };
        Some((addrs[idx], n))
    }

    /// All fresh addresses for a host (cf. ngx_resolver's cached
    /// address list — the failover candidate source for multi-address
    /// peers). Expired/missing → None.
    pub(super) fn all_fresh(&self, host: &str) -> Option<Vec<SocketAddr>> {
        let (addrs, expires, ttl) = self.entries.get(host)?;
        if expires.elapsed() >= *ttl {
            return None;
        }
        Some(addrs.clone())
    }

    /// Insert a resolution result into the cache (mirrors
    /// ngx_resolver's add_server/cache write). ttl = the `valid=`
    /// override or the response record TTL (None → default
    /// [`DNS_CACHE_TTL`]).
    pub(super) fn insert(
        &mut self,
        host: &str,
        addrs: Vec<SocketAddr>,
        ttl: Option<std::time::Duration>,
    ) {
        if addrs.is_empty() {
            return;
        }
        self.entries.insert(
            host.to_string(),
            (
                addrs,
                std::time::Instant::now(),
                ttl.unwrap_or(DNS_CACHE_TTL),
            ),
        );
    }
}

/// Context for a connection awaiting resolution (built artifacts like
/// req_buf are suspended with the connection).
pub(super) struct DnsWait {
    pub(super) req_buf: Vec<u8>,
    pub(super) pool_key: Option<(String, u16, usize)>,
    pub(super) timeouts: ProxyTimeouts,
    pub(super) meta: PeerMeta,
}

/// h2 stream task DNS-wait elements (mirrors the ngx_resolve_name_done
/// callback path — stream-task version: after completion, continue
/// with socket/connect; the target host/port is already chosen, peer
/// selection is not rerun).
pub(super) struct H2DnsWait {
    pub(super) shared: Arc<Mutex<H2Shared>>,
    pub(super) stream_id: u32,
    pub(super) req: ParsedRequest,
    pub(super) timeouts: ProxyTimeouts,
    pub(super) upstream_uri: Vec<u8>,
    pub(super) body: Vec<u8>,
    /// Retry policy (cf. ngx_http_upstream_next classes — gates
    /// connect-level address failover on the DNS path)
    pub(super) retry: config::NextUpstreamPolicy,
    /// Original proxy_pass host/port (Host header / pool semantics —
    /// cf. $proxy_host)
    pub(super) pass_host: String,
    pub(super) pass_port: u16,
    /// Chosen target (named upstream → in-group server; literal →
    /// as-is)
    pub(super) target_host: String,
    pub(super) target_port: u16,
}

impl HttpServer {
    /// DNS result collection (heartbeat polling — a simplification
    /// of ngx_resolver's event notification; deviation note: latency
    /// ≤ one heartbeat period). Success/failure continue into
    /// connect / 502 respectively (mirrors the ngx_resolve_name_done
    /// callback path).
    pub(super) fn drain_dns(&mut self) {
        let mut done: Vec<DnsResult> = Vec::new();
        while let Ok(r) = self.dns_rx.try_recv() {
            done.push(r);
        }
        for res in done {
            // h2 stream-task waiter (cf. the ngx_resolve_name_done callback path)
            if let Some(w) = self.h2_dns_waiters.remove(&res.id) {
                let H2DnsWait {
                    shared,
                    stream_id,
                    req,
                    timeouts,
                    upstream_uri,
                    body,
                    retry,
                    pass_host,
                    pass_port,
                    target_host,
                    target_port,
                } = w;
                match res.result {
                    Ok((addrs, ttl)) => {
                        self.dns_cache.insert(&target_host, addrs.clone(), ttl);
                        match self.dns_cache.pick(&target_host) {
                            Some((sa, _naddrs)) => {
                                let candidates = self
                                    .dns_cache
                                    .all_fresh(&target_host)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .filter(|a| *a != sa)
                                    .collect();
                                self.spawn_h2_stream_connect(
                                    shared,
                                    stream_id,
                                    req,
                                    timeouts,
                                    upstream_uri,
                                    body,
                                    pass_host,
                                    pass_port,
                                    target_host,
                                    target_port,
                                    sa,
                                    candidates,
                                    retry,
                                );
                            }
                            None => {
                                ngx_core::ngx_warn!("h2 proxy resolve: no address");
                                self.spawn_h2_stream_ready(
                                    shared,
                                    stream_id,
                                    req,
                                    H2Up::Proxy(ProxySession::dummy()),
                                    true,
                                    502,
                                    H2Op::ClientWrite,
                                    Self::h2_error_frames(stream_id, 502),
                                    Vec::new(),
                                    config::NextUpstreamPolicy::default(),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        ngx_core::ngx_warn!("h2 proxy resolve failed: {}", e);
                        self.spawn_h2_stream_ready(
                            shared,
                            stream_id,
                            req,
                            H2Up::Proxy(ProxySession::dummy()),
                            true,
                            502,
                            H2Op::ClientWrite,
                            Self::h2_error_frames(stream_id, 502),
                            Vec::new(),
                            config::NextUpstreamPolicy::default(),
                        );
                    }
                }
                continue;
            }
            let (conn, wait) = match self.dns_waiters.remove(&res.id) {
                Some(v) => v,
                None => continue, // connection no longer exists (defensive: QUIT clearing etc.)
            };
            match res.result {
                Ok((addrs, ttl)) => {
                    let DnsWait {
                        req_buf,
                        pool_key,
                        timeouts,
                        mut meta,
                    } = wait;
                    // cache insert (cf. the ngx_resolver cache write — TTL =
                    // the `valid=` override or the response record TTL) + rotation pick
                    // (address count extends peer_tries — multi-address = multi-peer budget)
                    let host = meta.target.0.clone();
                    self.dns_cache.insert(&host, addrs.clone(), ttl);
                    match self.dns_cache.pick(&host) {
                        Some((sa, naddrs)) => {
                            meta.peer_tries = meta.peer_tries.max(naddrs);
                            self.proxy_connect(conn, req_buf, pool_key, timeouts, sa, meta, false);
                        }
                        None => {
                            ngx_core::ngx_warn!("proxy resolve: no address");
                            self.proxy_upstream_failed(conn, 502);
                        }
                    }
                }
                Err(e) => {
                    ngx_core::ngx_warn!("proxy resolve failed: {}", e);
                    self.proxy_upstream_failed(conn, 502);
                }
            }
        }
    }
}
