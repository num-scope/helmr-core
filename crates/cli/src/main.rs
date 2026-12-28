//! Helmr's command line. Session replies and streamed events are JSON lines.
use anyhow::{Context, Result, bail, ensure};
use helmr_client::{Client, Update};
use helmr_protocol::{Command, MAX_FRAME};
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    process::{Command as Process, Stdio},
    time::Duration,
};
use uuid::Uuid;

const HELP: &str = r#"Usage: helmr [--host SSH_ALIAS] COMMAND

  helmr                         Open the bundled desktop app, or show help
  helmr daemon start|status|restart|stop-if-idle|stop
  helmr version                 Show installed and running Core versions and protocol
  helmr update [--check]        Update the local Core or only check for a release
  helmr --help | --version

Local and SSH commands:
  status | resources | providers | models AGENT [CWD] | bots | machines [--watch] | workspace
  sessions [CURSOR] | events | watch SESSION [FROM_SEQ]
  create AGENT CWD | send SESSION TEXT | upload SESSION TEXT FILE... | queue SESSION TURN TEXT
  interrupt SESSION TURN | resume SESSION | close SESSION
  approve SESSION TURN ACTION accept|decline
  call METHOD [PARAMS_JSON]
Use - for stdin in place of text or params. Paths are interpreted on the execution host.
Local status never starts a stopped daemon. Other session commands start it on demand.
"#;

const DAEMON_HELP: &str = r#"Usage: helmr daemon COMMAND
  start         Start the local daemon in the background, or reuse it
  status        Inspect the local daemon without starting it
  restart       Restart the engine and keep active agents
  stop-if-idle  Stop only if there are no active tasks, approvals, uploads or Git jobs
  stop          Stop the daemon and interrupt all active agents
"#;

fn desktop() -> Result<()> {
    let desktop = std::env::current_exe()?
        .canonicalize()?
        .with_file_name(format!("helmr-desktop{}", std::env::consts::EXE_SUFFIX));
    if !desktop.is_file() {
        print!("{HELP}");
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if let Some(app) = desktop.ancestors().nth(3)
        && app.extension().is_some_and(|ext| ext == "app")
        && app.join("Contents/Info.plist").is_file()
    {
        ensure!(
            Process::new("/usr/bin/open").arg(app).status()?.success(),
            "unable to open Helmr"
        );
        return Ok(());
    }
    let mut app = Process::new(desktop);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        app.process_group(0);
    }
    app.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("unable to open Helmr")?;
    Ok(())
}

fn control(args: &[&str]) -> Result<()> {
    let bin =
        helmr_client::core_path().context("missing Helmr backend, reinstall or rebuild Helmr")?;
    let status = Process::new(bin)
        .args(args)
        .status()
        .context("unable to run the Helmr backend")?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn input(s: &str) -> Result<String> {
    if s != "-" {
        return Ok(s.into());
    }
    let mut text = String::new();
    io::stdin()
        .take(MAX_FRAME as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_FRAME, "input exceeds frame limit");
    Ok(text)
}

fn command(args: &[&str]) -> Result<Command> {
    let op = Uuid::new_v4().to_string();
    let (method, params) = match args {
        ["status"] => ("core.status", json!({})),
        ["resources"] => ("core.resources", json!({})),
        ["providers"] => ("provider.list", json!({})),
        ["models", provider] => ("provider.models", json!({"provider":provider})),
        ["models", provider, cwd] => ("provider.models", json!({"provider":provider,"cwd":cwd})),
        ["bots"] => ("bot.list", json!({})),
        ["machines", "--watch"] => ("machine.list", json!({"watch":true})),
        ["machines"] => ("machine.list", json!({})),
        ["workspace"] => ("workspace.get", json!({})),
        ["events"] | ["sessions"] => (
            "session.list",
            json!({"watch":args[0]=="events","limit":100}),
        ),
        ["sessions", cursor] => ("session.list", json!({"cursor":cursor,"limit":100})),
        ["watch", session] => ("session.subscribe", json!({"session":session})),
        ["watch", session, seq] => (
            "session.subscribe",
            json!({"session":session,"from_seq":seq.parse::<u64>()?}),
        ),
        ["create", provider, cwd] => (
            "session.create",
            json!({"op_id":op,"provider":provider,"cwd":cwd}),
        ),
        ["upload", session, text, first, rest @ ..] => {
            let files = std::iter::once(first)
                .chain(rest)
                .map(std::path::absolute)
                .collect::<io::Result<Vec<_>>>()?;
            (
                "message.send",
                json!({"op_id":op,"session":session,"mode":"start","text":input(text)?,"attachments":files}),
            )
        }
        ["send", session, text] => (
            "message.send",
            json!({"op_id":op,"session":session,"mode":"start","text":input(text)?}),
        ),
        ["queue", session, turn, text] => (
            "message.send",
            json!({"op_id":op,"session":session,"turn_id":turn,"mode":"queue","text":input(text)?}),
        ),
        ["interrupt", session, turn] => (
            "run.interrupt",
            json!({"op_id":op,"session":session,"turn_id":turn}),
        ),
        ["resume", session] => ("session.resume", json!({"op_id":op,"session":session})),
        ["close", session] => ("session.close", json!({"op_id":op,"session":session})),
        ["approve", session, turn, action, decision] => (
            "approval.answer",
            json!({"op_id":op,"session":session,"turn_id":turn,"action_id":action,"decision":decision}),
        ),
        ["call", method, params] => (*method, serde_json::from_str(&input(params)?)?),
        ["call", method] => (*method, json!({})),
        _ => bail!("{HELP}"),
    };
    let cmd: Command = serde_json::from_value(json!({"method":method,"params":params}))?;
    ensure!(
        !matches!(cmd, Command::Hello { .. } | Command::MachineOpen { .. }),
        "use --host for SSH"
    );
    Ok(cmd)
}

fn main() -> Result<()> {
    let values: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = values.iter().map(String::as_str).collect();
    let (host, args) = match args.as_slice() {
        [] => return desktop(),
        ["-h" | "--help" | "help"] => {
            print!("{HELP}");
            return Ok(());
        }
        ["--version" | "-V"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        ["--host", target, rest @ ..] => {
            ensure!(helmr_client::valid_host(target), "invalid SSH host");
            (*target, rest)
        }
        other => ("", other),
    };
    let cmd = match args {
        ["version" | "update", ..] if !host.is_empty() => bail!("updates are local only"),
        ["version"] => return control(&["update", "--status"]),
        ["update"] | ["update", "--check"] => return control(args),
        ["update", ..] => bail!("Usage: helmr update [--check]"),
        ["daemon", ..] if !host.is_empty() => bail!("daemon commands are local only"),
        ["daemon"] | ["daemon", "-h" | "--help" | "help"] => {
            print!("{DAEMON_HELP}");
            return Ok(());
        }
        // Client::start performs the authenticated, idempotent background launch.
        ["daemon", "start"] => Command::Status {},
        [
            "daemon",
            action @ ("status" | "restart" | "stop" | "stop-if-idle"),
        ] => {
            return control(&[action]);
        }
        ["daemon", ..] => bail!("{DAEMON_HELP}"),
        ["status"] if host.is_empty() => return control(&["status"]),
        _ => command(args)?,
    };
    let mut pending = Some(cmd);
    let watch =
        args == ["machines", "--watch"] || matches!(args.first(), Some(&"watch" | &"events"));
    let client = Client::start(host.into(), || {});
    let mut streaming = false;
    loop {
        let update = if streaming {
            client.inbox.recv().context("disconnected")?
        } else {
            client
                .inbox
                .recv_timeout(Duration::from_secs(60))
                .context("daemon did not reply")?
        };
        match update {
            Update::Connected => {
                let cmd = pending.take().context("connection changed")?;
                let ok = if args[0] == "upload" {
                    client.send_with_upload(cmd)
                } else {
                    client.send(cmd)
                };
                ensure!(ok, "disconnected");
            }
            Update::InstallRequired(request) => bail!(
                "{} requires installation on {host}. Confirm in Helmr first.",
                request.platform()
            ),
            Update::Offline(message) => bail!("{message}"),
            Update::Event(event, data) => println!("{}", json!({"event":event,"data":data})),
            Update::Reply(_, r) => {
                if let Some(error) = r.error {
                    bail!("{} ({})", error.message, error.code);
                }
                println!("{}", r.result.unwrap_or(Value::Null));
                if !watch {
                    return Ok(());
                }
                streaming = true;
            }
        }
    }
}
