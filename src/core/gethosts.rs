use crate::core::proxyhttp::LB;
use crate::utils::buildroutes::find;
use crate::utils::lazylock::{CLIENT_HEADERS, SERVER_HEADERS, UPSTREAMS};
use crate::utils::types::{HeaderEntries, InnerMap, Pool};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

static EMPTY_HEADERS: HeaderEntries = Vec::new();

#[derive(Debug, Clone)]
pub struct GetHostsReturHeaders {
    pub client_headers: Option<Vec<(String, Arc<str>)>>,
    pub server_headers: Option<Vec<(String, Arc<str>)>>,
}

pub trait GetHost {
    fn find_sticky_backend(&self, servers: &[Arc<InnerMap>], backend_id: Option<&str>) -> Option<Arc<InnerMap>>;
    fn pick_backend(&self, servers: &[Arc<InnerMap>], index: &AtomicUsize, backend_id: Option<&str>) -> Option<Arc<InnerMap>>;
    fn get_host(&self, peer: &str, path: &str, backend_id: Option<&str>) -> Option<Arc<InnerMap>>;
    fn get_header(&self, peer: &str, path: &str) -> Option<GetHostsReturHeaders>;
}
impl GetHost for LB {
    fn find_sticky_backend(&self, servers: &[Arc<InnerMap>], backend_id: Option<&str>) -> Option<Arc<InnerMap>> {
        let b = backend_id?;
        let ump_byid = self.ump_byid.load();
        let target = ump_byid.get(b)?;
        servers.iter().find(|s| s.address == target.address && s.port == target.port).map(|s| s.clone())
    }
    fn pick_backend(&self, servers: &[Arc<InnerMap>], index: &AtomicUsize, backend_id: Option<&str>) -> Option<Arc<InnerMap>> {
        if servers.is_empty() {
            return None;
        }
        if let Some(target) = self.find_sticky_backend(servers, backend_id) {
            return Some(target);
        }
        let idx = index.fetch_add(1, Ordering::Relaxed) % servers.len();
        Some(servers[idx].clone())
    }

    fn get_host(&self, peer: &str, path: &str, backend_id: Option<&str>) -> Option<Arc<InnerMap>> {
        let guard = UPSTREAMS.load();
        let router = guard.get(peer)?;
        if let Some(ext) = path
            .rsplit('/')
            .next()
            .and_then(|file| file.rsplit_once('.'))
            .map(|(_, ext)| ext)
            .filter(|ext| !ext.is_empty())
        {
            if let Ok(matched) = router.at(ext) {
                if let Some(b) = self.pick_backend(&matched.value.servers, &matched.value.index, backend_id) {
                    return Some(b);
                }
            }
        }

        // let norm_path = collapse_slashes(path);
        // let norm = normalize_path(path);
        // match norm {
        //     Ok(a) => {
        //         println!("   ===> {a}")
        //     }
        //     Err(_) => return None,
        // }
        let mut cur: Option<&Arc<Pool>> = Some(router.at(path).ok()?.value);
        while let Some(pool) = cur {
            if let Some(b) = self.pick_backend(&pool.servers, &pool.index, backend_id) {
                return Some(b);
            }
            cur = pool.parent.as_ref();
        }

        None
    }
    fn get_header(&self, peer: &str, path: &str) -> Option<GetHostsReturHeaders> {
        let ce = CLIENT_HEADERS.load();
        let se = SERVER_HEADERS.load();
        // let norm = collapse_slashes(path);
        // let p = norm.as_ref();
        let ext = extract_ext(path);

        let mut c_refs: [&HeaderEntries; 4] = [&EMPTY_HEADERS; 4];
        let mut c_len = 0;

        if let Some(r) = ce.get("GLOBAL_CLIENT_HEADERS") {
            if let Some(e) = find(r, path, |e: &HeaderEntries| !e.is_empty()) {
                c_refs[c_len] = e;
                c_len += 1;
            }
        }
        if let Some(r) = ce.get(peer) {
            if let Some(e) = ext.and_then(|ext_key| find(r, ext_key, |e: &HeaderEntries| !e.is_empty())) {
                c_refs[c_len] = e;
                c_len += 1;
            }
            if let Some(e) = find(r, path, |e: &HeaderEntries| !e.is_empty()) {
                c_refs[c_len] = e;
                c_len += 1;
            }
        }

        let mut s_refs: [&HeaderEntries; 4] = [&EMPTY_HEADERS; 4];
        let mut s_len = 0;

        if let Some(r) = se.get("GLOBAL_SERVER_HEADERS") {
            if let Some(e) = find(r, path, |e: &HeaderEntries| !e.is_empty()) {
                s_refs[s_len] = e;
                s_len += 1;
            }
        }
        if let Some(r) = se.get(peer) {
            if let Some(e) = ext.and_then(|ext_key| find(r, ext_key, |e: &HeaderEntries| !e.is_empty())) {
                s_refs[s_len] = e;
                s_len += 1;
            }
            if let Some(e) = find(r, path, |e: &HeaderEntries| !e.is_empty()) {
                s_refs[s_len] = e;
                s_len += 1;
            }
        }

        let client_headers = combine_headers(&c_refs[..c_len]);
        let server_headers = combine_headers(&s_refs[..s_len]);

        if client_headers.is_none() && server_headers.is_none() {
            return None;
        }
        Some(GetHostsReturHeaders { client_headers, server_headers })
    }
}

fn extract_ext(path: &str) -> Option<&str> {
    path.rsplit('/')
        .next()
        .and_then(|file| file.rsplit_once('.'))
        .map(|(_, ext)| ext)
        .filter(|ext| !ext.is_empty())
}

fn combine_headers<'a>(slices: &[&'a HeaderEntries]) -> Option<HeaderEntries> {
    let total: usize = slices.iter().map(|s| s.len()).sum();
    if total == 0 {
        return None;
    }
    if slices.len() == 1 {
        return Some(slices[0].clone());
    }
    let mut out = Vec::with_capacity(total);
    for s in slices {
        out.extend(s.iter().cloned());
    }
    Some(out)
}
