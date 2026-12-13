use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex, Weak,
    },
    thread,
};

use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};

use super::Command;
use crate::browser_engine::{
    anonymous_agent, fetch_resource, MAX_PENDING_RESOURCES, MAX_QUEUED_RESOURCES, MAX_RESOURCE_TOTAL,
};

const ANY_ALLOWED_TYPE: &str = "Any";

struct Job {
    url: String,
    handler: Box<dyn NetHandler>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    fetchers: usize,
    requests: usize,
    bytes: usize,
}

struct Shared {
    agent: ureq::Agent,
    queue: Mutex<Queue>,
    wake: Weak<Sender<Command>>,
}

pub(super) struct MailResources {
    allow_remote: AtomicBool,
    shared: Arc<Shared>,
}

impl MailResources {
    pub(super) fn new(allow_remote: bool, wake: Weak<Sender<Command>>) -> Self {
        let shared = Shared { agent: anonymous_agent(), queue: Mutex::new(Queue::default()), wake };
        Self { allow_remote: AtomicBool::new(allow_remote), shared: Arc::new(shared) }
    }

    pub(super) fn allow_remote(&self) {
        self.allow_remote.store(true, Ordering::Release);
    }
}

impl NetProvider for MailResources {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        match request.url.scheme() {
            "data" => match data_url::DataUrl::process(&url).ok().and_then(|data| data.decode_to_vec().ok()) {
                Some((body, _)) => handler.bytes(url, Bytes::from(body)),
                None => handler.error(url, "invalid data URL".into()),
            },
            "https" if self.allow_remote.load(Ordering::Acquire) => self.shared.enqueue(Job { url, handler }),
            _ => handler.error(url, "remote content is not allowed".into()),
        }
    }
}

impl Shared {
    fn enqueue(self: &Arc<Self>, job: Job) {
        let mut queue = self.queue.lock().expect("blitz resource queue poisoned");
        if queue.requests >= MAX_QUEUED_RESOURCES {
            drop(queue);
            job.handler.error(job.url, "resource limit reached".into());
            return;
        }
        queue.requests += 1;
        queue.jobs.push_back(job);
        if queue.fetchers < MAX_PENDING_RESOURCES {
            queue.fetchers += 1;
            let shared = self.clone();
            if thread::Builder::new().name("blitz-resource".into()).spawn(move || shared.drain()).is_err() {
                queue.fetchers -= 1;
            }
        }
    }

    fn drain(&self) {
        loop {
            let job = {
                let mut queue = self.queue.lock().expect("blitz resource queue poisoned");
                let job = if self.wake.strong_count() == 0 { None } else { queue.jobs.pop_front() };
                if job.is_none() {
                    queue.fetchers -= 1;
                    queue.jobs.clear();
                }
                job
            };
            let Some(Job { url, handler }) = job else { return };
            match fetch_resource(&self.agent, &url, ANY_ALLOWED_TYPE) {
                Ok((_, body)) if self.charge(body.len()) => handler.bytes(url, Bytes::from(body)),
                Ok(_) => handler.error(url, "resource budget exceeded".into()),
                Err(error) => handler.error(url, error),
            }
            if let Some(commands) = self.wake.upgrade() {
                let _ = commands.send(Command::ResourcesLoaded);
            }
        }
    }

    fn charge(&self, len: usize) -> bool {
        let mut queue = self.queue.lock().expect("blitz resource queue poisoned");
        if queue.bytes.saturating_add(len) > MAX_RESOURCE_TOTAL {
            return false;
        }
        queue.bytes += len;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Arc, Mutex};

    use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request, Url};

    use super::MailResources;

    type Fetched = Option<Result<Vec<u8>, String>>;

    #[derive(Clone, Default)]
    struct Outcome(Arc<Mutex<Fetched>>);

    impl NetHandler for Outcome {
        fn bytes(self: Box<Self>, _url: String, bytes: Bytes) {
            *self.0.lock().expect("outcome lock") = Some(Ok(bytes.to_vec()));
        }

        fn error(self: Box<Self>, _url: String, error: String) {
            *self.0.lock().expect("outcome lock") = Some(Err(error));
        }
    }

    fn fetch(provider: &MailResources, url: &str) -> Fetched {
        let outcome = Outcome::default();
        provider.fetch(0, Request::get(Url::parse(url).expect("test URL")), Box::new(outcome.clone()));
        let result = outcome.0.lock().expect("outcome lock").take();
        result
    }

    #[test]
    fn remote_requests_are_refused_without_consent_and_data_urls_always_load() {
        let (commands, _inbox) = mpsc::channel();
        let commands = Arc::new(commands);
        let provider = MailResources::new(false, Arc::downgrade(&commands));
        assert!(matches!(fetch(&provider, "https://example.com/logo.png"), Some(Err(_))));
        assert!(matches!(fetch(&provider, "http://example.com/logo.png"), Some(Err(_))));
        assert!(matches!(fetch(&provider, "file:///etc/passwd"), Some(Err(_))));
        assert_eq!(fetch(&provider, "data:text/plain,hi"), Some(Ok(b"hi".to_vec())));
    }

    #[test]
    fn with_consent_only_https_is_queued() {
        let (commands, _inbox) = mpsc::channel();
        let commands = Arc::new(commands);
        let provider = MailResources::new(true, Arc::downgrade(&commands));
        assert!(matches!(fetch(&provider, "http://example.com/logo.png"), Some(Err(_))));
        assert!(matches!(fetch(&provider, "file:///etc/passwd"), Some(Err(_))));
    }
}
