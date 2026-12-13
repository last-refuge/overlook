use super::{Actor, Result, WakePipe, MAX_RESOURCE};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::{
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const MAX_PENDING_RESOURCES: usize = 8;
pub(super) const RESOURCE_WORKER_THREADS: usize = 8;
pub(crate) const MAX_QUEUED_RESOURCES: usize = 128;
pub(crate) const MAX_RESOURCE_TOTAL: usize = 32 * 1024 * 1024;

pub(super) struct ResourceJob {
    pub(super) url: String,
    pub(super) kind: String,
    pub(super) max_bytes: u64,
}
pub(super) struct ResourceCompletion {
    pub(super) url: String,
    pub(super) kind: String,
    pub(super) response: Option<(String, Vec<u8>)>,
}
pub(super) struct ResourceWorkers {
    pub(super) jobs: std::sync::mpsc::SyncSender<ResourceJob>,
    pub(super) results: std::sync::mpsc::Receiver<ResourceCompletion>,
    pub(super) wake: Arc<Mutex<Option<Arc<WakePipe>>>>,
    pub(super) stop: Arc<AtomicBool>,
}
impl ResourceWorkers {
    pub(super) fn new(agent: ureq::Agent, view_stop: Arc<AtomicBool>) -> Self {
        let (jobs, receiver) = std::sync::mpsc::sync_channel::<ResourceJob>(MAX_PENDING_RESOURCES);
        let receiver = Arc::new(Mutex::new(receiver));
        let (sender, results) = std::sync::mpsc::sync_channel(MAX_PENDING_RESOURCES * 2);
        let wake: Arc<Mutex<Option<Arc<WakePipe>>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        for _ in 0..RESOURCE_WORKER_THREADS {
            let (receiver, sender, agent, wake, stop, view_stop) = (
                receiver.clone(),
                sender.clone(),
                agent.clone(),
                wake.clone(),
                stop.clone(),
                view_stop.clone(),
            );
            thread::spawn(move || loop {
                if stop.load(Ordering::Acquire) || view_stop.load(Ordering::Acquire) {
                    break;
                }
                // Blocking `recv()` sleeps with zero wakeups while idle; dropping `jobs`
                // on `ResourceWorkers` drop disconnects the channel immediately.
                let Ok(job) = receiver.lock().unwrap().recv() else {
                    break;
                };
                if stop.load(Ordering::Acquire) || view_stop.load(Ordering::Acquire) {
                    break;
                }
                let response = tracing::subscriber::with_default(
                    tracing::subscriber::NoSubscriber::default(),
                    || fetch_resource_limited(&agent, &job.url, &job.kind, job.max_bytes).ok(),
                );
                if stop.load(Ordering::Acquire) || view_stop.load(Ordering::Acquire) {
                    break;
                }
                if sender
                    .send(ResourceCompletion {
                        url: job.url,
                        kind: job.kind,
                        response,
                    })
                    .is_err()
                {
                    break;
                }
                if let Some(pipe) = wake.lock().unwrap().clone() {
                    pipe.wake();
                }
            });
        }
        Self {
            jobs,
            results,
            wake,
            stop,
        }
    }

    pub(super) fn set_wake(&self, pipe: Option<Arc<WakePipe>>) {
        *self.wake.lock().unwrap() = pipe;
    }
}
impl Drop for ResourceWorkers {
    fn drop(&mut self) {
        // Never join network threads on the actor/UI teardown path.
        self.stop.store(true, Ordering::Release);
    }
}

impl Actor {
    pub(super) fn request(&mut self, p: &Value) -> Result<bool> {
        self.requests += 1;
        let kind = p["resourceType"].as_str().unwrap_or("");
        let url = p["request"]["url"].as_str().unwrap_or("");
        let eligible = self.allow_remote
            && self.requests <= 128
            && url.len() <= 8192
            && matches!(kind, "Image" | "Font" | "Stylesheet")
            && p["request"]["method"] == "GET";
        // Never continue a Chromium request. This also denies every Document,
        // including navigation and frames, irrespective of allow_remote.
        let id = p["requestId"]
            .as_str()
            .ok_or("Missing resource request id")?;
        if !eligible {
            if self.allow_remote && matches!(kind, "Image" | "Font" | "Stylesheet") {
                self.resource_failed = true;
            }
            self.fail_request(id)?;
            return Ok(false);
        }
        let key = (url.to_owned(), kind.to_owned());
        if let Some(cached) = self.resource_cache.get(&key).cloned() {
            match cached {
                Some((mime, bytes)) => {
                    self.fulfill_request(id, &mime, &B64.encode(&bytes))?;
                    return Ok(true);
                }
                None => {
                    self.resource_failed = true;
                    self.fail_request(id)?;
                    return Ok(false);
                }
            }
        }
        if let Some(waiters) = self.in_flight_urls.get_mut(&key) {
            waiters.push(id.to_owned());
            return Ok(false);
        }
        if self.resource_bytes >= MAX_RESOURCE_TOTAL || self.in_flight_urls.len() >= MAX_QUEUED_RESOURCES {
            self.resource_failed = true;
            self.fail_request(id)?;
            return Ok(false);
        }
        self.in_flight_urls.insert(key.clone(), vec![id.to_owned()]);
        self.pending_queue.push_back(key);
        self.dispatch_queued_resources()?;
        Ok(false)
    }
    pub(super) fn dispatch_queued_resources(&mut self) -> Result<()> {
        while self.resource_pending < MAX_PENDING_RESOURCES {
            let Some((url, kind)) = self.pending_queue.pop_front() else {
                break;
            };
            let remaining = MAX_RESOURCE_TOTAL.saturating_sub(self.resource_bytes);
            if remaining == 0 {
                let waiters = self.in_flight_urls.remove(&(url, kind)).unwrap_or_default();
                self.resource_failed = true;
                for id in waiters {
                    self.fail_request(&id)?;
                }
                continue;
            }
            let max_bytes = MAX_RESOURCE.min(remaining as u64);
            match self.resources.jobs.try_send(ResourceJob { url, kind, max_bytes }) {
                Ok(()) => {
                    self.resource_pending += 1;
                }
                Err(std::sync::mpsc::TrySendError::Full(job)) => {
                    self.pending_queue.push_front((job.url, job.kind));
                    break;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(job)) => {
                    let waiters = self.in_flight_urls.remove(&(job.url, job.kind)).unwrap_or_default();
                    self.resource_failed = true;
                    for id in waiters {
                        self.fail_request(&id)?;
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn complete_resource_url(&mut self, url: String, kind: String, response: Option<(String, Vec<u8>)>) -> Result<()> {
        let key = (url, kind);
        let waiters = self.in_flight_urls.remove(&key).unwrap_or_default();
        if let Some((mime, bytes)) = response {
            if self.resource_bytes.saturating_add(bytes.len()) <= MAX_RESOURCE_TOTAL {
                self.resource_bytes += bytes.len();
                let encoded = B64.encode(&bytes);
                for id in waiters {
                    self.fulfill_request(&id, &mime, &encoded)?;
                }
                self.resource_cache.insert(key, Some((mime, bytes)));
                return Ok(());
            }
        }
        self.resource_failed = true;
        self.resource_cache.insert(key, None);
        for id in waiters {
            self.fail_request(&id)?;
        }
        Ok(())
    }
    pub(super) fn fulfill_request(&mut self, id: &str, mime: &str, body_b64: &str) -> Result<()> {
        self.cdp.call(
            "Fetch.fulfillRequest",
            json!({
                "requestId": id,
                "responseCode": 200,
                "responseHeaders": [
                    {"name": "Content-Type", "value": mime},
                    {"name": "Cache-Control", "value": "no-store"},
                    {"name": "X-Content-Type-Options", "value": "nosniff"},
                    {"name": "Access-Control-Allow-Origin", "value": "*"}
                ],
                "body": body_b64
            }),
        )?;
        Ok(())
    }
    pub(super) fn fail_request(&mut self, id: &str) -> Result<()> {
        self.cdp.call(
            "Fetch.failRequest",
            json!({"requestId": id, "errorReason": "BlockedByClient"}),
        )?;
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct PublicResolver;
impl ureq::unversioned::resolver::Resolver for PublicResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        use ureq::unversioned::resolver::DefaultResolver;
        let addresses = DefaultResolver::default().resolve(uri, config, timeout)?;
        // Filter the actual connector addresses, not a separate preflight DNS
        // lookup (which would be vulnerable to DNS rebinding).
        if addresses.iter().any(|a| !public_ip(a.ip())) {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}
pub(super) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 192 && b == 0)
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113)
                || (a == 192 && b == 2))
        }
        IpAddr::V6(ip) => {
            // Only global unicast, excluding documentation and transition ranges.
            let s = ip.segments();
            s[0] & 0xe000 == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && s[1] < 0x0200)
                && !(s[0] == 0x2001 && s[1] == 0x0db8)
        }
    }
}
// Per-document anonymous agent: cookie-less, no proxy, PublicResolver-checked on every
// connection, with TLS keep-alive pooling across resources of the same document.
pub(crate) fn anonymous_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .max_idle_connections(16)
        .max_idle_connections_per_host(8)
        .max_response_header_size(16384)
        .timeout_global(Some(Duration::from_secs(4)))
        .build();
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        PublicResolver,
    )
}

pub(crate) fn fetch_resource(agent: &ureq::Agent, url: &str, kind: &str) -> Result<(String, Vec<u8>)> {
    fetch_resource_limited(agent, url, kind, MAX_RESOURCE)
}

pub(super) fn fetch_resource_limited(agent: &ureq::Agent, url: &str, kind: &str, max_bytes: u64) -> Result<(String, Vec<u8>)> {
    let mut url = url::Url::parse(url).map_err(|_| "Invalid resource URL")?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut visited = std::collections::HashSet::new();
    let mut response = loop {
        url.set_fragment(None);
        if url.as_str().len() > 8192
            || url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some_and(|p| p != 80 && p != 443)
            || url.host_str().is_none()
            || matches!(url.host(), Some(url::Host::Ipv4(ip)) if !public_ip(ip.into()))
            || matches!(url.host(), Some(url::Host::Ipv6(ip)) if !public_ip(ip.into()))
        {
            return Err("Blocked resource URL".into());
        }
        if !visited.insert(url.as_str().to_owned()) {
            return Err("Resource redirect loop".into());
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or("Resource timeout")?;
        // A fresh GET per hop: never forward cookies, auth, or referrer.
        // PublicResolver validates the actual connector addresses on every call.
        let mut response = agent
            .get(url.as_str())
            .config()
            .max_redirects(0)
            .timeout_global(Some(remaining))
            .build()
            .call()
            .map_err(|_| "Resource fetch failed")?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            break response;
        }
        if visited.len() > 5 {
            return Err("Resource redirect limit".into());
        }
        let location = response
            .headers()
            .get("location")
            .and_then(|s| s.to_str().ok())
            .ok_or("Missing redirect location")?
            .to_owned();
        // Drain small redirect bodies so keep-alive sockets return cleanly to the pool.
        let _ = response.body_mut().with_config().limit(16 * 1024).read_to_vec();
        let next = url
            .join(&location)
            .map_err(|_| "Invalid redirect location")?;
        if url.scheme() == "https" && next.scheme() == "http" {
            return Err("Resource redirect downgrade".into());
        }
        url = next;
    };
    if response.status() != 200 {
        return Err("Resource status denied".into());
    }
    let mime = response
        .headers()
        .get("content-type")
        .and_then(|s| s.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let image = matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif" | "image/svg+xml"
    );
    let font = matches!(
        mime.as_str(),
        "font/woff" | "font/woff2" | "font/ttf" | "font/otf" | "application/font-woff"
    );
    let stylesheet = mime == "text/css";
    let allowed = match kind {
        "Image" => image,
        "Font" => font,
        "Stylesheet" => stylesheet,
        "Any" => image || font || stylesheet,
        _ => false,
    };
    if !allowed {
        return Err("Resource content type denied".into());
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(max_bytes.min(MAX_RESOURCE))
        .read_to_vec()
        .map_err(|_| "Resource exceeds limit or failed")?;
    Ok((mime, bytes))
}
