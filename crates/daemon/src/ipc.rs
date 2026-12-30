use crate::id;
use anyhow::{Context, Result, bail, ensure};
use helmr_core::{Runtime, failure, frame, response};
use helmr_protocol::{Command, MAX_FRAME, MAX_TEXT, Request, Response, VERSION};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::mpsc,
    time::timeout,
};

pub async fn connection(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    token: &str,
    tx: Runtime,
) -> Result<()> {
    let (read, mut write) = tokio::io::split(socket);
    let mut read = BufReader::new(read);
    let mut buf = vec![];
    let first = timeout(Duration::from_secs(5), frame(&mut read, &mut buf)).await??;
    let request: Request = serde_json::from_slice(&first)?;
    let relay = matches!(&request.command, Command::Hello {client,..} if client == "helmr-relay");
    let gateway =
        matches!(&request.command, Command::Hello {client,..} if client == "helmr-gateway");
    let result = match request.command {
        Command::Hello {
            token: t, protocol, ..
        } if t == token => {
            if protocol != VERSION {
                Err(failure("protocol_mismatch", "supported protocol: 1"))
            } else {
                Ok(
                    json!({"protocol":VERSION,"version":env!("CARGO_PKG_VERSION"),
                "max_frame":MAX_FRAME,"max_text":MAX_TEXT,"features":["history","watch","replay","workspace","machine","attachment.put","ssh_bundle"]}),
                )
            }
        }
        _ => Err(failure("unauthorized", "hello required")),
    };
    write
        .write_all(&response(request.id, result.clone()))
        .await?;
    if result.is_err() {
        return Ok(());
    }
    if gateway {
        let first = timeout(Duration::from_secs(5), frame(&mut read, &mut buf)).await??;
        let request: Request = serde_json::from_slice(&first)?;
        let Command::MachineOpen {
            host,
            install,
            bundle,
        } = request.command
        else {
            bail!("expected machine.open");
        };
        return crate::ssh::tunnel(read, write, request.id, host, install, bundle, tx).await;
    }
    let client = id();
    let (out, mut rx) = mpsc::channel::<Vec<u8>>(256);
    let weak_out = out.downgrade();
    tx.connect(client.clone(), out, relay).await?;
    let send = async {
        while let Some(bytes) = rx.recv().await {
            ensure!(bytes.len() <= MAX_FRAME + 1, "response too large");
            timeout(Duration::from_secs(5), write.write_all(&bytes)).await??;
        }
        Ok::<_, anyhow::Error>(())
    };
    let receive = async {
        loop {
            let bytes = frame(&mut read, &mut buf).await?;
            let value: Value = serde_json::from_slice(&bytes)?;
            let req_id = value["id"].clone();
            ensure!(
                req_id.is_u64() || req_id.as_str().is_some_and(|s| s.len() <= 128),
                "invalid request id"
            );
            match serde_json::from_value::<Request>(value) {
                Ok(request) => tx.request(client.clone(), request).await?,
                Err(_) => weak_out
                    .upgrade()
                    .context("client disconnected")?
                    .try_send(response(
                        req_id,
                        Err(failure(
                            "invalid_request",
                            "unknown method or invalid params",
                        )),
                    ))
                    .map_err(|_| anyhow::anyhow!("slow client"))?,
            }
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {r=send=>r,r=receive=>r};
    tx.disconnect(client).await;
    result
}

pub async fn control(
    socket: helmr_client::LocalStream,
    token: String,
    action: &str,
) -> Result<Value> {
    let mut stream = BufReader::new(socket);
    for (id, command) in [
        (
            1,
            Command::Hello {
                token,
                protocol: VERSION,
                client: "helmr-core".into(),
            },
        ),
        (
            2,
            match action {
                "restart" => Command::Restart {},
                "stop" => Command::Stop {},
                "stop-if-idle" => Command::StopIfIdle {},
                _ => Command::Status {},
            },
        ),
    ] {
        let mut bytes = serde_json::to_vec(&Request {
            id: json!(id),
            command,
        })?;
        bytes.push(b'\n');
        stream.get_mut().write_all(&bytes).await?;
        let reply: Response = serde_json::from_slice(&frame(&mut stream, &mut vec![]).await?)?;
        if let Some(error) = reply.error {
            bail!("{}", error.message);
        }
        if id == 2 {
            return reply.result.context("missing response");
        }
    }
    unreachable!()
}
