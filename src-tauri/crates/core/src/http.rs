//! Shared HTTP client, connection warm-up and the check whether a service can
//! be reached at all.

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
const PROBE_LIMIT: Duration = Duration::from_secs(2);
const PROBE_RETRY: Duration = Duration::from_secs(1);

async fn answers(client: &Client, url: &str) -> bool {
    matches!(tokio::time::timeout(PROBE_LIMIT, warm_up(client, url)).await, Ok(Ok(_)))
}

/// Finds out while the user still speaks whether a service can be reached, so
/// that without internet nothing waits for it after the key release. Asks the
/// way the real requests go (same client, proxy and pool).
pub struct Probe {
    client: Client,
    url: String,
    /// The last answer; `None` until the first one.
    state: watch::Receiver<Option<bool>>,
    task: tokio::task::JoinHandle<()>,
}

impl Probe {
    /// Ask until the service answers once or the probe is dropped.
    pub fn start(client: &Client, url: &str) -> Self {
        let (tx, state) = watch::channel(None);
        let (client, url) = (client.clone(), url.to_string());
        let task = tokio::spawn({
            let (client, url) = (client.clone(), url.clone());
            async move {
                loop {
                    let ok = answers(&client, &url).await;
                    let _ = tx.send(Some(ok));
                    if ok {
                        return;
                    }
                    tokio::time::sleep(PROBE_RETRY).await;
                }
            }
        });
        Self { client, url, state, task }
    }

    /// Whether the service is out of reach now: at once when it did not answer
    /// during the recording, otherwise after asking again.
    pub async fn gone(&self) -> bool {
        let mut state = self.state.clone();
        let answered = state.wait_for(Option::is_some).await.is_ok_and(|s| *s == Some(true));
        !answered || self.gone_since().await
    }

    /// Like [`Self::gone`] for a service known to have answered before.
    pub async fn gone_since(&self) -> bool {
        !answers(&self.client, &self.url).await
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

    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_probe_knows_who_answers() {
        let client = build_client().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                // Any status counts.
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        let probe = Probe::start(&client, &url);
        assert!(!probe.gone().await);
        // It answered during the recording and then the network went away.
        server.abort();
        let _ = server.await;
        assert!(probe.gone().await);
    }

    #[tokio::test]
    async fn silence_during_the_recording_costs_nothing_after_it() {
        let client = build_client().unwrap();
        // Accepts connections (the system's backlog) and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let probe = Probe::start(&client, &format!("http://{}", listener.local_addr().unwrap()));
        tokio::time::sleep(PROBE_LIMIT + Duration::from_millis(200)).await;
        let released = Instant::now();
        assert!(probe.gone().await);
        assert!(released.elapsed() < Duration::from_millis(100));
    }
}
