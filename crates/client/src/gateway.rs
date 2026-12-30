//! The local daemon owns SSH. This client only performs the authenticated
//! upgrade and forwards an explicit install decision to the same target.
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct InstallRequest {
    #[serde(skip)]
    pub(crate) host: String,
    pub(crate) approval: String,
    platform: String,
    directory: String,
    incompatible: bool,
}
impl InstallRequest {
    pub fn platform(&self) -> &str {
        &self.platform
    }
    pub fn incompatible(&self) -> bool {
        self.incompatible
    }
    pub fn directory(&self) -> String {
        self.directory.clone()
    }
}

pub(super) async fn open(
    socket: &mut BufReader<LocalStream>,
    host: &str,
    install: Option<String>,
    ssh_bundle: bool,
) -> io::Result<Option<InstallRequest>> {
    // Old gateways reject unknown fields. Use the client's bundle only when
    // supported and leave custom installations in control of their payloads.
    let bundle = if ssh_bundle && std::env::var_os("HELMR_CORE").is_none() {
        core_path().map(|core| helmr_protocol::SshBundle {
            version: updates::BUNDLED_VERSION.into(),
            core,
        })
    } else {
        None
    };
    write(
        socket,
        &Request {
            id: json!(1),
            command: Command::MachineOpen {
                host: host.into(),
                install,
                bundle,
            },
        },
    )
    .await?;
    let reply = timeout(Duration::from_secs(180), read(socket, &mut vec![])).await??;
    if reply["ok"] != true {
        return Err(io::Error::other(
            reply["error"]["message"].as_str().unwrap_or("连接主机失败"),
        ));
    }
    if reply["result"]["ready"] == true {
        return Ok(None);
    }
    let mut request: InstallRequest = serde_json::from_value(reply["result"].clone())?;
    request.host = host.to_owned();
    Ok(Some(request))
}
