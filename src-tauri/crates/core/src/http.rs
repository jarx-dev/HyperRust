//! Shared HTTP client, connection warm-up and the check whether a service can
//! be reached at all.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use reqwest::Client;
use tokio::sync::watch;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Install the process-wide rustls crypto provider used by the WebSocket client
/// (reqwest configures its own). Safe to call more than once.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// One pooled client for every provider: keeps TLS connections alive between
/// dictations so the request after a key release skips the handshake.
pub fn build_client() -> reqwest::Result<Client> {
    install_crypto_provider();
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(120))
        .pool_max_idle_per_host(4)
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .user_agent(concat!("HyperRust/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Open (or refresh) a pooled connection to `url`. Any HTTP status counts as
/// success: only the TCP/TLS connection matters. Returns the round-trip time.
pub async fn warm_up(client: &Client, url: &str) -> Result<Duration, String> {
    let start = std::time::Instant::now();
    client
        .head(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    Ok(start.elapsed())
}

/// A service that does not answer a HEAD in this time counts as unreachable;
/// a new connection normally takes 0.1–0.5 s. Without internet a request
/// often fails only by its time limit, not with an error.
pub const PROBE_LIMIT: Duration = Duration::from_secs(2);
const PROBE_RETRY: Duration = Duration::from_secs(1);
/// A healthy stream delivers its text before the first repeated question.
const ASK_AGAIN_EVERY: Duration = Duration::from_millis(500);

/// Separate from the client of the real requests: a question must not queue
/// behind an upload in the same HTTP/2 connection, and a redirect is already
/// an answer (a local endpoint may point to a login page on the internet).
static PROBE_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    install_crypto_provider();
    let client = Client::builder().redirect(reqwest::redirect::Policy::none()).build();
    client.expect("HTTP client; the one for requests is built the same way at startup")
});

/// Finds out while the user still speaks whether a service can be reached, so
/// that without internet nothing waits for it after the key release.
#[derive(Debug)]
pub struct Probe {
    url: String,
    /// The last result; `None` until the first one.
    state: Arc<watch::Sender<Option<bool>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Probe {
    /// Ask until the service answers once or the probe is dropped.
    pub fn start(url: &str) -> Self {
        let state = Arc::new(watch::Sender::new(None));
        let task = tokio::spawn({
            let (url, state) = (url.to_string(), state.clone());
            async move {
                loop {
                    let answer = tokio::time::timeout(PROBE_LIMIT, warm_up(&PROBE_CLIENT, &url)).await;
                    let ok = matches!(answer, Ok(Ok(_)));
                    state.send_replace(Some(ok));
                    if ok {
                        return;
                    }
                    tokio::time::sleep(PROBE_RETRY).await;
                }
            }
        });
        Self { url: url.to_string(), state, task }
    }

    /// The last result so far; `None` while the first question is open.
    pub fn answered(&self) -> Option<bool> {
        *self.state.borrow()
    }

    /// Whether the service is out of reach: known at once when it did not
    /// answer during the recording. One that did is asked again and counts as
    /// gone only after `window` without any answer.
    pub async fn gone(&self, window: Duration) -> bool {
        match self.answered() {
            Some(false) => true,
            None => {
                let mut state = self.state.subscribe();
                let first = state.wait_for(Option::is_some).await.is_ok_and(|s| *s == Some(true));
                !first
            }
            Some(true) => {
                let gone = tokio::time::timeout(window, self.ask_again()).await.is_err();
                if gone {
                    self.state.send_replace(Some(false));
                }
                gone
            }
        }
    }

    /// Ends with the first answer. A question that hangs or fails does not
    /// hold up the next one, nor is it cut off by it.
    async fn ask_again(&self) {
        let mut questions = tokio::task::JoinSet::new();
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + ASK_AGAIN_EVERY, ASK_AGAIN_EVERY);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let url = self.url.clone();
                    questions.spawn(async move { warm_up(&PROBE_CLIENT, &url).await });
                }
                Some(Ok(Ok(_))) = questions.join_next() => return,
            }
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_probe_knows_who_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut hanging = Vec::new();
            for connection in 0..100 {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = s.read(&mut [0; 1024]).await;
                if connection == 1 {
                    hanging.push(s); // one question without an answer is not a lost network
                    continue;
                }
                // Any status counts, also a redirect to a host out of reach.
                let _ = s.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        let probe = Probe::start(&url);
        assert!(!probe.gone(PROBE_LIMIT).await);
        assert!(!probe.gone(PROBE_LIMIT).await);
        // It answered during the recording and then the network went away.
        server.abort();
        let _ = server.await;
        assert!(probe.gone(PROBE_LIMIT).await);
        assert_eq!(probe.answered(), Some(false));
    }

    #[tokio::test]
    async fn silence_during_the_recording_costs_nothing_after_it() {
        // Accepts connections (the system's backlog) and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let probe = Probe::start(&format!("http://{}", listener.local_addr().unwrap()));
        tokio::time::sleep(PROBE_LIMIT + Duration::from_millis(200)).await;
        let released = Instant::now();
        assert!(probe.gone(PROBE_LIMIT).await);
        assert!(released.elapsed() < Duration::from_millis(100));
    }
}
