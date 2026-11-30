use crate::utils::buildroutes::build_router;
use crate::utils::deser::{send_to_worker, serialize_config};
use crate::utils::hcclient::{HttpClientRequest, httpclient};
use crate::utils::lazylock::{GLOBAL_PARAMS, IM_A_MASTER, NODE_STATUS, REVERSE_STORE};
use crate::utils::tools::*;
use crate::utils::types::{InnerMap, UpstreamsIdMap, UpstreamsMap};
use arc_swap::ArcSwap;
use bytes::Bytes;
use log::info;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::{interval, timeout};
use tokio_native_tls::native_tls::TlsConnector;

const EMPTY_PAYLOAD: Bytes = Bytes::from_static(b"");

pub async fn hc2(fullist: Arc<ArcSwap<UpstreamsMap>>, idlist: Arc<ArcSwap<UpstreamsIdMap>>, method: String, interval_secs: u64) {
    let mut period = interval(Duration::from_secs(interval_secs));
    if let Some(member) = NODE_STATUS.get() {
        if let Some(mbr) = member.as_ref() {
            match mbr.as_ref() {
                "worker" => {
                    info!("Disabling health-checks. Running in cluster mode as {}", mbr);
                    return;
                }
                "master" => {
                    info!("Disabling client/server routing. Running in cluster mode as {}", mbr);
                }
                _ => {}
            }
        }
    }
    let mut prev_live: Option<Arc<UpstreamsMap>> = None;
    loop {
        tokio::select! {
            _ = period.tick() => {
                let totest = {
                    let fullist_guard = fullist.load();
                    initiate_upstreams(&fullist_guard, method.as_str()).await
                };

                let changed = match &prev_live {
                    Some(prev) => !compare_dashmaps(&totest, prev.as_ref()),
                    None => true,
                };

                if changed {
                    let sticky_enabled = GLOBAL_PARAMS
                        .read()
                        .ok()
                        .map_or(false, |cfg| cfg.extraparams.sticky_sessions > 0);

                    if sticky_enabled {
                        let mut new_idmap = FxHashMap::default();
                        clone_idmap_into(&totest, &mut new_idmap);
                        idlist.store(Arc::new(new_idmap));
                    }

                    let _ = build_router(clone_upstreams(&totest));

                    if let Some(true) = IM_A_MASTER.get() {
                        let binary_output = serialize_config(&totest);
                        let _ = send_to_worker(binary_output).await;
                    }

                    prev_live = Some(Arc::new(totest));
                    REVERSE_STORE.clear();
                }
            }
        }
    }
}

pub(crate) async fn initiate_upstreams(configured: &UpstreamsMap, method: &str) -> UpstreamsMap {
    let mut healthy: UpstreamsMap = FxHashMap::default();

    for (host, paths) in configured {
        let mut healthy_paths = FxHashMap::default();

        for (path, (servers, _)) in paths {
            let mut live_servers = Vec::with_capacity(servers.len());

            for upstream in servers {
                let tls = if upstream.healthcheck {
                    detect_tls(upstream.address.as_ref(), &upstream.port, host).await
                } else {
                    upstream.is_ssl
                };

                let mut entry = InnerMap {
                    address: upstream.address.clone(),
                    port: upstream.port,
                    is_ssl: tls,
                    is_http2: upstream.is_http2,
                    to_https: upstream.to_https,
                    rate_limit: upstream.rate_limit,
                    x4xx_limit: upstream.x4xx_limit,
                    healthcheck: upstream.healthcheck,
                    redirect_to: upstream.redirect_to.clone(),
                    authorization: upstream.authorization.clone(),
                };

                if entry.healthcheck {
                    let link = if tls {
                        format!("https://{}:{}{}", upstream.address, upstream.port, path)
                    } else {
                        format!("http://{}:{}{}", upstream.address, upstream.port, path)
                    };
                    let resp = httpclient(HttpClientRequest {
                        method,
                        tls,
                        host,
                        path,
                        address: upstream.address.as_ref(),
                        port: upstream.port,
                        url: link.as_str(),
                        payload: EMPTY_PAYLOAD,
                        headers: None,
                    })
                    .await;
                    if resp.0 {
                        if resp.1 {
                            entry.is_http2 = true;
                        }
                        live_servers.push(Arc::new(entry));
                    }
                } else {
                    live_servers.push(Arc::new(entry));
                }
            }

            healthy_paths.insert(path.clone(), (live_servers, AtomicUsize::new(0)));
        }

        healthy.insert(host.clone(), healthy_paths);
    }

    healthy
}

async fn detect_tls(ip: &str, port: &u16, sni: &str) -> bool {
    let addr = format!("{ip}:{port}");
    let timeout_duration = Duration::from_secs(2); // THINK !!!
    let stream = match timeout(timeout_duration, TcpStream::connect(&addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(_)) => return false,
        Err(_) => return false,
    };
    let connector = tokio_native_tls::TlsConnector::from(
        TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()
            .die("Failed to create TLS connector"),
    );
    connector.connect(sni, stream).await.is_ok()
}
