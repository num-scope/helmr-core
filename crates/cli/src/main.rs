//! Helmr's command line. Session replies and streamed events are JSON lines.
mod args;
use anyhow::{Context, Result, bail, ensure};
use clap::ArgMatches;
use helmr_client::{Client, Update};
use helmr_protocol::{Command, MAX_FRAME};
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    process::{Command as Process, Stdio},
    time::Duration,
};
use uuid::Uuid;

fn desktop() -> Result<()> {
    let desktop = std::env::current_exe()?
        .canonicalize()?
        .with_file_name(format!("helmr-desktop{}", std::env::consts::EXE_SUFFIX));
    if !desktop.is_file() {
        args::cli().print_help()?;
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

fn request(host: &str, name: &str, cmd: Command) -> Result<()> {
    let watch = matches!(name, "watch" | "events")
        || (name == "machines" && matches!(cmd, Command::Machines { watch: true }));
    let mut pending = Some(cmd);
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
                let ok = if name == "upload" {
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
            Update::Reply(command, r) => {
                if let Some(error) = r.error {
                    if let Command::Models { provider, .. } = command.as_ref()
                        && error.code == "unsupported_capability"
                    {
                        bail!(
                            "cannot list models for '{provider}' ({})\nCheck available agents with 'helmr provider list' on the same host.",
                            error.code
                        );
                    }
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

fn directory(cwd: &str, remote: bool) -> Result<String> {
    if remote {
        // The execution host may use a different path syntax from the CLI.
        let windows = matches!(cwd.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
        ensure!(
            cwd.starts_with('/') || cwd.starts_with(r"\\") || windows,
            "--host requires an absolute path on the remote machine"
        );
        return Ok(cwd.to_owned());
    }
    let path = std::path::absolute(cwd)?;
    ensure!(path.is_dir(), "not a directory: {}", path.display());
    path.into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("project path is not valid UTF-8"))
}

fn command(name: &str, args: &ArgMatches, remote: bool) -> Result<Command> {
    let value = |key: &str| args.get_one::<String>(key).unwrap().clone();
    let op = || Uuid::new_v4().to_string();
    Ok(match name {
        "status" | "start" => Command::Status {},
        "resources" => Command::Resources {},
        "providers" => Command::Providers {},
        "models" => Command::Models {
            model: args.get_one::<String>("model").cloned(),
            refresh: args.get_flag("refresh"),
            provider: value("AGENT"),
            cwd: args
                .get_one::<String>("CWD")
                .map(|cwd| directory(cwd, remote))
                .transpose()?,
        },
        "bots" => Command::Bots {},
        "machines" => Command::Machines {
            watch: args.get_flag("watch"),
        },
        "workspace" => Command::WorkspaceGet { watch: false },
        "events" | "sessions" => Command::List {
            watch: name == "events",
            cursor: if name == "sessions" {
                args.get_one::<String>("CURSOR").cloned()
            } else {
                None
            },
            limit: Some(100),
            status: None,
            cwd: None,
        },
        "watch" => Command::Subscribe {
            session: value("SESSION"),
            from_seq: args.get_one::<u64>("FROM_SEQ").copied(),
        },
        "create" => {
            let cwd = args.get_one::<String>("CWD").map(String::as_str);
            ensure!(
                !remote || cwd.is_some(),
                "supply a remote project directory with --host"
            );
            Command::Create {
                chat: None,
                op_id: op(),
                provider: value("AGENT"),
                cwd: directory(cwd.unwrap_or("."), remote)?,
                model: None,
                model_source: None,
                settings: None,
                instructions: None,
                bot: None,
            }
        }
        "send" | "upload" | "queue" => {
            let attachments = if name == "upload" {
                args.get_many::<std::path::PathBuf>("FILE")
                    .unwrap()
                    .map(|file| {
                        ensure!(file.is_file(), "not a file: {}", file.display());
                        std::path::absolute(file)?
                            .into_os_string()
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("file path is not valid UTF-8"))
                    })
                    .collect::<Result<_>>()?
            } else {
                Vec::new()
            };
            Command::Send {
                op_id: op(),
                session: value("SESSION"),
                mode: if name == "queue" { "queue" } else { "start" }.into(),
                turn_id: (name == "queue").then(|| value("TURN")),
                turn: None,
                attachments,
                text: input(&value("TEXT"))?,
            }
        }
        "interrupt" => Command::Interrupt {
            op_id: op(),
            session: value("SESSION"),
            turn_id: value("TURN"),
        },
        "resume" => Command::Resume {
            op_id: op(),
            session: value("SESSION"),
        },
        "close" => Command::Close {
            op_id: op(),
            session: value("SESSION"),
        },
        "approve" => Command::Approve {
            op_id: op(),
            session: value("SESSION"),
            turn_id: value("TURN"),
            action_id: value("ACTION"),
            decision: value("DECISION"),
        },
        "call" => {
            let method = value("METHOD");
            let params = match args.get_one::<String>("PARAMS_JSON") {
                Some(raw) => serde_json::from_str(&input(raw)?).context("invalid PARAMS_JSON")?,
                None => json!({}),
            };
            let cmd = serde_json::from_value(json!({"method":method,"params":params}))
                .with_context(|| format!("invalid call to {method}"))?;
            ensure!(
                !matches!(cmd, Command::Hello { .. } | Command::MachineOpen { .. }),
                "use --host for SSH"
            );
            cmd
        }
        _ => unreachable!("unknown command {name}"),
    })
}

fn main() -> Result<()> {
    let mut cli = args::cli();
    let parsed = cli.get_matches_mut();
    if parsed.get_flag("version") {
        ensure!(
            parsed.subcommand().is_none(),
            "--version cannot be combined with a command"
        );
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // A host can precede or follow the command, but never silently replace another target.
    let mut hosts = std::iter::successors(Some(&parsed), |m| m.subcommand().map(|(_, sub)| sub))
        .filter_map(|m| m.try_get_one::<String>("host").ok().flatten());
    let host = hosts.next().map(String::as_str).unwrap_or_default();
    ensure!(hosts.next().is_none(), "specify --host only once");
    let remote = !host.is_empty();
    let Some((name, args)) = parsed.subcommand() else {
        ensure!(
            !remote,
            "expected a command after --host, see 'helmr --help'"
        );
        return desktop();
    };
    let (name, args) = match name {
        "session" | "provider" | "daemon" => {
            let Some((sub, args)) = args.subcommand() else {
                return Ok(cli.find_subcommand_mut(name).unwrap().print_help()?);
            };
            match (name, sub) {
                ("daemon", _) if remote => bail!("daemon commands are local only"),
                ("daemon", "start") => (sub, args),
                ("daemon", action) => return control(&[action]),
                ("session", "list") => ("sessions", args),
                ("provider", "list") => ("providers", args),
                _ => (sub, args),
            }
        }
        "version" | "update" if remote => bail!("{name} is local only"),
        "version" => return control(&["update", "--status"]),
        "update" if args.get_flag("check") => return control(&["update", "--check"]),
        "update" => return control(&["update"]),
        "status" if !remote => return control(&["status"]),
        _ => (name, args),
    };
    let cmd = command(name, args, remote)?;
    request(host, name, cmd)
}
