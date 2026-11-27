use crate::engine::TransferError;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::time::{Duration, Instant, timeout};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayFetchJob {
    pub id: String,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub tab_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayFetchResponse {
    pub ok: bool,
    pub status: u16,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub body_b64: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// Clean-room HTTP fetch relay broker backed by the connected VeloxDM browser extension.
/// Only invoked as a fallback when direct Rust HTTP requests receive 401/403 (e.g., strict
/// CDN TLS/session/token gating), allowing the extension to replay the fetch inside the browser.
#[derive(Default)]
pub struct BrowserRelayBroker {
    queue: Mutex<VecDeque<RelayFetchJob>>,
    waiters: Mutex<HashMap<String, oneshot::Sender<RelayFetchResponse>>>,
    last_poller_seen: Mutex<Option<Instant>>,
    notify: Notify,
}

impl BrowserRelayBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn is_connected(&self) -> bool {
        let g = self.last_poller_seen.lock().await;
        g.map(|t| t.elapsed() < Duration::from_secs(30))
            .unwrap_or(false)
    }

    pub async fn poll_next_job(&self, wait: Duration) -> Option<RelayFetchJob> {
        {
            *self.last_poller_seen.lock().await = Some(Instant::now());
            let mut q = self.queue.lock().await;
            if let Some(job) = q.pop_front() {
                return Some(job);
            }
        }
        let deadline = Instant::now() + wait;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                *self.last_poller_seen.lock().await = Some(Instant::now());
                return None;
            }
            let _ = timeout(rem, self.notify.notified()).await;
            *self.last_poller_seen.lock().await = Some(Instant::now());
            let mut q = self.queue.lock().await;
            if let Some(job) = q.pop_front() {
                return Some(job);
            }
        }
    }

    pub async fn complete_job(&self, id: &str, resp: RelayFetchResponse) -> bool {
        *self.last_poller_seen.lock().await = Some(Instant::now());
        let tx = self.waiters.lock().await.remove(id);
        if let Some(sender) = tx {
            let _ = sender.send(resp);
            true
        } else {
            false
        }
    }

    pub async fn fetch_bytes(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        tab_url: Option<&str>,
    ) -> Result<(u16, String, Vec<u8>)> {
        if !self.is_connected().await {
            anyhow::bail!("browser relay not connected");
        }

        let id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().await.insert(id.clone(), tx);

        let job = RelayFetchJob {
            id: id.clone(),
            url: url.to_string(),
            headers: headers.clone(),
            tab_url: tab_url.map(str::to_string),
        };
        {
            let mut q = self.queue.lock().await;
            q.push_back(job);
        }
        self.notify.notify_one();

        let resp = match timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => anyhow::bail!("browser relay waiter dropped"),
            Err(_) => {
                self.waiters.lock().await.remove(&id);
                anyhow::bail!("browser relay fetch timed out");
            }
        };

        if !resp.ok {
            if resp.status > 0 {
                return Err(TransferError::HttpStatus {
                    status: resp.status,
                    url: url.to_string(),
                    retry_after_secs: None,
                }
                .into());
            }
            anyhow::bail!(
                "browser relay fetch failed: {}",
                resp.error.unwrap_or_else(|| "unknown error".to_string())
            );
        }

        let bytes = BASE64_STANDARD.decode(resp.body_b64.as_bytes())?;
        Ok((resp.status, resp.content_type, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disconnected_broker_fails_fast() {
        let broker = BrowserRelayBroker::new();
        let res = broker
            .fetch_bytes("https://example.com/seg.ts", &HashMap::new(), None)
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn queue_and_complete_relay_job() {
        let broker = BrowserRelayBroker::new();
        let poller = broker.clone();
        let task = tokio::spawn(async move {
            let job = poller
                .poll_next_job(Duration::from_secs(2))
                .await
                .expect("expected queued relay job");
            assert_eq!(job.url, "https://cdn.example.com/playlist.m3u8");
            assert!(
                poller
                    .complete_job(
                        &job.id,
                        RelayFetchResponse {
                            ok: true,
                            status: 200,
                            content_type: "application/vnd.apple.mpegurl".to_string(),
                            body_b64: BASE64_STANDARD.encode(b"#EXTM3U\n#EXT-X-ENDLIST\n"),
                            error: None,
                        },
                    )
                    .await
            );
        });

        // Wait briefly so poller registers connection timestamp cleanly.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let (status, ct, bytes) = broker
            .fetch_bytes(
                "https://cdn.example.com/playlist.m3u8",
                &HashMap::new(),
                Some("https://example.com/watch"),
            )
            .await
            .expect("relay fetch should succeed");
        task.await.unwrap();

        assert_eq!(status, 200);
        assert_eq!(ct, "application/vnd.apple.mpegurl");
        assert!(bytes.starts_with(b"#EXTM3U"));
    }
}
