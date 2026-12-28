use crate::auth::{AuthOutcome, authenticate};
use crate::cache::types::GLOBAL_STORAGE;
use crate::core::gethosts::{GetHost, GetHostsReturHeaders};
use crate::logging::core::access_log;
use crate::utils::lazylock::{CACHE_LOCK, CACHE_TTL, EVICTION, LOCALHOST, RATE_LIMITER, REQUESTS_4XX, REVERSE_STORE, UPSTREAMS};
use crate::utils::metrics::*;
use crate::utils::normalize::normalize_path;
use crate::utils::types::{AppConfig, Extraparams, Headers, InnerMap, UpstreamsIdMap, UpstreamsMap};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use axum::body::Bytes;
use log::error;
use pingora::ErrorSource::Upstream;
use pingora::http::{Method, RequestHeader, ResponseHeader, StatusCode};
use pingora::prelude::*;
use pingora_cache::cache_control::CacheControl;
use pingora_cache::{CacheKey, CacheMetaDefaults, NoCacheReason, RespCacheable};
use pingora_core::listeners::ALPN;
use pingora_core::prelude::HttpPeer;
use pingora_proxy::{ProxyHttp, Session};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

thread_local! {static IP_BUFFER: RefCell<String> = RefCell::new(String::with_capacity(50));}
#[derive(Clone)]
pub struct LB {
    pub ump_full: Arc<ArcSwap<UpstreamsMap>>,
    pub ump_byid: Arc<ArcSwap<UpstreamsIdMap>>,
    pub client_headers: Arc<ArcSwap<Headers>>,
    pub server_headers: Arc<ArcSwap<Headers>>,
    pub config: Arc<AppConfig>,
    pub extraparams: Arc<ArcSwap<Extraparams>>,
    pub cache_enabled: bool,
    pub master_server: bool,
}

pub struct Context {
    backend_id: Option<String>,
    start_time: Instant,
    hostname: Option<Arc<str>>,
    upstream_peer: Option<Arc<InnerMap>>,
    extraparams: arc_swap::Guard<Arc<Extraparams>>,
    client_headers: Option<Vec<(String, Arc<str>)>>,
    normal_url: Option<Box<str>>,
    x4xx_limit: u32,
}

thread_local! {
    static KEY_BUF: RefCell<String> = RefCell::new(String::with_capacity(256));
}
#[async_trait]
impl ProxyHttp for LB {
    type CTX = Context;
    fn new_ctx(&self) -> Self::CTX {
        Context {
            backend_id: None,
            start_time: Instant::now(),
            hostname: None,
            upstream_peer: None,
            extraparams: self.extraparams.load(),
            client_headers: None,
            normal_url: None,
            x4xx_limit: 0,
        }
    }

    fn cache_key_callback(&self, session: &Session, ctx: &mut Self::CTX) -> Result<CacheKey> {
        let host = ctx.hostname.as_deref().unwrap_or("default");
        let path = ctx.normal_url.as_deref().unwrap_or_else(|| session.req_header().uri.path());
        // let path = path.map_or("/", |pq| pq.as_str());
        let primary_key = KEY_BUF.with(|buf| {
            let mut b = buf.borrow_mut();
            b.clear();
            b.push_str(host);
            b.push_str(path);
            b.clone()
        });
        Ok(CacheKey::new(primary_key, host /* host is just for debugging */))
    }
    fn request_cache_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<()> {
        if !self.cache_enabled || session.req_header().method != Method::GET {
            return Ok(());
        }
        let has_auth = ctx.upstream_peer.as_ref().is_some_and(|m| m.authorization.is_some()) || ctx.extraparams.authentication.is_some();
        if has_auth || session.get_header("range").is_some() {
            return Ok(());
        }
        if let Some(storage) = GLOBAL_STORAGE.get() {
            let eviction_mgr = EVICTION.get().map(|e| e as &(dyn pingora_cache::eviction::EvictionManager + Sync));
            session.cache.enable(storage.as_ref(), eviction_mgr, None, Some(&*CACHE_LOCK), None);
        }
        Ok(())
    }
    fn response_cache_filter(&self, _session: &Session, resp: &ResponseHeader, _ctx: &mut Self::CTX) -> Result<RespCacheable> {
        if let Some(item_size) = self.config.cache_item_max_size {
            if let Some(content_length_str) = resp.headers.get("content-length") {
                match content_length_str.to_str().ok().and_then(|s| s.parse::<usize>().ok()) {
                    Some(content_length) => {
                        if content_length > item_size {
                            return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom("Response too large")));
                        }
                    }
                    None => {
                        return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom("Response too large")));
                    }
                }
            } else {
                return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom("Response too large")));
            }
        };
        let cc = CacheControl::from_resp_headers(resp);
        let defaults = CacheMetaDefaults::new(
            |status| {
                if status == StatusCode::OK {
                    Some(Duration::from_secs(*CACHE_TTL.get().unwrap_or(&60)))
                } else {
                    None
                }
            },
            0,
            0,
        );
        Ok(pingora_cache::filters::resp_cacheable(cc.as_ref(), resp.clone(), false, &defaults))
    }

    async fn request_filter(&self, session: &mut Session, _ctx: &mut Self::CTX) -> Result<bool> {
        if self.master_server {
            let _ = session.respond_error(400).await;
            return Ok(true);
        };
        ACTIVE_SESSIONS.inc();
        let hostname = return_header_host_from_upstream(session);
        _ctx.hostname = hostname;
        let mut backend_id = None;
        if _ctx.extraparams.sticky_sessions > 0 {
            if let Some(cookies) = session.req_header().headers.get("cookie") {
                if let Ok(cookie_str) = cookies.to_str() {
                    if let Some(pos) = cookie_str.find("backend_id=") {
                        let value = &cookie_str[pos + "backend_id=".len()..];
                        let end = value.find(';').unwrap_or(value.len());
                        backend_id = Some(&value[..end]);
                    }
                }
            }
        }
        match _ctx.hostname.as_ref() {
            None => return Ok(false),
            Some(host) => {
                let norm_str: &str = match normalize_path(session.req_header().uri.path()) {
                    Ok(Cow::Borrowed(s)) => s,
                    Ok(Cow::Owned(s)) => {
                        _ctx.normal_url = Some(s.into_boxed_str());
                        _ctx.normal_url.as_deref().unwrap_or("/")
                    }
                    Err(_) => {
                        let header = ResponseHeader::build(StatusCode::BAD_REQUEST, None)?;
                        session.set_keepalive(None);
                        session.write_response_header(Box::new(header), true).await?;
                        return Ok(true);
                    }
                };

                let optioninnermap = self.get_host(host, norm_str, backend_id);
                match optioninnermap {
                    None => return Ok(false),
                    Some(ref innermap) => {
                        if let Some(auth) = _ctx.extraparams.authentication.as_ref().or(innermap.authorization.as_ref()) {
                            match authenticate(auth, session).await {
                                AuthOutcome::Allowed => {}
                                AuthOutcome::Responded => return Ok(true),
                                AuthOutcome::Denied => {
                                    let _ = session.respond_error(401).await;
                                    return Ok(true);
                                }
                            }
                        }
                        let rate = if innermap.rate_limit > 0 { innermap.rate_limit } else { _ctx.extraparams.rate_limit };
                        let xrate = if innermap.x4xx_limit > 0 { innermap.x4xx_limit } else { _ctx.extraparams.x4xx_limit };
                        if xrate > 0 || rate > 0 {
                            let rate_key = session.client_addr().and_then(|addr| addr.as_inet()).map(|inet| inet.ip());
                            if xrate > 0 {
                                _ctx.x4xx_limit = xrate;
                                if let Some(rk) = rate_key {
                                    let count = REQUESTS_4XX.get(&rk).unwrap_or(0);
                                    if count > xrate {
                                        let header = ResponseHeader::build(429, None)?;
                                        session.set_keepalive(None);
                                        session.write_response_header(Box::new(header), true).await?;
                                        return Ok(true);
                                    }
                                }
                            }
                            if rate > 0 {
                                let curr_window_requests = RATE_LIMITER.observe(&rate_key, 1);
                                if curr_window_requests > rate {
                                    let header = ResponseHeader::build(429, None)?;
                                    session.set_keepalive(None);
                                    session.write_response_header(Box::new(header), true).await?;
                                    return Ok(true);
                                }
                            }
                        }

                        if let Some(redirect_to) = &innermap.redirect_to {
                            let uri = _ctx.normal_url.as_deref().unwrap_or_else(|| session.req_header().uri.path());
                            let mut s = String::with_capacity(redirect_to.len() + uri.len());
                            s.push_str(redirect_to);
                            s.push_str(uri);
                            let mut resp = ResponseHeader::build(StatusCode::MOVED_PERMANENTLY, None)?;
                            resp.insert_header("Location", s)?;
                            resp.insert_header("Content-Length", "0")?;
                            session.set_keepalive(None);
                            session.write_response_header(Box::new(resp), true).await?;
                            return Ok(true);
                        }

                        if _ctx.extraparams.to_https || innermap.to_https {
                            if let Some(stream) = session.stream() {
                                if stream.get_ssl().is_none() {
                                    if let Some(host) = _ctx.hostname.as_ref() {
                                        let port = self.config.proxy_port_tls.as_deref().unwrap_or("443");
                                        let uri = _ctx.normal_url.as_deref().unwrap_or_else(|| session.req_header().uri.path());
                                        let capacity = host.len() + uri.len() + 8;
                                        let mut s = String::with_capacity(capacity);
                                        s.push_str("https://");
                                        s.push_str(host);
                                        if port != "443" {
                                            s.push(':');
                                            s.push_str(port);
                                        }
                                        s.push_str(uri);
                                        let mut resp = ResponseHeader::build(StatusCode::MOVED_PERMANENTLY, None)?;
                                        resp.insert_header("Location", s)?;
                                        resp.insert_header("Content-Length", "0")?;
                                        session.write_response_header(Box::new(resp), true).await?;
                                        return Ok(true);
                                    }
                                }
                            }
                        }
                    }
                }
                _ctx.upstream_peer = optioninnermap;
            }
        }
        Ok(false)
    }
    async fn upstream_peer(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<Box<HttpPeer>> {
        match ctx.hostname.as_ref() {
            Some(hostname) => match ctx.upstream_peer.as_ref() {
                Some(innermap) => {
                    let mut peer = Box::new(HttpPeer::new((&*innermap.address, innermap.port), innermap.is_ssl, hostname.to_string()));
                    if innermap.is_http2 && !session.is_upgrade_req() {
                        peer.options.alpn = ALPN::H2;
                    }
                    if innermap.is_ssl {
                        peer.options.verify_cert = false;
                        peer.options.verify_hostname = false;
                    }
                    if ctx.extraparams.sticky_sessions > 0 {
                        let mut s = String::with_capacity(64);
                        write!(
                            &mut s,
                            "{}:{}:{}:{}:{}:{}:{}:{}:{:?}",
                            hostname,
                            innermap.address,
                            innermap.port,
                            innermap.is_http2,
                            innermap.to_https,
                            innermap.x4xx_limit,
                            innermap.rate_limit,
                            innermap.healthcheck,
                            innermap.authorization
                        )
                        .unwrap_or(());
                        ctx.backend_id = Some(s);
                    }
                    Ok(peer)
                }
                None => {
                    if let Err(e) = session.respond_error_with_body(502, Bytes::from("502 Bad Gateway\n")).await {
                        error!("Failed to send error response: {:?}", e);
                    }
                    Err(Box::new(Error {
                        etype: HTTPStatus(502),
                        esource: Upstream,
                        retry: RetryType::Decided(false),
                        cause: None,
                        context: Option::from(ImmutStr::Static("Upstream not found")),
                    }))
                }
            },
            None => {
                if let Err(e) = session.respond_error_with_body(502, Bytes::from("502 Bad Gateway\n")).await {
                    error!("Failed to send error response: {:?}", e);
                }
                Err(Box::new(Error {
                    etype: HTTPStatus(502),
                    esource: Upstream,
                    retry: RetryType::Decided(false),
                    cause: None,
                    context: None,
                }))
            }
        }
    }

    async fn upstream_request_filter(&self, session: &mut Session, upstream_request: &mut RequestHeader, ctx: &mut Self::CTX) -> Result<()> {
        if let Some(ip) = session.client_addr().and_then(|a| a.as_inet()).map(|i| i.ip()) {
            IP_BUFFER.with(|buffer| {
                let mut buf = buffer.borrow_mut();
                buf.clear();
                write!(buf, "{}", ip).unwrap_or(());
                upstream_request.append_header("X-Forwarded-For", buf.as_str()).unwrap_or(false);
            });
        }

        let hostname = ctx.hostname.as_deref().unwrap_or("localhost");
        let path = ctx.normal_url.as_deref().unwrap_or_else(|| session.req_header().uri.path());
        let GetHostsReturHeaders { server_headers, client_headers } = match self.get_header(hostname, path) {
            Some(h) => h,
            None => return Ok(()),
        };

        if let Some(sh) = server_headers {
            for (k, v) in sh {
                upstream_request.insert_header(k, v.as_ref())?;
            }
        }
        if let Some(ch) = client_headers {
            ctx.client_headers = Some(ch);
        }
        Ok(())
    }
    async fn response_filter(&self, _session: &mut Session, _upstream_response: &mut ResponseHeader, ctx: &mut Self::CTX) -> Result<()> {
        if ctx.extraparams.sticky_sessions > 0 {
            if let Some(bid) = &ctx.backend_id {
                let tt = if let Some(existing) = REVERSE_STORE.get(bid) {
                    existing.value().clone()
                } else {
                    let mut hasher = Sha256::new();
                    hasher.update(bid.as_bytes());
                    let hash = hasher.finalize();
                    let hex_hash = base16ct::lower::encode_string(&hash);
                    let hh = hex_hash[0..50].to_string();
                    REVERSE_STORE.insert(bid.clone(), hh.clone());
                    REVERSE_STORE.insert(hh.clone(), bid.clone());
                    hh
                };
                let mut buf = String::with_capacity(80);
                buf.push_str("backend_id=");
                buf.push_str(&tt);
                buf.push_str("; Path=/; Max-Age=");
                buf.push_str(&ctx.extraparams.sticky_sessions.to_string());
                buf.push_str("; HttpOnly; SameSite=Lax");
                let _ = _upstream_response.append_header("set-cookie", buf.as_str());
            }
        }
        Ok(())
    }
    async fn upstream_response_filter(&self, _session: &mut Session, upstream_response: &mut ResponseHeader, ctx: &mut Self::CTX) -> Result<()> {
        if let Some(client_headers) = &ctx.client_headers {
            for (k, v) in client_headers.iter() {
                upstream_response.append_header(k.clone(), v.as_ref())?;
            }
        }
        Ok(())
    }
    async fn logging(&self, session: &mut Session, _e: Option<&pingora::Error>, ctx: &mut Self::CTX) {
        let response_code = session.response_written().map_or(0, |resp| resp.status.as_u16());
        let m = &MetricTypes {
            method: session.req_header().method.clone(),
            code: session.response_written().map(|resp| resp.status),
            latency: ctx.start_time.elapsed(),
            version: session.req_header().version,
            cache: session.cache.phase(),
            upstream: ctx.hostname.take().unwrap_or_else(|| LOCALHOST.clone()),
        };
        calc_metrics(m);
        ACTIVE_SESSIONS.dec();
        if ctx.x4xx_limit > 0 && (400..=499).contains(&response_code) {
            if let Some(ip) = session.client_addr().and_then(|a| a.as_inet()).map(|i| i.ip()) {
                let current = REQUESTS_4XX.get(&ip).unwrap_or(0);
                REQUESTS_4XX.insert(ip, current + 1);
            }
        }
        access_log(response_code, &self.request_summary(session, ctx), session).await;
    }
}
pub fn return_header_host_from_upstream(session: &Session) -> Option<Arc<str>> {
    let host_str = if session.is_http2() {
        session.req_header().uri.host()?
    } else {
        let h = session.req_header().headers.get("host")?.to_str().ok()?;
        h.split_once(':').map_or(h, |(host, _)| host)
    };

    let map = UPSTREAMS.load();

    map.get_key_value(host_str).or_else(|| map.get_key_value("DEFAULT")).map(|(k, _)| Arc::clone(k))
}
