//! Shared HTTP client, connection warm-up and the check whether a service can
//! be reached at all.

use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::Client;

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

/// A service asked every [`ASK_EVERY`] that has not answered for this long is
/// out of reach. One lost question is within the limit; an answer normally
/// takes 0.1–0.5 s. Without internet a request often fails only by its time
/// limit, not with an error.
pub const SILENCE: Duration = Duration::from_millis(2_500);
const ASK_EVERY: Duration = Duration::from_secs(1);
/// Longer than the usual gap between two answers.
pub const ANSWER_OVERDUE: Duration = Duration::from_millis(1_500);

/// Separate from the client of the real requests: a question must not queue
/// behind an upload in one HTTP/2 connection. With HTTP/1 a question without
/// an answer keeps its dead connection to itself and the next opens another.
/// A redirect is an answer (a local endpoint may point to a login page on the
/// internet).
static PROBE_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    install_crypto_provider();
    let client = Client::builder().http1_only().redirect(reqwest::redirect::Policy::none()).build();
    client.expect("HTTP client; the one for requests is built the same way at startup")
});

/// Keeps asking a service during a dictation, so that at any moment it is
/// known when it last answered and nothing has to wait to find out.
#[derive(Debug)]
pub struct Probe {
    started: Instant,
    heard: Arc<Mutex<Heard>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Debug, Default)]
struct Heard {
    last: Option<Instant>,
    /// A question failed with an error.
    refused: bool,
}

impl Probe {
    /// Ask until the probe is dropped.
    pub fn start(url: &str) -> Self {
        let heard = Arc::new(Mutex::new(Heard::default()));
        let task = tokio::spawn({
            let (url, heard) = (url.to_string(), heard.clone());
            async move {
                let mut questions = tokio::task::JoinSet::new();
                let mut tick = tokio::time::interval(ASK_EVERY);
                // After a suspended computer wakes up, don't ask for the whole break.
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            let url = url.clone();
                            questions.spawn(async move { warm_up(&PROBE_CLIENT, &url).await });
                        }
                        Some(Ok(answer)) = questions.join_next() => {
                            let mut heard = heard.lock().expect("probe");
                            match answer {
                                Ok(_) => heard.last = Some(Instant::now()),
                                Err(_) => heard.refused = true,
                            }
                        }
                    }
                }
            }
        });
        Self { started: Instant::now(), heard, task }
    }

    /// When the service last answered.
    pub fn answered(&self) -> Option<Instant> {
        self.heard.lock().expect("probe").last
    }

    /// No answer for `window`, or only errors from the start.
    pub fn silent(&self, window: Duration) -> bool {
        let heard = self.heard.lock().expect("probe");
        match heard.last {
            Some(at) => at.elapsed() >= window,
            None => heard.refused || self.started.elapsed() >= window,
        }
    }

    /// Whether the service is out of reach after `failure` of another one:
    /// waits for a recent answer from after it, at least `grace` and until
    /// [`SILENCE`].
    pub async fn gone_after(&self, failure: Instant, grace: Duration) -> bool {
        loop {
            if self.answered().is_some_and(|at| at > failure && at.elapsed() < ANSWER_OVERDUE) {
                return false;
            }
            if failure.elapsed() >= grace && self.silent(SILENCE) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_probe_knows_when_a_service_last_answered() {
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
        for _ in 0..22 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!probe.silent(SILENCE));
        }
        assert!(!probe.gone_after(Instant::now(), Duration::ZERO).await);
        // The network goes away: known without asking anything more.
        server.abort();
        let _ = server.await;
        assert!(probe.gone_after(Instant::now(), Duration::ZERO).await);
        assert!(probe.answered().unwrap().elapsed() >= SILENCE);
    }

    #[tokio::test]
    async fn a_service_silent_from_the_start_is_out_of_reach() {
        // Accepts connections (the system's backlog) and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let probe = Probe::start(&format!("http://{}", listener.local_addr().unwrap()));
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert!(!probe.silent(SILENCE));
        tokio::time::sleep(Duration::from_millis(1_400)).await;
        assert!(probe.silent(SILENCE));
    }
}
