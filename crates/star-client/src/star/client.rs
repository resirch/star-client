use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

const STAR_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub puuid: String,
    pub client_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub session_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub session_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeregisterRequest {
    pub session_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryRequest {
    pub puuids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResponse {
    pub star_users: Vec<String>,
}

pub struct StarClient {
    http: reqwest::Client,
    backend_url: String,
    session_token: Arc<RwLock<Option<String>>>,
    heartbeat_active: Arc<AtomicBool>,
}

impl StarClient {
    pub fn new(backend_url: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            backend_url: backend_url.trim_end_matches('/').to_string(),
            session_token: Arc::new(RwLock::new(None)),
            heartbeat_active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub async fn register(&self, puuid: &str) -> Result<()> {
        let url = format!("{}/api/register", self.backend_url);
        let resp: RegisterResponse = self
            .http
            .post(&url)
            .timeout(STAR_REQUEST_TIMEOUT)
            .json(&RegisterRequest {
                puuid: puuid.to_string(),
                client_version: env!("CARGO_PKG_VERSION").to_string(),
            })
            .send()
            .await?
            .json()
            .await?;

        *self.session_token.write().await = Some(resp.session_token);
        tracing::info!("Registered with star backend");
        Ok(())
    }

    /// Returns false when the backend doesn't know this session.
    async fn heartbeat(&self) -> Result<bool> {
        let Some(token) = self.session_token.read().await.clone() else {
            return Ok(false);
        };
        let url = format!("{}/api/heartbeat", self.backend_url);
        let resp = self
            .http
            .post(&url)
            .timeout(STAR_REQUEST_TIMEOUT)
            .json(&HeartbeatRequest {
                session_token: token,
            })
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        resp.error_for_status()?;
        Ok(true)
    }

    /// Sends a heartbeat, and registers again if the backend forgot this session
    /// or the first registration never went through.
    async fn keep_registered(&self, puuid: &str) -> Result<()> {
        if !self.heartbeat().await? {
            self.register(puuid).await?;
        }
        Ok(())
    }

    pub async fn deregister(&self) -> Result<()> {
        let token = self.session_token.write().await.take();
        self.heartbeat_active.store(false, Ordering::Relaxed);
        if let Some(token) = token {
            let url = format!("{}/api/deregister", self.backend_url);
            let _ = self
                .http
                .post(&url)
                .timeout(STAR_REQUEST_TIMEOUT)
                .json(&DeregisterRequest {
                    session_token: token,
                })
                .send()
                .await;
        }
        Ok(())
    }

    pub async fn query(&self, puuids: &[String]) -> Result<Vec<String>> {
        let url = format!("{}/api/query", self.backend_url);
        let resp: QueryResponse = self
            .http
            .post(&url)
            .timeout(STAR_REQUEST_TIMEOUT)
            .json(&QueryRequest {
                puuids: puuids.to_vec(),
            })
            .send()
            .await?
            .json()
            .await?;
        Ok(resp.star_users)
    }

    pub fn start_heartbeat_loop(self: &Arc<Self>, puuid: &str) {
        self.heartbeat_active.store(true, Ordering::Relaxed);
        let client = Arc::clone(self);
        let puuid = puuid.to_string();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                if !client.heartbeat_active.load(Ordering::Relaxed) {
                    tracing::debug!("Heartbeat loop stopped");
                    break;
                }
                if let Err(e) = client.keep_registered(&puuid).await {
                    tracing::warn!("Heartbeat failed: {}", e);
                }
                // The session may have ended while we were registering again.
                if !client.heartbeat_active.load(Ordering::Relaxed) {
                    let _ = client.deregister().await;
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A backend that answers registrations and has forgotten every session.
    async fn forgetful_backend() -> (String, Arc<RwLock<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let paths = Arc::new(RwLock::new(Vec::new()));
        let seen = Arc::clone(&paths);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = vec![0; 4096];
                let read = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]).to_string();
                let path = request.split(' ').nth(1).unwrap_or_default().to_string();
                let (status, body) = if path == "/api/register" {
                    ("200 OK", r#"{"session_token":"new"}"#)
                } else {
                    ("404 Not Found", "")
                };
                seen.write().await.push(path);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
                let _ = socket.read_to_end(&mut Vec::new()).await;
            }
        });
        (url, paths)
    }

    #[tokio::test]
    async fn registers_again_when_the_backend_forgot_the_session() {
        let (url, paths) = forgetful_backend().await;
        let client = StarClient::new(&url);
        *client.session_token.write().await = Some("old".into());

        client.keep_registered("puuid").await.unwrap();

        assert_eq!(*paths.read().await, ["/api/heartbeat", "/api/register"]);
        assert_eq!(client.session_token.read().await.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn registers_later_when_the_first_try_failed() {
        let (url, paths) = forgetful_backend().await;
        let client = StarClient::new(&url);

        client.keep_registered("puuid").await.unwrap();

        assert_eq!(*paths.read().await, ["/api/register"]);
    }
}
