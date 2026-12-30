//! Optional host-local webhook bridge. Nothing listens without an explicit configuration.
use super::*;
use hmac::{Hmac, Mac};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: Option<std::net::SocketAddr>,
    secret: Option<String>,
    outbound: Option<String>,
}
impl Hub {
    pub(super) fn configure_hooks(&mut self, tx: mpsc::Sender<EngineMsg>) {
        let Ok(data) = fs::read(self.path.with_file_name("webhooks.json")) else {
            return;
        };
        let Ok(config) = serde_json::from_slice::<Config>(&data) else {
            eprintln!("Invalid webhooks.json");
            return;
        };
        self.outbound = config.outbound.filter(|v| v.starts_with("https://"));
        self.board.outbound = self.outbound.is_some();
        let (Some(addr), Some(secret)) = (config.listen, config.secret) else {
            return;
        };
        if !addr.ip().is_loopback() || secret.len() < 32 {
            return;
        }
        let listener = std::net::TcpListener::bind(addr).and_then(|l| {
            l.set_nonblocking(true)?;
            TcpListener::from_std(l)
        });
        let Ok(listener) = listener else {
            eprintln!("Webhook listener unavailable");
            return;
        };
        self.board.inbound = true;
        let secret = Arc::new(secret);
        tokio::spawn(async move {
            let limit = Arc::new(tokio::sync::Semaphore::new(8));
            let mut window = tokio::time::Instant::now();
            let mut count = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                if window.elapsed() > Duration::from_secs(60) {
                    window = tokio::time::Instant::now();
                    count = 0
                }
                if count >= 60 {
                    continue;
                }
                let Ok(permit) = limit.clone().try_acquire_owned() else {
                    continue;
                };
                count += 1;
                let (secret, tx) = (secret.clone(), tx.clone());
                tokio::spawn(async move {
                    let _permit = permit;
                    let ok = tokio::time::timeout(
                        Duration::from_secs(5),
                        receive(&mut stream, &secret, tx),
                    )
                    .await
                    .is_ok_and(|r| r.is_ok());
                    let status = if ok {
                        "202 Accepted"
                    } else {
                        "400 Bad Request"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
    }
}

async fn receive(stream: &mut TcpStream, secret: &str, tx: mpsc::Sender<EngineMsg>) -> Result<()> {
    let mut bytes = Vec::new();
    let mut buf = [0; 4096];
    let (offset, key, signature, size, time) = loop {
        anyhow::ensure!(bytes.len() < 8192);
        let n = stream.read(&mut buf).await?;
        anyhow::ensure!(n != 0);
        bytes.extend_from_slice(&buf[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        if let httparse::Status::Complete(offset) = request.parse(&bytes)? {
            anyhow::ensure!(
                request.method == Some("POST")
                    && !request
                        .headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
            );
            let header = |name: &str| -> Result<String> {
                let mut all = request
                    .headers
                    .iter()
                    .filter(|h| h.name.eq_ignore_ascii_case(name));
                let h = all
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing header"))?;
                anyhow::ensure!(all.next().is_none());
                Ok(std::str::from_utf8(h.value)?.into())
            };
            let key = request
                .path
                .unwrap_or_default()
                .strip_prefix("/hooks/")
                .unwrap_or_default();
            anyhow::ensure!(!key.is_empty() && key.len() < 96);
            break (
                offset,
                key.to_owned(),
                header("x-helmr-signature")?,
                header("content-length")?.parse::<usize>()?,
                header("x-helmr-timestamp")?,
            );
        }
    };
    anyhow::ensure!(
        size <= 12000 && size > 0 && time.parse::<u64>()?.abs_diff(now() / 1000) <= 300
    );
    let have = bytes.len();
    anyhow::ensure!(have <= offset + size);
    bytes.resize(offset + size, 0);
    stream.read_exact(&mut bytes[have..]).await?;
    let body = &bytes[offset..];
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())?;
    mac.update(format!("{time}.{key}.").as_bytes());
    mac.update(body);
    use base64::Engine as _;
    mac.verify_slice(&base64::engine::general_purpose::STANDARD.decode(signature)?)?;
    let payload: Value = serde_json::from_slice(body)?;
    let event = payload["id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing id"))?;
    let tag = digest(&format!("hook:{key}:{event}"));
    let (send, reply) = tokio::sync::oneshot::channel();
    tx.try_send(EngineMsg::Work(Signal::Hook(
        key,
        tag,
        std::str::from_utf8(body)?.into(),
        send,
    )))
    .map_err(|_| anyhow::anyhow!("busy"))?;
    anyhow::ensure!(reply.await?);
    Ok(())
}

pub(super) fn send(url: String, t: &Task, tx: mpsc::Sender<EngineMsg>) {
    let body =
        json!({"task":t.id,"rule":t.rule,"status":t.state(),"attention":t.attention}).to_string();
    let id = t.id.clone();
    tokio::task::spawn_blocking(move || {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .max_redirects(0)
            .build()
            .new_agent();
        if !agent
            .post(url)
            .content_type("application/json")
            .send(body)
            .is_ok_and(|r| r.status().is_success())
        {
            let _ = tx.blocking_send(EngineMsg::Work(Signal::DeliveryFailed(id)));
        }
    });
}
