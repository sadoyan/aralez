use crate::utils::httpclient;
use crate::utils::parceyaml::build_headers;
use crate::utils::types::{Configuration, GlobalServiceMapping, Headers, UpstreamsMap};
use async_trait::async_trait;
use log::error;
use rand::RngExt;
use rustc_hash::FxHashMap;
use std::env;
use std::sync::Arc;

use crate::ingress::kuberconsul;
use crate::ingress::kuberconsul::{ServiceDiscovery, list_to_upstreams};
use crate::ingress::kubewatcher::{AralezRouteUpdate, KubeWatchEvent, start_ingress_watcher_with_config};
use crate::utils::tools::{Die, clone_upstreams, compare_dashmaps, print_upstreams};
use rustls::crypto::CryptoProvider;
use rustls::crypto::ring::default_provider;
use tokio::sync::mpsc::Sender;

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KubeEndpointSliceList {
    #[serde(default)]
    pub items: Vec<KubeEndpointSlice>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KubeEndpointSlice {
    pub ports: Option<Vec<KubePort>>,
    #[serde(default)]
    pub endpoints: Vec<KubeEndpoint>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KubeEndpoint {
    #[serde(default)]
    pub addresses: Vec<String>,
    pub conditions: Option<KubeConditions>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KubeConditions {
    pub ready: Option<bool>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KubePort {
    pub port: Option<u16>,
}

pub struct KubernetesDiscovery;

#[async_trait]
impl ServiceDiscovery for KubernetesDiscovery {
    async fn fetch_upstreams(&self, config: Arc<Configuration>, toreturn: Sender<Configuration>) {
        if let Some(kuber) = config.kubernetes.clone() {
            let servers = kuber.servers.unwrap_or_else(|| {
                vec![format!(
                    "{}:{}",
                    env::var("KUBERNETES_SERVICE_HOST").unwrap_or_else(|_| "0.0.0.0".to_string()),
                    env::var("KUBERNETES_SERVICE_PORT_HTTPS").unwrap_or_else(|_| "0".to_string())
                )]
            });

            let end = servers.len().saturating_sub(1);
            let num = if end > 0 { rand::rng().random_range(0..end) } else { 0 };
            let server = servers.get(num).die("Getting k8s api server").to_string();
            let path = kuber.tokenpath.unwrap_or_else(|| "/var/run/secrets/kubernetes.io/serviceaccount/token".to_string());
            let token = kuberconsul::read_token(path.as_str()).await;

            if CryptoProvider::get_default().is_none() {
                default_provider().install_default().die("Failed to install rustls crypto provider");
            }

            let (tx, mut rx) = tokio::sync::mpsc::channel::<KubeWatchEvent>(100);
            let srv = server.clone();
            let tok = token.clone();
            let _watcher_handle = tokio::spawn(async move {
                if let Err(e) = start_ingress_watcher_with_config(srv.as_str(), tok.as_str(), tx, "aralez").await {
                    error!("Fatal watcher error: {:?}", e);
                }
            });
            let mut upstreams = clone_upstreams(&config.upstreams);
            let mut local_client_headers = config.client_headers.clone();
            let mut local_server_headers = config.server_headers.clone();
            let mut routes_by_service: FxHashMap<(String, String), FxHashMap<(String, String), AralezRouteUpdate>> = FxHashMap::default();
            let mut last_upstreams = clone_upstreams(&config.upstreams);
            let mut last_client_headers = config.client_headers.clone();
            let mut last_server_headers = config.server_headers.clone();

            while let Some(event) = rx.recv().await {
                match event {
                    KubeWatchEvent::RouteUpdate(update) => {
                        let host_key: Arc<str> = Arc::from(update.host.as_str());
                        let svc_key = (update.namespace.clone(), update.service_name.clone());
                        let route_key = (update.host.clone(), update.path.clone());

                        if update.is_deleted {
                            if let Some(routes) = routes_by_service.get_mut(&svc_key) {
                                routes.remove(&route_key);
                                if routes.is_empty() {
                                    routes_by_service.remove(&svc_key);
                                }
                            }
                            upstreams.remove(&host_key);
                            local_client_headers.remove(&host_key);
                            local_server_headers.remove(&host_key);
                        } else {
                            let service = route_to_service_mapping(&update);

                            let mut client_headers_list = Vec::new();
                            build_headers(&update.client_headers, config.as_ref(), &mut client_headers_list);
                            if !client_headers_list.is_empty() {
                                let path_key = service.path.as_deref().unwrap_or("/");
                                local_client_headers.entry(host_key.clone()).or_default().insert(Arc::from(path_key), client_headers_list);
                            }

                            let mut server_headers_list = Vec::new();
                            build_headers(&update.server_headers, config.as_ref(), &mut server_headers_list);
                            if !server_headers_list.is_empty() {
                                let path_key = service.path.as_deref().unwrap_or("/");
                                local_server_headers.entry(host_key.clone()).or_default().insert(Arc::from(path_key), server_headers_list);
                            }

                            refresh_route_endpoints(&server, &token, &update.namespace, &service, &mut upstreams).await;
                            routes_by_service.entry(svc_key).or_default().insert(route_key, update);
                        }
                    }
                    KubeWatchEvent::EndpointsChanged { namespace, service_name } => {
                        let Some(routes) = routes_by_service.get(&(namespace.clone(), service_name)) else {
                            continue;
                        };
                        for route in routes.values() {
                            let service = route_to_service_mapping(route);
                            refresh_route_endpoints(&server, &token, &namespace, &service, &mut upstreams).await;
                        }
                    }
                }

                if !compare_dashmaps(&upstreams, &last_upstreams) || local_client_headers != last_client_headers || local_server_headers != last_server_headers {
                    let tosend = Configuration {
                        upstreams: clone_upstreams(&upstreams),
                        client_headers: local_client_headers.clone(),
                        server_headers: local_server_headers.clone(),
                        consul: config.consul.clone(),
                        kubernetes: config.kubernetes.clone(),
                        typecfg: config.typecfg.clone(),
                        extraparams: config.extraparams.clone(),
                    };
                    print_upstreams(&tosend.upstreams, &tosend.extraparams);
                    let _ = toreturn.send(tosend).await;

                    last_upstreams = clone_upstreams(&upstreams);
                    last_client_headers = local_client_headers.clone();
                    last_server_headers = local_server_headers.clone();
                }
            }
        }
    }
}

fn route_to_service_mapping(update: &AralezRouteUpdate) -> GlobalServiceMapping {
    GlobalServiceMapping {
        upstream: update.service_name.clone(),
        hostname: update.host.clone(),
        path: Some(update.path.clone()),
        to_https: None,
        redirect_to: None,
        authorization: None,
        rate_limit: update.rate_limit,
        x4xx_limit: update.x4xx_limit,
        client_headers: None,
        server_headers: None,
    }
}

async fn refresh_route_endpoints(server: &str, token: &str, namespace: &str, service: &GlobalServiceMapping, upstreams: &mut UpstreamsMap) {
    let url = format!(
        "https://{}/apis/discovery.k8s.io/v1/namespaces/{}/endpointslices?labelSelector=kubernetes.io%2Fservice-name%3D{}",
        server, namespace, service.upstream
    );
    let list = httpclient::for_kuber(&url, token, service).await;

    if list.is_some() {
        list_to_upstreams(list, upstreams, service);
    } else {
        error!("Endpoint URL: {} returned empty/invalid response", url);
        let path_key = service.path.as_deref().unwrap_or("/");
        if let Some(paths) = upstreams.get_mut(service.hostname.as_str()) {
            paths.remove(path_key);
            if paths.is_empty() {
                upstreams.remove(service.hostname.as_str());
            }
        }
    }
}

pub async fn clone_compare_with_headers(new_upstreams: &UpstreamsMap, new_client_headers: &Headers, new_server_headers: &Headers, config: &Configuration) -> Option<Configuration> {
    if !compare_dashmaps(new_upstreams, &config.upstreams) || new_client_headers != &config.client_headers || new_server_headers != &config.server_headers {
        let mut cloned_upstreams = FxHashMap::default();
        for (host_key, inner_map) in new_upstreams {
            let mut cloned_inner = FxHashMap::default();
            for (path_key, (servers, atomic_val)) in inner_map {
                let current_val = atomic_val.load(std::sync::atomic::Ordering::Relaxed);
                cloned_inner.insert(path_key.clone(), (servers.clone(), std::sync::atomic::AtomicUsize::new(current_val)));
            }
            cloned_upstreams.insert(host_key.clone(), cloned_inner);
        }

        let tosend = Configuration {
            upstreams: cloned_upstreams,
            client_headers: new_client_headers.clone(),
            server_headers: new_server_headers.clone(),
            consul: config.consul.clone(),
            kubernetes: config.kubernetes.clone(),
            typecfg: config.typecfg.clone(),
            extraparams: config.extraparams.clone(),
        };

        print_upstreams(&tosend.upstreams, &tosend.extraparams);
        return Some(tosend);
    }
    None
}
