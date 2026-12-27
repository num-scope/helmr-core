//! Stdio transport for an authenticated SSH login on the daemon's host.
use anyhow::{Result, ensure};
use helmr_core::frame;
use helmr_protocol::{Command, Request};
use std::{path::Path, time::Duration};
use tokio::{
    io::{self, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

pub async fn bridge(home: &Path) -> Result<()> {
    let mut input = BufReader::new(io::stdin());
    let mut output = io::stdout();
    let mut hello: Request = serde_json::from_slice(
        &timeout(Duration::from_secs(10), frame(&mut input, &mut Vec::new())).await??,
    )?;
    let Command::Hello { token, .. } = &mut hello.command else {
        anyhow::bail!("expected hello")
    };
    ensure!(token.is_empty(), "SSH client must not send a local token");
    let mut socket = UnixStream::connect(home.join("core.sock")).await?;
    *token = std::fs::read_to_string(home.join("core.token"))?;
    let mut data = serde_json::to_vec(&hello)?;
    data.push(b'\n');
    socket.write_all(&data).await?;
    let (mut read, mut write) = socket.into_split();
    tokio::select! {
        result=io::copy(&mut input,&mut write)=>{result?;},
        result=io::copy(&mut read,&mut output)=>{result?;},
    }
    Ok(())
}
