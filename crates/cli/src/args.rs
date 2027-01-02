use clap::{Command, arg, value_parser};

const EXAMPLES: &str = "Examples:
  helmr daemon status
  helmr provider list
  helmr session create codex .
  helmr session send SESSION \"Review the current changes\"
  helmr --host build-server session list

Shortcuts: sessions, create, send, upload, queue, watch, events, approve,
           interrupt, resume, close, providers, models

With no arguments, open the bundled desktop app or show this help.
Use 'helmr help <command>' for details. Streams print one JSON object per line.";

pub fn cli() -> Command {
    let daemon = Command::new("daemon")
        .about("Manage the local background service")
        .subcommand(Command::new("start").about("Start the daemon or reuse it if already running"))
        .subcommand(Command::new("status").about("Check status without starting the daemon"))
        .subcommand(Command::new("restart").about("Restart the engine and keep active agents"))
        .subcommand(
            Command::new("stop-if-idle")
                .about("Stop only if no tasks, approvals, uploads or Git jobs are pending"),
        )
        .subcommand(Command::new("stop").about("Stop the daemon and interrupt all active agents"));

    let provider = Command::new("provider")
        .display_order(2)
        .about("Discover agents and their models")
        .subcommand(Command::new("list").about("List available agents and their capabilities"))
        .subcommand(
            Command::new("models")
                .about("List models supported by an installed agent")
                .arg(arg!(--refresh "Refresh model and command discovery"))
                .arg(arg!(--model <MODEL> "Inspect controls for an Antigravity model"))
                .arg(arg!(<AGENT> "Agent ID from 'helmr provider list'"))
                .arg(arg!([CWD] "Project directory on the execution host")),
        );

    let session_id = arg!(<SESSION> "Session ID from 'helmr session list'");
    let turn = arg!(<TURN> "Active turn ID (active_turn_id)");
    let text =
        arg!(<TEXT> "Message text, or - for stdin. Use -- before text starting with a hyphen");
    let session = Command::new("session")
        .display_order(1)
        .about("Manage sessions, send messages and follow progress")
        .subcommand(Command::new("list")
            .about("List up to 100 sessions")
            .arg(arg!([CURSOR] "Cursor from the previous page")))
        .subcommand(Command::new("create")
            .about("Create a session in a project directory")
            .arg(arg!(<AGENT> "Agent ID from 'helmr provider list'"))
            .arg(arg!([CWD] "Defaults to the current directory locally. Required and absolute with --host")))
        .subcommand(Command::new("send")
            .about("Start a turn with a message")
            .arg(session_id.clone()).arg(text.clone()))
        .subcommand(Command::new("upload")
            .about("Send a message with one or more local files")
            .arg(session_id.clone()).arg(text.clone())
            .arg(arg!(<FILE> ... "Local file, including for SSH sessions").value_parser(value_parser!(std::path::PathBuf))))
        .subcommand(Command::new("queue")
            .about("Queue a message after the active turn")
            .arg(session_id.clone()).arg(turn.clone()).arg(text))
        .subcommand(Command::new("watch")
            .about("Follow a session until Ctrl+C")
            .arg(session_id.clone())
            .arg(arg!([FROM_SEQ] "Resume after this sequence number").value_parser(value_parser!(u64))))
        .subcommand(Command::new("events").about("Follow changes across sessions until Ctrl+C"))
        .subcommand(Command::new("approve")
            .about("Answer an approval request")
            .arg(session_id.clone()).arg(turn.clone())
            .arg(arg!(<ACTION> "Pending action ID"))
            .arg(arg!(<DECISION>).value_parser(["accept", "decline"])))
        .subcommand(Command::new("interrupt")
            .about("Interrupt the active turn")
            .arg(session_id.clone()).arg(turn))
        .subcommand(Command::new("resume")
            .about("Resume a failed session if its agent supports recovery")
            .arg(session_id.clone()))
        .subcommand(Command::new("close")
            .about("Close a session and stop its agent")
            .arg(session_id));

    let host =
        arg!(--host <SSH_ALIAS> "Run a command on an SSH host").value_parser(|host: &str| {
            helmr_client::valid_host(host)
                .then(|| host.to_owned())
                .ok_or("invalid SSH host")
        });
    let mut root = Command::new("helmr")
        .bin_name("helmr")
        .about("Manage Helmr agents and sessions locally or over SSH")
        .after_help(EXAMPLES)
        .arg(arg!(-V --version "Print the CLI version").exclusive(true))
        .arg(host.clone())
        .subcommand(
            Command::new("status")
                .about("Show service status without starting a stopped local daemon"),
        )
        .subcommand(Command::new("resources").about("Show agent processes and memory use"))
        .subcommand(
            Command::new("machines")
                .about("List configured hosts and their activity")
                .arg(arg!(--watch "Follow changes until Ctrl+C")),
        )
        .subcommand(Command::new("workspace").about("Show the current workspace"))
        .subcommand(Command::new("bots").about("List configured bots"))
        .subcommand(
            Command::new("call")
                .about("Call a protocol method with JSON parameters")
                .arg(arg!(<METHOD> "Protocol method, e.g. core.status"))
                .arg(arg!([PARAMS_JSON] "JSON object, or - to read from stdin")),
        );

    // Keep the original flat commands and their help in sync with the grouped commands.
    for (group, list) in [(session, "sessions"), (provider, "providers")] {
        for cmd in group.get_subcommands() {
            let mut shortcut = cmd.clone().hide(true);
            if cmd.get_name() == "list" {
                shortcut = shortcut.name(list);
            }
            root = root.subcommand(shortcut);
        }
        root = root.subcommand(group);
    }
    root.mut_subcommands(|cmd| {
        cmd.arg(host.clone())
            .mut_subcommands(|sub| sub.arg(host.clone()))
    })
    .subcommand(daemon.display_order(3))
    .subcommand(
        Command::new("version")
            .about("Show local installed and running Core versions and protocol"),
    )
    .subcommand(
        Command::new("update")
            .about("Install a compatible local Core update")
            .arg(arg!(--check "Check for an update without installing it")),
    )
}
