#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command},
    thread::sleep,
    time::Duration,
};

struct Daemon {
    home: PathBuf,
    child: Option<Child>,
}

impl Daemon {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("hm-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        Self { home, child: None }
    }

    fn start(&mut self) {
        self.start_with(&[]);
    }
    fn start_with(&mut self, vars: &[(&str, &str)]) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_helmr-core"))
            .env("HELMR_HOME", &self.home)
            .env("CODEX_HOME", &self.home)
            .env("PI_CODING_AGENT_DIR", &self.home)
            .env("GROK_HOME", &self.home)
            .env("PATH", &self.home)
            .envs(vars.iter().copied())
            .args(["daemon", "--fake"])
            .spawn()
            .unwrap();
        for _ in 0..200 {
            if UnixStream::connect(self.home.join("core.sock")).is_ok() {
                self.child = Some(child);
                return;
            }
            assert!(child.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("daemon startup timeout")
    }

    fn connect(&self) -> Client {
        let socket = UnixStream::connect(self.home.join("core.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut client = Client {
            reader: BufReader::new(socket),
            queued: VecDeque::new(),
            id: 0,
        };
        let token = fs::read_to_string(self.home.join("core.token")).unwrap();
        client.call(
            "hello",
            json!({"client":"tests","token":token,"protocol":1}),
        );
        client
    }

    fn stop(&mut self) {
        self.connect().call("core.stop", json!({}));
        assert!(self.child.take().unwrap().wait().unwrap().success());
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn provider_paths_are_host_local_and_version_detection_is_explicit() {
    let mut daemon = Daemon::new();
    let custom = daemon.home.join("custom pi");
    let default = daemon.home.join("pi");
    for (file, version) in [(&custom, "2.0.0"), (&default, "1.0.0")] {
        fs::write(
            file,
            format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho pi {version}\n"),
        )
        .unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }
    daemon.start();
    let mut client = daemon.connect();
    assert_eq!(
        client.call("provider.list", json!({}))["provider_settings"],
        true
    );
    assert_eq!(
        client.call("provider.inspect", json!({}))["pi"]["version"],
        "1.0.0"
    );
    client.call("provider.set_path", json!({"provider":"pi","path":custom}));
    assert_eq!(
        client.request("provider.set_path", json!({"provider":"pi","path":"pi"}))["ok"],
        false
    );
    daemon.stop();
    daemon.start();
    let mut client = daemon.connect();
    let result = client.call("provider.inspect", json!({}));
    assert_eq!(result["pi"]["version"], "2.0.0");
    fs::remove_file(custom).unwrap();
    let result = client.call("provider.inspect", json!({}));
    assert!(result["pi"]["path"].is_null() && result["pi"]["custom"].is_string());
    client.call("provider.set_path", json!({"provider":"pi","path":null}));
    assert_eq!(
        client.call("provider.inspect", json!({}))["pi"]["version"],
        "1.0.0"
    );
    daemon.stop();
}

#[test]
fn bridge_exits_when_daemon_stops_with_ssh_input_still_open() {
    use std::process::Stdio;

    let mut daemon = Daemon::new();
    daemon.start();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_helmr-core"))
        .arg("bridge")
        .env("HELMR_HOME", &daemon.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let hello =
        json!({"method":"hello", "id":1, "params":{"protocol":1, "token":"", "client":"test"}});
    writeln!(bridge.stdin.as_mut().unwrap(), "{hello}").unwrap();
    let mut line = String::new();
    BufReader::new(bridge.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ok"], true);

    daemon.stop();
    // wait() would close stdin itself, hiding a bridge stuck on an idle SSH channel.
    for _ in 0..200 {
        if let Some(status) = bridge.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        sleep(Duration::from_millis(10));
    }
    let _ = bridge.kill();
    let _ = bridge.wait();
    panic!("bridge failed to signal the closed daemon connection");
}

struct Client {
    reader: BufReader<UnixStream>,
    queued: VecDeque<Value>,
    id: u64,
}
impl Client {
    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.reader.read_line(&mut line).unwrap() > 0,
            "unexpected disconnect"
        );
        serde_json::from_str(&line).unwrap()
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.reader.get_mut(),
            "{}",
            json!({"method":method,"id":self.id,"params":params})
        )
        .unwrap();
        loop {
            let msg = self.read();
            if msg["id"] == self.id {
                return msg;
            }
            assert!(msg.get("event").is_some());
            self.queued.push_back(msg);
        }
    }
    fn call(&mut self, method: &str, params: Value) -> Value {
        let msg = self.request(method, params);
        assert_eq!(msg["ok"], true, "{method}: {msg}");
        msg["result"].clone()
    }
    fn event(&mut self, name: &str) -> Value {
        loop {
            let msg = self.queued.pop_front().unwrap_or_else(|| self.read());
            if msg["event"] == name {
                return msg["data"].clone();
            }
        }
    }
    fn snapshot(&mut self, session: &Value) -> Value {
        self.call("session.subscribe", json!({"session":session}));
        self.event("session.snapshot")
    }
    fn send(&mut self, session: &Value, op: &str, text: &str) -> Value {
        self.call(
            "message.send",
            json!({"session":session,"mode":"start","op_id":op,"text":text}),
        )
    }
}

#[test]
fn claude_import_stream_and_tool_decisions_share_one_session() {
    let mut daemon = Daemon::new();
    let root = &daemon.home;
    let cli = root.join("claude");
    fs::write(root.join("settings.json"), r#"{"env":{"ANTHROPIC_MODEL":"sonnet","ANTHROPIC_AUTH_TOKEN":"PRIVATE"},"availableModels":["sonnet","opus"]}"#).unwrap();
    let slug = root
        .to_string_lossy()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let dir = root.join("projects").join(slug);
    fs::create_dir_all(&dir).unwrap();
    let reference = "cf34ab6e-bd3a-4953-bf6f-af50dce326fb";
    let rows = [
        json!({"type":"user","sessionId":reference,"cwd":root,"message":{"content":"Previous question"}}),
        json!({"type":"assistant","cwd":root,"message":{"content":[{"type":"thinking","thinking":"PRIVATE"},{"type":"text","text":"Previous answer"}]}}),
        json!({"type":"user","cwd":root,"message":{"content":[{"type":"tool_result","content":"PRIVATE"}]}}),
        json!({"type":"custom-title","customTitle":"My chat"}),
    ];
    fs::write(
        dir.join(format!("{reference}.jsonl")),
        rows.map(|v| v.to_string()).join("\n"),
    )
    .unwrap();
    fs::write(root.join("shot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    fs::write(&cli, r#"#!/bin/sh
set -eu
case "$*" in *"--permission-prompt-tool stdio"*"--permission-mode default"*"--model sonnet"*"--resume cf34ab6e-bd3a-4953-bf6f-af50dce326fb"*) ;; *) exit 1 ;; esac
read -r line
key=$(printf '%s' "$line" | /usr/bin/sed -E 's/.*"request_id":"([^"]+)".*/\1/')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"current_permission_mode":"default","commands":[{"name":"audit","source":"project"}]}}}\n' "$key"
read -r line
case "$line" in *'"media_type":"image/png"'*'"type":"image"'*) ;; *) exit 2 ;; esac
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"PRIVATE"}}}'
echo '{"type":"control_request","request_id":"choice","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which?","multiSelect":true,"options":[{"label":"A"},{"label":"B"}]}]}}}'
read -r answer
case "$answer" in *'"request_id":"choice"'*'"behavior":"allow"'*'"Which?":"A, B"'*) ;; *) exit 3 ;; esac
echo '{"type":"control_request","request_id":"write","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hello"}}}'
read -r answer
case "$answer" in *'"request_id":"write"'*'"behavior":"deny"'*) ;; *) exit 4 ;; esac
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Done"}}}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Done"}]}}'
echo '{"type":"result","subtype":"success","result":"Done"}'
read -r _
"#).unwrap();
    fs::set_permissions(cli, fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.to_string_lossy().into_owned();
    daemon.start_with(&[("CLAUDE_CONFIG_DIR", &home)]);
    let mut c = daemon.connect();
    let models = c.call("provider.models", json!({"provider":"claude","cwd":home}));
    assert_eq!(models["models"][0]["id"], "sonnet");
    assert!(!models.to_string().contains("PRIVATE"));
    assert!(
        !models["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "haiku")
    );
    let rows = c.call(
        "provider.threads",
        json!({"provider":"claude","folders":[home]}),
    );
    let row = &rows["items"][0];
    assert_eq!(row["title"], "My chat");
    let s = c.call(
        "session.open_thread",
        json!({"handle":row["handle"],"op_id":"open","permission_mode":"on-request"}),
    )["id"]
        .clone();
    let mut snapshot = c.snapshot(&s);
    if snapshot["info"]["status"] == "working" {
        snapshot = c.event("session.snapshot");
    }
    assert_eq!(snapshot["items"][1]["text"], "Previous answer");
    assert_eq!(snapshot["items"].as_array().unwrap().len(), 2);
    let turn = c.call("message.send", json!({"mode":"start","session":s,"op_id":"run","text":"Inspect","attachments":[daemon.home.join("shot.png")]}));
    let pending = |c: &mut Client| loop {
        let item = c.event("item.upsert")["item"].clone();
        assert_ne!(item["kind"], "error", "{item}");
        if item["state"] == "pending" {
            break item;
        }
    };
    let q = pending(&mut c);
    assert_eq!(q["kind"], "question");
    c.call("question.answer",json!({"op_id":"reply","session":s,"action_id":q["id"],"turn_id":turn["turn_id"],"answers":{"q0":{"answers":["A","B"]}}}));
    let a = pending(&mut c);
    assert_eq!(a["meta"]["detail"]["input"]["command"], "echo hello");
    c.call("approval.answer",json!({"op_id":"decline","session":s,"action_id":a["id"],"turn_id":turn["turn_id"],"decision":"decline"}));
    assert_eq!(c.event("item.append_text")["delta"], "Done");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let snapshot = c.snapshot(&s);
    assert!(!snapshot.to_string().contains("PRIVATE"));
    assert_eq!(
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["text"] == "Done")
            .count(),
        1
    );
    daemon.stop();
}

#[test]
fn replay_approval_interrupt_and_recovery() {
    let mut daemon = Daemon::new();
    daemon.start();
    let mut unauth = BufReader::new(UnixStream::connect(daemon.home.join("core.sock")).unwrap());
    writeln!(
        unauth.get_mut(),
        r#"{{"id":1,"method":"core.stop","params":{{}}}}"#
    )
    .unwrap();
    let mut line = String::new();
    unauth.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["error"]["code"],
        "unauthorized"
    );

    let mut a = daemon.connect();
    let mut b = daemon.connect();
    b.call("session.list", json!({"watch":true}));
    let s = a.call(
        "session.create",
        json!({"op_id":"new","provider":"fake","cwd":daemon.home}),
    )["id"]
        .clone();
    assert_eq!(b.event("session.changed")["summary"]["id"], s);
    let base = a.snapshot(&s)["seq"].as_u64().unwrap();
    let raw = "中文\n\n```rust\nfn main(){}\n```";
    let result = a.send(&s, "send", raw);
    assert_eq!(a.send(&s, "send", raw), result);
    let mut seq = base;
    let mut text = String::new();
    loop {
        let msg = a.queued.pop_front().unwrap_or_else(|| a.read());
        seq += 1;
        assert_eq!(msg["data"]["seq"], seq);
        if msg["event"] == "item.append_text" {
            text.push_str(msg["data"]["delta"].as_str().unwrap());
        }
        if msg["event"] == "turn.done" {
            break;
        }
    }
    assert_eq!(text, format!("**fake**\n\n{raw}"));
    let info = b.call("session.subscribe", json!({"session":s,"from_seq":base}));
    assert_eq!(info["mode"], "delta");
    assert_eq!(b.event("turn.done")["seq"], seq);
    drop(a);
    let turn = b.send(&s, "blocking", "/approve");
    while b.event("session.changed")["summary"]["status"] != "blocked" {}
    let mut a = daemon.connect();
    let enqueue = |op: &str, text: &str| json!({"op_id":op,"mode":"queue","text":text,"session":s,"turn_id":turn["turn_id"]});
    let q = b.call("message.send", enqueue("later", "下一步"));
    assert_eq!(q, b.call("message.send", enqueue("later", "下一步")));
    let withdraw = b.call("message.send", enqueue("withdraw", "撤回"));
    b.call(
        "queue.cancel",
        json!({"session":s,"op_id":"cancel","item_id":withdraw["item_id"]}),
    );
    let snapshot = a.snapshot(&s);
    assert_eq!(snapshot["queue"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["queue"][0]["id"], q["item_id"]);
    assert!(
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["id"] != withdraw["item_id"])
    );
    let action = &snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "approval")
        .unwrap()["meta"]["action_id"];
    let mut answer = json!({"session":s,"op_id":"first","turn_id":turn["turn_id"],"action_id":action,"decision":"decline"});
    a.call("approval.answer", answer.clone());
    answer["op_id"] = json!("second");
    assert_eq!(b.request("approval.answer", answer)["ok"], false);
    a.event("turn.done");
    let started = a.event("item.upsert");
    assert_eq!(started["item"]["id"], q["item_id"]);
    assert_eq!(a.event("turn.done")["outcome"], "completed");
    assert_eq!(
        a.request("message.send", enqueue("late", "不应执行"))["error"]["code"],
        "stale_turn"
    );
    let turn = a.send(&s, "wait", "/wait");
    a.call("message.send",json!({"session":s,"mode":"queue","op_id":"on-stop","turn_id":turn["turn_id"],"text":"取消时保留"}));
    b.call(
        "run.interrupt",
        json!({"session":s,"turn_id":turn["turn_id"],"op_id":"stop"}),
    );
    assert_eq!(a.event("turn.done")["outcome"], "interrupted");
    let cancelled = a.snapshot(&s);
    assert!(cancelled.get("queue").is_none());
    assert!(
        cancelled["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["text"] == "取消时保留" && i["state"] == "cancelled")
    );
    daemon.stop();
    let path = daemon
        .home
        .join("sessions")
        .join(format!("{}.jsonl", s.as_str().unwrap()));
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"partial\":")
        .unwrap();
    daemon.start();
    let mut c = daemon.connect();
    assert_eq!(
        c.call("operation.get", json!({"op_id":"send"}))["result"],
        result
    );
    let recovered = c.snapshot(&s);
    assert_eq!(recovered["info"]["status"], "failed");
    assert_eq!(recovered["items"][1]["text"], text);
    daemon.stop();
}

#[test]
fn codex_stdio_converts_requests_and_final_text() {
    let mut daemon = Daemon::new();
    let exe = daemon.home.join("codex");
    let cfg = daemon.home.join("config.toml");
    let base = r#"
model = "test-model"
model_provider = "local"
[model_providers.local]
name = "Local"
experimental_bearer_token = "private-fixture"
"#;
    fs::write(&cfg, base).unwrap();
    let profile = daemon.home.join("review.config.toml");
    fs::write(
        &profile,
        r#"
model_provider = "alternate"
model_catalog_json = "catalog.json"
[model_providers.alternate]
name = "Review"
"#,
    )
    .unwrap();
    fs::write(
        daemon.home.join("catalog.json"),
        r#"{"models":[{"slug":"test-model","supported_reasoning_levels":[{"effort":"high"},{"effort":"persistent"}],"service_tiers":[{"id":"priority"}]},{"slug":"hidden","visibility":"hide"}]}"#,
    )
    .unwrap();
    fs::write(&exe,r##"#!/bin/sh
set -eu
echo launched > "$CODEX_HOME/started"
[ "$1" = "--profile" ] && [ "$2" = "review" ] && [ "$3" = "app-server" ] || exit 1
expect() {
  IFS= read -r line
  case "$line" in *"$1"*) ;; *) exit 1 ;; esac
}
expect '"initialize"'
echo '{"id":1,"result":{}}'
expect '"initialized"'
expect '"thread/start"'
case "$line" in *'"modelProvider":"alternate"'*) ;; *) exit 1 ;; esac
case "$line" in *'use rust'*) exit 1 ;; *'"developerInstructions"'*'Review only'*) ;; *) exit 1 ;; esac
case "$line" in *'"model":"test-model"'*) ;; *) exit 1 ;; esac
echo '{"id":2,"result":{"thread":{"id":"thread"},"approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":{"type":"readOnly"}}}'
expect '"turn/start"'
case "$line" in *'"summary":"auto"'*) ;; *) exit 1 ;; esac
case "$line" in *'"approvalPolicy":"on-request"'*'"approvalsReviewer":"user"'*) ;; *) exit 1 ;; esac
case "$line" in *'"effort":"high"'*'"sandboxPolicy":{"type":"workspaceWrite"}'*'"serviceTier":"priority"'*) ;; *) exit 1 ;; esac
case "$line" in *'Review only'*|*'use rust'*) exit 1 ;; esac
case "$line" in *'"type":"localImage"'*'Attached file:'*'hello'*) ;; *) exit 1 ;; esac
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
for response in '"error":{"message":"busy"}' '"result":{"turnId":"t"}'; do
    expect '"turn/steer"'
    case "$line" in *'"expectedTurnId":"t"'*'"type":"localImage"'*'"queued guidance"'*) ;; *) exit 1 ;; esac
    steer=${line#*'"id":"'}; steer=${steer%%'"'*}
    printf '{"id":"%s",%s}\n' "$steer" "$response"
done
expect '"turn/steer"'
case "$line" in *'"expectedTurnId":"t"'*'"focus on tests"'*) ;; *) exit 1 ;; esac
steer=${line#*'"id":"'}; steer=${steer%%'"'*}
printf '{"id":"%s","result":{"turnId":"t"}}\n' "$steer"
echo '{"id":"rpc1","method":"item/commandExecution/requestApproval","params":{"threadId":"thread","turnId":"t","itemId":"c","command":"echo test"}}'
expect '"id":"rpc1","result":{"decision":"decline"}'
echo '{"id":99,"method":"item/tool/requestUserInput","params":{"threadId":"thread","turnId":"t","itemId":"q","isBlocking":false,"questions":[{"id":"q1","question":"Which?","options":[{"label":"one","description":"first"}]},{"id":"q2","question":"Code?","isSecret":true}]}}'
expect '"id":99,"result":{"answers":{"q1":{"answers":["one"]},"q2":{"answers":["private-input"]}}}'
echo '{"method":"turn/plan/updated","params":{"threadId":"thread","turnId":"t","plan":[{"step":"Build","status":"inProgress"}]}}'
echo '{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"thread","turnId":"t","itemId":"r","delta":"Public"}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"t","item":{"id":"r","type":"reasoning","summary":["Public summary"],"content":["do-not-store"]}}}'
echo '{"method":"item/started","params":{"threadId":"thread","turnId":"t","item":{"id":"cmd","type":"commandExecution","command":"echo hello"}}}'
echo '{"method":"item/commandExecution/outputDelta","params":{"threadId":"thread","turnId":"t","itemId":"cmd","delta":"hel"}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"t","item":{"id":"cmd","type":"commandExecution","command":"echo hello","aggregatedOutput":"hello","exitCode":0}}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"t","item":{"id":"edit","type":"fileChange","changes":[{"path":"a.rs","diff":"+ok"}]}}}'
echo '{"method":"turn/diff/updated","params":{"threadId":"thread","turnId":"t","diff":"obsolete patch"}}'
printf '%s\n' '{"method":"turn/diff/updated","params":{"threadId":"thread","turnId":"t","diff":"diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n+ok"}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"t","item":{"id":"mcp","type":"mcpToolCall","server":"docs","tool":"lookup","arguments":{"q":"help"},"result":{"content":[{"type":"text","text":"answered"},{"type":"image","data":"YWJj"}]}}}}'
echo '{"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"t","itemId":"m","delta":"# He"}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"t","item":{"type":"agentMessage","id":"m","text":"# Hello"}}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"t","item":{"type":"agentMessage","id":"ask","text":"","phase":"commentary","delivery":"async","questions":[{"title":"Ship?","options":["Yes","No"]},{"title":"Why?"}]}}}'
echo '{"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"t","status":"completed"}}}'
expect '"review/start"'
case "$line" in *'"type":"uncommittedChanges"'*) ;; *) exit 1 ;; esac
echo '{"id":4,"result":{"turn":{"id":"r"}}}'
echo '{"method":"item/completed","params":{"threadId":"thread","turnId":"r","item":{"type":"exitedReviewMode","id":"review","review":"No findings"}}}'
echo '{"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"r","status":"completed"}}}'
expect '"thread/compact/start"'
echo '{"id":5,"result":{}}'
echo '{"method":"turn/started","params":{"threadId":"thread","turn":{"id":"compact"}}}'
echo '{"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"compact","status":"completed"}}}'
expect '"turn/start"'
case "$line" in *'"effort":"persistent"'*) ;; *) exit 1 ;; esac
echo '{"id":6,"result":{"turn":{"id":"t2"}}}'
expect '"turn/interrupt"'
echo '{"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"t2","status":"interrupted"}}}'
read -r line
"##).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start();
    let mut c = daemon.connect();
    let models = c.call("provider.models", json!({"provider":"codex"}));
    let list = models["models"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["source"]["model_provider"], "local");
    assert_eq!(list[0]["current"], true);
    assert_eq!(list[1]["id"], "test-model");
    assert_eq!(list[1]["source"]["profile"], "review");
    assert_eq!(
        list[1]["controls"]["effort_levels"],
        json!(["high", "persistent"])
    );
    assert!(!models.to_string().contains("private-fixture"));
    assert!(!daemon.home.join("started").exists());
    assert_eq!(fs::read_to_string(&cfg).unwrap(), base);
    assert_eq!(c.request("session.create",json!({"op_id":"unknown","provider":"codex","cwd":daemon.home,"model":"hidden","model_source":list[1]["source"]}))["error"]["code"], "model_not_configured");
    assert_eq!(c.request("bot.save",json!({"bot":{"name":"Invalid","provider":"codex","model":"test-model","model_source":{"model_provider":"alternate"}}}))["ok"],false);
    let disabled = daemon.home.join("review.disabled");
    fs::rename(&profile, &disabled).unwrap();
    assert_eq!(c.request("session.create",json!({"op_id":"stale","provider":"codex","cwd":daemon.home,"model":"test-model","model_source":list[1]["source"]}))["error"]["code"],"model_not_configured");
    assert!(!daemon.home.join("started").exists());
    fs::rename(&disabled, &profile).unwrap();
    let bot = c.call(
        "bot.save",
        json!({"bot":{"name":"Reviewer","provider":"codex","model":list[1]["id"],"model_source":list[1]["source"],"instructions":"Review only","memory":"use rust","folder":daemon.home}}),
    )["bots"][0].clone();
    let s = c.call(
        "session.create",
        json!({"op_id":"codex","provider":"codex","cwd":daemon.home,"bot":{"id":bot["id"],"revision":bot["revision"],"home":true}}),
    )["id"]
        .clone();
    let info = c.snapshot(&s)["info"].clone();
    assert_eq!(info["model_source"], list[1]["source"]);
    assert_eq!(info["model"], "test-model");
    assert_eq!(info["capabilities"]["instructions"], true);
    assert!(info.get("instructions").is_none());
    let picture = daemon.home.join("示例.png");
    fs::write(&picture, b"fixture").unwrap();
    let options = json!({"model":"test-model","source":list[1]["source"],"settings":{"effort":"high","service_tier":"fast","permission_mode":"workspace-write"}});
    let mut invalid = options.clone();
    invalid["settings"]["effort"] = json!("unknown");
    assert_eq!(c.request("message.send", json!({"session":s,"mode":"start","op_id":"invalid-setting","text":"hello","turn":invalid}))["ok"],false);
    let turn = c.call("message.send",json!({"session":s,"mode":"start","op_id":"first","turn":options,"text":"hello","attachments":[picture,cfg]}));
    let queued = c.call("message.send", json!({"session":s,"mode":"queue","turn_id":turn["turn_id"],"op_id":"later","text":"queued guidance","attachments":[picture]}));
    let guide = |op: &str| json!({"session":s,"turn_id":turn["turn_id"],"op_id":op,"item_id":queued["item_id"]});
    c.call("queue.steer", guide("declined"));
    assert!(c.event("queue.steering")["attempt"].is_string());
    assert!(c.event("queue.steering")["attempt"].is_null());
    assert_eq!(c.snapshot(&s)["queue"][0]["id"], queued["item_id"]);
    let retry = c.call("queue.steer", guide("retry"));
    assert_eq!(retry, c.call("queue.steer", guide("retry")));
    assert_eq!(c.event("queue.removed")["item_id"], queued["item_id"]);
    assert_eq!(
        c.request("queue.steer", guide("late"))["error"]["code"],
        "not_queued"
    );
    let steer = json!({"session":s,"mode":"steer","turn_id":turn["turn_id"],"op_id":"guide","text":"focus on tests"});
    let accepted = c.call("message.send", steer.clone());
    assert_eq!(accepted, c.call("message.send", steer));
    for (kind, method, field, answer) in [
        ("approval", "approval.answer", "decision", json!("decline")),
        (
            "question",
            "question.answer",
            "answers",
            json!({"q1":{"answers":["one"]},"q2":{"answers":["private-input"]}}),
        ),
    ] {
        let item = loop {
            let item = c.event("item.upsert")["item"].clone();
            assert_ne!(item["kind"], "error", "{item}");
            if item["kind"] == kind {
                break item;
            }
        };
        if kind == "question" {
            assert_eq!(item["meta"]["blocking"], false);
            assert_eq!(c.snapshot(&s)["info"]["status"], "working");
        }
        c.call(
            method,
            json!({"op_id":kind,"session":s,"turn_id":turn["turn_id"],
            "action_id":item["meta"]["action_id"],(field):answer}),
        );
    }
    assert_eq!(c.event("item.append_text")["delta"], "Public");
    assert_eq!(c.event("item.append_text")["delta"], "hel");
    assert_eq!(c.event("item.append_text")["delta"], "# He");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let snapshot = c.snapshot(&s);
    let items = snapshot["items"].as_array().unwrap();
    let get = |kind: &str| items.iter().find(|i| i["kind"] == kind).unwrap();
    assert_eq!(
        get("question")["meta"]["answers"],
        json!({"q1":{"answers":["one"]}})
    );
    assert!(!snapshot.to_string().contains("private-input"));
    assert_eq!(get("user")["blocks"][0]["type"], "image");
    assert_eq!(get("user")["blocks"][1]["type"], "file");
    assert!(snapshot.get("queue").is_none());
    let promoted = items.iter().find(|i| i["id"] == queued["item_id"]).unwrap();
    assert_eq!(promoted["turn_id"], turn["turn_id"]);
    assert_eq!(promoted["blocks"][0]["type"], "image");
    assert_eq!(promoted["state"], "done");
    let guided = items
        .iter()
        .find(|i| i["id"] == accepted["item_id"])
        .unwrap();
    assert_eq!(guided["turn_id"], turn["turn_id"]);
    assert_eq!(guided["state"], "done");
    assert_eq!(guided["kind"], "user");
    assert_eq!(guided["text"], "focus on tests");
    assert_eq!(get("progress")["text"], "Public summary");
    assert!(!snapshot.to_string().contains("do-not-store"));
    assert_eq!(get("plan")["state"], "done");
    assert_eq!(get("plan")["meta"]["plan"][0]["status"], "inProgress");
    assert_eq!(get("diff")["meta"]["changes"][0]["path"], "a.rs");
    assert!(!snapshot.to_string().contains("obsolete patch"));
    assert!(
        items
            .iter()
            .any(|i| i["meta"]["aggregate"] == true && i["text"].as_str().unwrap().contains("+ok"))
    );
    assert!(items.iter().any(|i| i["meta"]["call_id"] == "t/mcp"
        && i["text"] == "answered"
        && i["blocks"][0]["type"] == "image"));
    assert_eq!(get("tool_result")["text"], "hello");
    assert_eq!(
        get("tool_result")["meta"]["call_id"],
        get("tool_call")["id"]
    );
    assert!(get("diff")["text"].as_str().unwrap().contains("+ok"));
    let assistants = snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(assistants.len(), 2);
    assert_eq!(assistants[0]["text"], "# Hello");
    let ask = &assistants[1]["meta"];
    assert_eq!(ask["delivery"], "async");
    assert_eq!(ask["questions"][0]["options"][1]["label"], "No");
    assert_eq!(ask["questions"][1]["question"], "Why?");
    c.send(&s, "review", "/review ");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    assert!(
        c.snapshot(&s)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "assistant" && i["text"] == "No findings")
    );
    c.send(&s, "compact", "/compact");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let mut persistent = options;
    persistent["settings"]["effort"] = json!("persistent");
    let turn = c.call(
        "message.send",
        json!({"session":s,"mode":"start","op_id":"second","text":"stop","turn":persistent}),
    );
    c.call(
        "run.interrupt",
        json!({"session":s,"turn_id":turn["turn_id"],"op_id":"interrupt"}),
    );
    assert_eq!(c.event("turn.done")["outcome"], "interrupted");
    c.call("session.close", json!({"op_id":"close","session":s}));
    daemon.stop();
}

#[test]
fn history_and_snapshot_after_replay_window_expires() {
    let mut daemon = Daemon::new();
    daemon.start();
    let mut c = daemon.connect();
    let s = c.call(
        "session.create",
        json!({"op_id":"create","provider":"fake","cwd":daemon.home}),
    )["id"]
        .clone();
    c.snapshot(&s);
    for n in 0..20 {
        c.send(&s, &format!("send-{n}"), &format!("message {n}"));
        c.event("turn.done");
    }
    let mut later = daemon.connect();
    let subscribed = later.call("session.subscribe", json!({"session":s,"from_seq":1}));
    assert_eq!(subscribed["mode"], "snapshot");
    let snapshot = later.event("session.snapshot");
    assert_eq!(snapshot["seq"], subscribed["through_seq"]);
    let mut before = snapshot["before"].clone();
    let mut items = snapshot["items"].as_array().unwrap().clone();
    while !before.is_null() {
        let page = later.call(
            "session.history",
            json!({"session":s,"before":before,"limit":3}),
        );
        assert!(page["items"].as_array().unwrap().len() <= 3);
        assert_ne!(before, page["before"]);
        before = page["before"].clone();
        items.splice(0..0, page["items"].as_array().unwrap().clone());
    }
    assert_eq!(items.len(), 40);
    for (n, pair) in items.chunks_exact(2).enumerate() {
        assert_eq!(pair[0]["text"], format!("message {n}"));
        assert_eq!(pair[1]["text"], format!("**fake**\n\nmessage {n}"));
        assert_eq!(pair[1]["state"], "done");
    }
    daemon.stop();
}

#[test]
fn bot_schedule_survives_restart_without_a_desktop() {
    let mut daemon = Daemon::new();
    daemon.start();
    let mut client = daemon.connect();
    let bot = client.call(
        "bot.save",
        json!({"bot":{
            "provider":"fake", "folder":daemon.home, "name":"Report",
            "task":"scheduled report", "every_minutes":60
        }}),
    )["bots"][0]
        .clone();
    assert!(bot["next_run"].is_u64());
    let stopped = client.call("bot.enable", json!({"enabled":false}));
    assert!(stopped["bots"][0]["next_run"].is_null());
    daemon.stop();
    daemon.start();
    let mut client = daemon.connect();
    assert_eq!(client.call("bot.list", json!({}))["enabled"], false);
    client.call("bot.enable", json!({"enabled":true}));
    daemon.stop();

    // Simulate a due occurrence without waiting for the hourly interval.
    let path = daemon.home.join("bots.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["bots"][0]["next_run"] = json!(1);
    fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    daemon.start();
    let mut client = daemon.connect();
    for _ in 0..100 {
        let sessions = client.call("session.list", json!({}))["sessions"].clone();
        if sessions[0]["status"] == "idle" && sessions[0]["last_completed_seq"].is_u64() {
            assert_eq!(sessions.as_array().unwrap().len(), 1);
            assert_eq!(sessions[0]["bot_id"], bot["id"]);
            assert_eq!(sessions[0]["bot_home"], false);
            assert_eq!(sessions[0]["title"], "scheduled report");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("scheduled job never completed");
}

#[test]
fn pi_discovery_and_explicit_model_roundtrip() {
    let mut daemon = Daemon::new();
    daemon.start();
    let mut c = daemon.connect();
    let exe = daemon.home.join("pi");
    let providers = |c: &mut Client| {
        c.call("provider.list", json!({}))["providers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["id"] == "pi")
            .count()
    };
    assert_eq!(providers(&mut c), 0);
    fs::write(&exe,r#"#!/bin/sh
model=demo-model
case " $* " in
  *" --tools read,grep,find,ls "*) ;;
  *" --tools read,grep,find,ls,edit,write,bash --extension "*)
    model=demo-2
    echo '{"type":"extension_ui_request","method":"notify","message":"helmr:approval-ready"}' ;;
  *) exit 1 ;;
esac
: >> "$HELMR_HOME/pi.jsonl"
while IFS= read -r line; do
case "$line" in
  *set_model*) id=${line#*'"id":"'}; id=${id%%'"'*}; printf '{"id":"%s","type":"response","success":true,"data":{"provider":"demo","id":"demo-2"}}\n' "$id" ;;
  *get_state*) printf '{"id":"init","type":"response","command":"get_state","success":true,"data":{"sessionFile":"%s/pi.jsonl","thinkingLevel":"high","model":{"provider":"demo","id":"%s"}}}\n' "$HELMR_HOME" "$model" ;;
  *extension_ui_response*)
    case "$line" in
      *'"confirmed":false'*'"id":"ask"'*)
        echo '{"type":"extension_ui_request","id":"pick","method":"select","title":"Pick","options":["A","B"]}'
        echo '{"type":"extension_ui_request","id":"short","method":"input","title":"Optional","timeout":10}' ;;
      *'"id":"pick"'*'"value":"B"'*) echo '{"type":"extension_ui_request","id":"type","method":"input","title":"Name?","placeholder":"Type here"}' ;;
      *'"id":"type"'*'"value":"Ali"'*) echo '{"type":"extension_ui_request","id":"edit","method":"editor","title":"Edit","prefill":"First"}' ;;
      *'"id":"edit"'*'"value":"First\nSecond"'*) echo '{"type":"agent_settled","aborted":false}' ;;
      *) exit 1 ;;
    esac ;;
  *request-write*) echo '{"type":"extension_ui_request","id":"ask","method":"confirm","title":"Pi · write","message":"README.md"}' ;;
  *prompt*hello*|*hello*prompt*)
    echo '{"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
    continue ;;
  *steer*|*prompt*)
    case "$line" in
      *steer*) id=${line#*'"id":"'}; id=${id%%'"'*}; printf '{"id":"%s","type":"response","command":"steer","success":true,"data":{"disposition":"queued"}}\n' "$id" ;;
      *) echo '{"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}' ;;
    esac
    echo '{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"HIDDEN"}}'
    echo '{"type":"tool_execution_start","toolCallId":"r","toolName":"read","args":{"path":"README.md"}}'
    echo '{"type":"tool_execution_end","toolCallId":"r","toolName":"read","result":{"content":[{"type":"text","text":"OK"}]}}'
    echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Pi "}}'
    echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"HIDDEN"},{"type":"text","text":"Pi **OK**"}],"stopReason":"stop"}}'
    echo '{"type":"agent_end","willRetry":false}'
    echo '{"type":"agent_settled","aborted":false}' ;;
esac
done
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(providers(&mut c), 1);
    let settings = daemon.home.join("settings.json");
    let initial = r#"{"defaultProvider":"demo","defaultModel":"stale"}"#;
    fs::write(&settings, initial).unwrap();
    fs::write(daemon.home.join("models.json"),r#"{"providers":{"demo":{"apiKey":"sensitive","models":[{"id":"demo-model","reasoning":true,"thinkingLevelMap":{"off":null,"max":"max"}},{"id":"demo-2"}]}}}"#).unwrap();
    let options = c.call("provider.models", json!({"provider":"pi"}));
    assert!(!options.to_string().contains("sensitive"));
    assert_eq!(options["models"].as_array().unwrap().len(), 2);
    assert_eq!(
        options["models"][0]["controls"]["effort_levels"],
        json!(["minimal", "low", "medium", "high", "max"])
    );
    assert_eq!(options["models"][0]["current"], false);
    assert_eq!(
        c.request(
            "session.create",
            json!({"op_id":"stale","provider":"pi","cwd":daemon.home})
        )["error"]["code"],
        "model_not_configured"
    );
    let s=c.call("session.create",json!({"op_id":"create","provider":"pi","cwd":daemon.home,"model":"demo-model","settings":{"effort":"high"},"model_source":options["models"][0]["source"]}))["id"].clone();
    let _ = c.snapshot(&s);
    let turn = c.send(&s, "first", "hello");
    let guided = c.call("message.send",json!({"op_id":"guide","mode":"steer","session":s,"turn_id":turn["turn_id"],"text":"check the tests"}));
    assert_eq!(c.event("item.append_text")["delta"], "Pi ");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let snapshot = c.snapshot(&s);
    assert!(!snapshot.to_string().contains("HIDDEN"));
    assert!(
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == guided["item_id"]
                && i["kind"] == "user"
                && i["state"] == "done"
                && i["turn_id"] == turn["turn_id"])
    );
    assert!(
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["meta"]["activity"] == "thinking" && i["text"] == "")
    );
    assert!(
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "Pi **OK**")
    );
    c.call("message.send",json!({"op_id":"switch","session":s,"mode":"start","text":"another","turn":{"model":"demo-2","source":options["models"][1]["source"],"settings":{}}}));
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    assert_eq!(c.snapshot(&s)["info"]["model"], "demo-2");
    c.call(
        "session.permission",
        json!({"session":s,"op_id":"guard","mode":"on-request"}),
    );
    loop {
        let status = c.event("session.status");
        if status["settings"]["permission_mode"] == "on-request" && status["status"] != "working" {
            assert_eq!(status["status"], "idle");
            break;
        }
    }
    let turn = c.send(&s, "guarded", "request-write");
    let approval = loop {
        let item = c.event("item.upsert")["item"].clone();
        assert_ne!(item["kind"], "error", "{item}");
        if item["kind"] == "approval" {
            break item;
        }
    };
    assert!(
        approval["meta"]["detail"]["reason"]
            .as_str()
            .unwrap()
            .contains("README.md")
    );
    c.call(
        "approval.answer",
        json!({"op_id":"reject","session":s,"turn_id":turn["turn_id"],
        "action_id":approval["meta"]["action_id"],"decision":"decline"}),
    );
    for (method, answer) in [
        ("select", "B"),
        ("input", "Ali"),
        ("editor", "First\nSecond"),
    ] {
        let item = c.event("item.upsert")["item"].clone();
        assert_eq!(item["kind"], "question");
        assert_eq!(item["meta"]["method"], method);
        let params = |op: &str, value: &str| {
            json!({"op_id":op,"session":s,"turn_id":turn["turn_id"],
            "action_id":item["id"],"answers":{"value":{"answers":[value]}}})
        };
        if method == "select" {
            let expiring = c.event("item.upsert")["item"].clone();
            let expired = c.event("item.patch");
            assert_eq!(expired["item_id"], expiring["id"]);
            assert_eq!(expired["patch"]["state"], "cancelled");
            let snapshot = c.snapshot(&s);
            assert_eq!(snapshot["info"]["pending_count"], 1);
            assert_eq!(snapshot["info"]["status"], "blocked");
            assert_eq!(
                c.request("question.answer", params("invalid", "Z"))["ok"],
                false
            );
        }
        c.call("question.answer", params(method, answer));
        assert_eq!(c.event("item.upsert")["item"]["state"], "done");
    }
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    assert_eq!(fs::read_to_string(settings).unwrap(), initial);
    fs::remove_file(exe).unwrap();
    assert_eq!(providers(&mut c), 0);
}

#[test]
fn grok_uses_catalog_key_and_requests_one_time_permission() {
    let mut daemon = Daemon::new();
    let config = daemon.home.join("config.toml");
    let raw = r#"
[models]
default="gateway"
default_reasoning_effort="medium"
allowed_models=["gate*"]
[model.gateway]
model="demo-model"
name="Local provider"
api_key="private-test-key"
[model.gateway-hidden]
model="hidden"
hidden=true
[model.other]
model="other"
"#;
    fs::write(&config, raw).unwrap();
    let exe = daemon.home.join("grok");
    fs::write(&exe,r#"#!/bin/sh
if [ "$*" = "inspect --json" ]; then
 echo '{"skills":[{"name":"audit","userInvocable":true},{"name":"hidden","userInvocable":false}]}'
 exit 0
fi
case "$*" in
 'agent --no-leader --model gateway --reasoning-effort high stdio'|'agent --no-leader stdio'|'agent --no-leader --model gateway stdio') ;;
 *) exit 1;;
esac
while IFS= read -r line; do
 case "$line" in
  *initialize*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{}}}}}';;
  *session/list*)
    printf '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"other","cwd":"/elsewhere"},{"sessionId":"saved","title":"Saved chat","cwd":"%s","updatedAt":"2025-05-01T00:00:00Z"}]}}\n' "$HELMR_HOME";;
  *session/load*saved*)
    case "$line" in
     *'"autoMode":true'*'"yoloMode":false'*) ;;
     *'"_meta"'*) exit 1;;
    esac
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"previous question"}}}}'
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"previous answer"}}}}'
    echo '{"jsonrpc":"2.0","id":2,"result":{"models":{"currentModelId":"gateway"}}}';;
  *session/new*)
   echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"audit"},{"name":"plan"}]}}}'
   echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","configOptions":[{"id":"reasoning_effort","currentValue":"high"}],"models":{"currentModelId":"gateway"}}}';;
  *session/prompt*pause*) ;;
  *session/prompt*unavailable*)
   echo '{"jsonrpc":"2.0","id":5,"error":{"code":-32603,"message":"Internal error","data":{"message":"  API error 404: model_not_found  ","http_status":404,"detail":"private"}}}';;
  *session/prompt*retry*)
   echo '{"jsonrpc":"2.0","id":6,"result":{"stopReason":"end_turn"}}';;
  *session/prompt*disconnect*) exit 1;;
  *session/prompt*)
   echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"ignore-this"}}}}'
   echo '{"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"title":"Edit file"},"options":[{"kind":"allow_always","optionId":"persistent"},{"kind":"allow_once","optionId":"once"},{"kind":"reject_once","optionId":"no"}]}}';;
  *session/cancel*) echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"cancelled"}}';;
  *'"optionId":"once"'*)
   echo '{"jsonrpc":"2.0","id":"question","method":"_x.ai/ask_user_question","params":{"sessionId":"s","toolCallId":"ask","questions":[{"question":"Targets?","multiSelect":true,"options":[{"label":"A"},{"label":"B"}]},{"question":"When?","options":[{"label":"Now"}]}]}}';;
  *'"id":"question"'*'"annotations":{"When?":{"notes":"Tomorrow"}}'*'"answers":{"Targets?":["A","B"],"When?":["Other"]}'*'"outcome":"accepted"'*)
   echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"edit","kind":"edit","title":"Edit file","content":[{"type":"diff","path":"笔记.md","oldText":"before","newText":"after"}]}}}'
   echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"edit","status":"completed"}}}'
   echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
   echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}';;
  *) exit 2;;
 esac
done
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start();
    let mut c = daemon.connect();
    let models = c.call("provider.models", json!({"provider":"grok"}))["models"].clone();
    assert_eq!(models.as_array().unwrap().len(), 1);
    assert!(!models.to_string().contains("private-test-key"));
    assert_eq!(models[0]["id"], "demo-model");
    assert_eq!(models[0]["source"]["model_provider"], "gateway");
    let s = c.call(
        "session.create",
        json!({"provider":"grok","cwd":daemon.home,"op_id":"new","settings":{"effort":"high"}}),
    )["id"]
        .clone();
    c.snapshot(&s);
    let turn = c.send(&s, "first", "check");
    let action = loop {
        let item = c.event("item.upsert")["item"].clone();
        assert_ne!(item["kind"], "error", "{item}");
        if item["kind"] == "approval" {
            break item["meta"]["action_id"].clone();
        }
    };
    c.call("approval.answer",json!({"op_id":"answer","session":s,"action_id":action,"turn_id":turn["turn_id"],"decision":"accept"}));
    let question = c.event("item.upsert")["item"].clone();
    assert_eq!(question["kind"], "question");
    assert_eq!(question["meta"]["questions"][0]["multiSelect"], true);
    c.call("question.answer",json!({"op_id":"choices","session":s,"action_id":question["id"],
        "turn_id":turn["turn_id"],"answers":{"Targets?":{"answers":["A","B"]},"When?":{"answers":["Tomorrow"]}}}));
    assert_eq!(c.event("item.append_text")["delta"], "done");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let snapshot = c.snapshot(&s);
    assert!(!snapshot.to_string().contains("ignore-this"));
    let diff = snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "diff")
        .unwrap();
    let file = &diff["meta"]["changes"][0];
    assert_eq!(file["path"], "笔记.md");
    let patch = &diff["text"].as_str().unwrap()
        [file["start"].as_u64().unwrap() as usize..file["end"].as_u64().unwrap() as usize];
    assert!(patch.contains("-before") && patch.contains("+after"));
    let menu = c.call(
        "workspace.complete",
        json!({"cwd":daemon.home,"source":{"kind":"agent","provider":"grok","session":s}}),
    );
    assert_eq!(
        menu["commands"],
        json!([
            {"invocation":"/plan","description":"","skill":false},
            {"invocation":"/audit","description":"","skill":true}
        ])
    );
    let turn = c.send(&s, "second", "pause");
    let denied = c.request(
        "session.permission",
        json!({"session":s,"op_id":"busy","mode":"auto"}),
    );
    assert_eq!(denied["error"]["code"], "not_idle");
    c.call(
        "run.interrupt",
        json!({"op_id":"interrupt","session":s,"turn_id":turn["turn_id"]}),
    );
    assert_eq!(c.event("turn.done")["outcome"], "interrupted");
    assert_eq!(fs::read_to_string(config).unwrap(), raw);

    c.call("session.list", json!({"watch":true}));
    c.send(&s, "third", "unavailable");
    assert_eq!(c.event("turn.done")["outcome"], "failed");
    let changed = c.event("session.changed");
    assert_eq!(changed["turn_failed"], true);
    assert_eq!(changed["summary"]["status"], "idle");
    let after = c.snapshot(&s);
    let error = after["items"].as_array().unwrap().last().unwrap();
    assert_eq!(error["kind"], "error");
    assert_eq!(error["text"], "API error 404: model_not_found");
    c.send(&s, "fourth", "retry");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    c.send(&s, "fifth", "disconnect");
    assert_eq!(c.event("turn.done")["outcome"], "failed");
    assert_eq!(c.snapshot(&s)["info"]["status"], "failed");

    let rows = c.call(
        "provider.threads",
        json!({"provider":"grok","folders":[daemon.home]}),
    );
    assert_eq!(rows["items"].as_array().unwrap().len(), 1);
    assert_eq!(rows["items"][0]["title"], "Saved chat");
    assert_eq!(c.call("core.status", json!({}))["sessions"], 1);
    let handle = &rows["items"][0]["handle"];
    let key = c.call(
        "session.open_thread",
        json!({"op_id":"pick","handle":handle,"permission_mode":"native"}),
    )["id"]
        .clone();
    let mut history = c.snapshot(&key);
    if history["info"]["status"] == "working" {
        history = c.event("session.snapshot");
    }
    assert_eq!(history["items"][0]["text"], "previous question");
    assert_eq!(history["items"][1]["text"], "previous answer");
    assert_eq!(history["info"]["settings"]["permission_mode"], "native");
    c.call(
        "session.permission",
        json!({"op_id":"switch","session":key,"mode":"auto"}),
    );
    loop {
        let status = c.event("session.status");
        if status["settings"]["permission_mode"] == "auto" && status["status"] != "working" {
            assert_eq!(status["status"], "idle");
            break;
        }
    }
    let switched = c.snapshot(&key);
    assert_eq!(switched["info"]["settings"]["permission_mode"], "auto");
    assert_eq!(switched["items"], history["items"]);
    assert_eq!(
        c.call(
            "session.open_thread",
            json!({"op_id":"again","handle":handle})
        )["id"],
        key
    );
}

#[test]
fn completions_index_respects_ignores_and_supports_fuzzy_paths() {
    let mut d = Daemon::new();
    d.start();
    let mut client = d.connect();
    let root = d.home.join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
    fs::write(root.join("src/ignored.rs"), "").unwrap();
    fs::write(root.join("src/chat.rs"), "").unwrap();
    let mut complete = |source| {
        client.call("workspace.complete", json!({"cwd":root,"source":source}))["files"]["paths"]
            .clone()
    };
    assert_eq!(
        complete(json!({"kind":"files","query":"","index":true})),
        json!(["src/", ".gitignore", "src/chat.rs"])
    );
    assert_eq!(
        complete(json!({"kind":"files","query":"sCht","index":true})),
        json!(["src/chat.rs"])
    );
    assert_eq!(
        complete(json!({"kind":"files","query":"src"})),
        json!(["src/chat.rs"])
    );
}

#[test]
fn workspace_is_versioned_shared_and_durable() {
    let mut d = Daemon::new();
    d.start();
    let mut editor = d.connect();
    let mut other = d.connect();
    let initial = other.call("workspace.get", json!({"watch":true}));
    assert_eq!(initial["revision"], 0);
    let root = d.home.to_str().unwrap();
    let tree = d.home.join("feature");
    let doc = json!({"spaces":["team","personal"],"projects":[{"folder":root,"group":"team","color":5}],
        "worktrees":{tree.to_str().unwrap():{"space":root,"branch":"feature"}}});
    let write = json!({"revision":0,"workspace":doc,"hosts":["build-host"]});
    let saved = editor.call("workspace.save", write.clone());
    assert_eq!(other.event("workspace.changed"), saved);
    assert_eq!(saved["revision"], 1);
    assert_eq!(
        other.request("workspace.save", write.clone())["error"]["code"],
        "conflict"
    );
    let mut invalid = write;
    invalid["revision"] = json!(1);
    invalid["workspace"]["projects"][0]["group"] = json!("absent");
    assert_eq!(
        other.request("workspace.save", invalid)["error"]["code"],
        "invalid_params"
    );
    assert_eq!(
        other.call("machine.list", json!({}))["hosts"],
        json!(["build-host"])
    );
    d.stop();
    d.start();
    assert_eq!(d.connect().call("workspace.get", json!({})), saved);
    let output = Command::new(env!("CARGO_BIN_EXE_helmr-core"))
        .env("HELMR_HOME", &d.home)
        .arg("status")
        .output()
        .unwrap();
    assert!(output.status.success());
    d.stop();
}

#[test]
fn busy_codex_thread_can_be_forked_or_retried_manually() {
    let mut daemon = Daemon::new();
    let exe = daemon.home.join("codex");
    fs::write(daemon.home.join("config.toml"), "model = \"test-model\"\n").unwrap();
    fs::write(&exe, r#"#!/bin/sh
set -eu
read -r _
echo '{"id":1,"result":{}}'
read -r _
read -r request
case "$request" in
    *thread/list*) printf '{"id":2,"result":{"data":[{"id":"original","cwd":"%s"}]}}\n' "$HELMR_HOME"; exit ;;
    *thread/resume*'"threadId":"original"'*)
        if [ ! -f "$HELMR_HOME/released" ]; then
            echo '{"id":2,"error":{"code":-32600,"message":"thread original already has an active writer"}}'
            read -r request
            case "$request" in *thread/turns/list*'"threadId":"original"'*) ;; *) exit 1 ;; esac
            echo '{"id":3,"result":{"data":[{"items":[{"type":"agentMessage","text":"previous reply"}]}]}}'
            exit
        fi
        echo '{"id":2,"result":{"thread":{"id":"original"},"approvalPolicy":"on-request","sandbox":{"type":"readOnly"}}}' ;;
    *thread/fork*'"threadId":"original"'*)
        echo '{"id":2,"result":{"thread":{"id":"branch"},"approvalPolicy":"on-request","sandbox":{"type":"readOnly"}}}'
        read -r request
        case "$request" in *thread/turns/list*'"threadId":"branch"'*) ;; *) exit 1 ;; esac
        echo '{"id":3,"result":{"data":[{"items":[{"type":"agentMessage","text":"previous reply"}]}]}}'
        read -r _
        exit ;;
    *) exit 1 ;;
esac
read -r request
case "$request" in *turn/start*) ;; *) exit 1 ;; esac
echo '{"id":3,"result":{"turn":{"id":"next"}}}'
echo '{"method":"turn/completed","params":{"threadId":"original","turn":{"id":"next","status":"completed"}}}'
read -r _
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start();
    let mut c = daemon.connect();
    let list = c.call(
        "provider.threads",
        json!({"provider":"codex","folders":[daemon.home]}),
    );
    let info = c.call(
        "session.open_thread",
        json!({
            "op_id":"open","handle":list["items"][0]["handle"],"permission_mode":"read-only"
        }),
    );
    let session = &info["id"];
    let mut snap = c.snapshot(session);
    if snap["info"]["open_elsewhere"] != true {
        snap = c.event("session.snapshot");
    }
    assert_eq!(snap["info"]["open_elsewhere"], true);
    assert_eq!(snap["info"]["status"], "failed");
    assert_eq!(snap["items"][0]["text"], "previous reply");
    let denied = c.request(
        "message.send",
        json!({
            "session":session,"mode":"start","op_id":"busy","text":"do not send"
        }),
    );
    assert_eq!(denied["error"]["code"], "open_elsewhere");
    let fork = c.call("session.fork", json!({"op_id":"fork","source":session}));
    assert_ne!(fork["id"], *session);
    let mut branch = c.snapshot(&fork["id"]);
    if branch["info"]["status"] == "working" {
        branch = c.event("session.snapshot");
    }
    assert_eq!(branch["info"]["status"], "idle");
    assert_eq!(branch["items"][0]["text"], "previous reply");
    assert_ne!(branch["info"]["open_elsewhere"], true);

    fs::write(daemon.home.join("released"), "").unwrap();
    let mut c = daemon.connect();
    assert_eq!(c.snapshot(session)["info"]["open_elsewhere"], true);
    c.call("session.resume", json!({"op_id":"retry","session":session}));
    while c.event("session.status")["status"] != "idle" {}
    let ready = c.snapshot(session);
    assert_ne!(ready["info"]["open_elsewhere"], true);
    assert_eq!(ready["items"].as_array().unwrap().len(), 1);
    c.send(session, "next", "hello");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    daemon.stop();
}

#[test]
fn codex_failed_turn_reports_only_the_final_error() {
    let mut daemon = Daemon::new();
    let exe = daemon.home.join("codex");
    fs::write(daemon.home.join("config.toml"), "model = \"test-model\"\n").unwrap();
    fs::write(&exe,r#"#!/bin/sh
set -eu
read -r _
echo '{"id":1,"result":{}}'
read -r _
read -r _
echo '{"id":2,"result":{"thread":{"id":"test"},"approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":{"type":"readOnly"}}}'
read -r line
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"error","params":{"threadId":"test","turnId":"other","willRetry":false,"error":{"message":"unrelated"}}}'
echo '{"method":"error","params":{"threadId":"test","turnId":"t","willRetry":true,"error":{"message":"retrying"}}}'
error=null
case "$line" in
    *missing*) ;;
    *) echo '{"method":"error","params":{"threadId":"test","turnId":"t","willRetry":false,"error":{"message":"Quota exceeded"}}}' ;;
esac
case "$line" in
    *completion*) error='{"message":"  Model not found  ","additionalDetails":"private-detail"}' ;;
esac
printf '{"method":"turn/completed","params":{"threadId":"test","turn":{"id":"t","status":"failed","error":%s}}}\n' "$error"
read -r _
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start();
    for (case, reason) in [
        ("completion", "Model not found"),
        ("notification", "Quota exceeded"),
        ("missing", "Codex turn failed"),
    ] {
        let mut c = daemon.connect();
        let session = c.call(
            "session.create",
            json!({"op_id":case,"provider":"codex","cwd":daemon.home}),
        )["id"]
            .clone();
        c.snapshot(&session);
        c.send(&session, &format!("send-{case}"), case);
        assert_eq!(c.event("turn.done")["outcome"], "failed");
        let snapshot = c.snapshot(&session);
        let errors: Vec<_> = snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["kind"] == "error")
            .map(|item| item["text"].as_str().unwrap())
            .collect();
        assert_eq!(errors, [reason]);
    }
    daemon.stop();
}

#[test]
fn hosted_codex_survives_engine_loss_then_sleeps_and_resumes() {
    let mut daemon = Daemon::new();
    let exe = daemon.home.join("codex");
    fs::write(daemon.home.join("config.toml"), "model = \"test-model\"\n").unwrap();
    fs::write(&exe,r#"#!/bin/sh
set -eu
read -r _
echo '{"id":1,"result":{}}'
read -r _
read -r line
case "$line" in
    *thread/start*) [ ! -f launched ]; touch_marker=yes; echo started > launched ;;
    *thread/resume*) [ -f launched ] ;;
    *) exit 1 ;;
esac
if [ -n "${touch_marker:-}" ]; then
    echo '{"id":2,"result":{"thread":{"id":"test"},"approvalPolicy":"on-request","approvalsReviewer":"auto_review","sandbox":{"type":"workspaceWrite"}}}'
else
    # An already loaded thread reports the previous permissions on resume.
    echo '{"id":2,"result":{"thread":{"id":"test"},"approvalPolicy":"never","approvalsReviewer":"user","sandbox":{"type":"dangerFullAccess"}}}'
    read -r line
    case "$line" in *'"thread/settings/update"'*'"approvalPolicy":"on-request"'*'"approvalsReviewer":"auto_review"'*'"sandboxPolicy":{"type":"workspaceWrite"}'*'"threadId":"test"'*) ;; *) exit 1 ;; esac
    echo '{"id":5,"result":{}}'
    read -r line
    case "$line" in *'"thread/resume"'*'"threadId":"test"'*) ;; *) exit 1 ;; esac
    echo '{"id":6,"result":{"thread":{"id":"test"},"approvalPolicy":"on-request","approvalsReviewer":"auto_review","sandbox":{"type":"workspaceWrite"}}}'
fi
read -r _
echo '{"id":3,"result":{"turn":{"id":"turn"}}}'
if [ -n "${touch_marker:-}" ]; then
    echo '{"method":"item/commandExecution/requestApproval","id":"ask","params":{"threadId":"test","turnId":"turn","itemId":"cmd","command":"echo hello"}}'
    read -r answer
    case "$answer" in *decline*) ;; *) exit 1 ;; esac
fi
i=0
while [ "$i" -lt 48 ]; do
    echo '{"method":"item/agentMessage/delta","params":{"threadId":"test","turnId":"turn","itemId":"response","delta":"x"}}'
    i=$((i+1))
done
echo '{"method":"turn/completed","params":{"threadId":"test","turn":{"id":"turn","status":"completed"}}}'
read -r _
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start_with(&[("HELMR_IDLE_SECONDS", "1"), ("HELMR_MAX_AGENTS", "1")]);
    let mut c = daemon.connect();
    let session = c.call(
        "session.create",
        json!({"op_id":"c","provider":"codex","cwd":daemon.home,"settings":{"permission_mode":"auto-review"}}),
    )["id"]
        .clone();
    c.snapshot(&session);
    let turn = c.send(&session, "first", "test");
    while c.event("session.status")["status"] != "blocked" {}
    let status = c.call("core.status", json!({}));
    let pid = c.call("core.resources", json!({}))["agents"][0]["pid"]
        .as_u64()
        .unwrap();
    let engine = i32::try_from(status["pid"].as_u64().unwrap()).unwrap();
    assert!(engine > 1);
    assert_eq!(status["holder_pid"], daemon.child.as_ref().unwrap().id());
    // Only kill the engine of this test's private HELMR_HOME.
    assert_eq!(unsafe { libc::kill(engine, libc::SIGKILL) }, 0);
    let _ = c.reader.read_line(&mut String::new());
    drop(c);
    for _ in 0..400 {
        if UnixStream::connect(daemon.home.join("core.sock")).is_ok() {
            break;
        }
        sleep(Duration::from_millis(10));
    }
    let mut c = daemon.connect();
    let snap = c.snapshot(&session);
    assert_eq!(snap["info"]["status"], "blocked");
    assert_eq!(c.call("core.resources", json!({}))["agents"][0]["pid"], pid);
    let busy = c.request(
        "session.create",
        json!({"op_id":"other","provider":"fake","cwd":daemon.home}),
    );
    assert_eq!(busy["error"]["code"], "agent_limit");
    let action = snap["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "approval")
        .unwrap()["meta"]["action_id"]
        .clone();
    c.call("approval.answer",json!({"op_id":"decide","session":session,"turn_id":turn["turn_id"],"action_id":action,"decision":"decline"}));
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let file = daemon
        .home
        .join("sessions")
        .join(format!("{}.jsonl", session.as_str().unwrap()));
    let log = fs::read_to_string(file).unwrap();
    assert_eq!(log.matches("item.append_text").count(), 48);
    assert!(log.lines().count() < 48);
    for _ in 0..80 {
        if c.call("core.status", json!({}))["sleeping"] == 1 {
            break;
        }
        sleep(Duration::from_millis(50));
    }
    assert_eq!(c.call("core.status", json!({}))["running"], 0);
    c.send(&session, "second", "resume");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    assert_ne!(c.call("core.resources", json!({}))["agents"][0]["pid"], pid);
    daemon.stop();
}

#[test]
fn reopening_a_closed_chat_keeps_its_folder_and_returns_to_idle() {
    let mut daemon = Daemon::new();
    let exe = daemon.home.join("codex");
    fs::write(daemon.home.join("config.toml"), "model = \"test-model\"\n").unwrap();
    fs::write(&exe, r#"#!/bin/sh
set -eu
read -r _
echo '{"id":1,"result":{}}'
read -r _
read -r request
case "$request" in
    *thread/list*)
        read -r cwd < "$HELMR_HOME/chat-dir"
        printf '{"id":2,"result":{"data":[{"id":"chat","cwd":"%s"},{"id":"other","cwd":"%s"}]}}\n' "$cwd" "$cwd"
        exit ;;
    *thread/start*) echo "$PWD" > "$HELMR_HOME/chat-dir"; id=chat ;;
    *thread/resume*'"threadId":"chat"'*)
        case "$request" in *'"developerInstructions":"Review only"'*) id=chat ;; *) exit 1 ;; esac ;;
    *thread/resume*'"threadId":"other"'*) id=other ;;
    *) exit 1 ;;
esac
printf '{"id":2,"result":{"thread":{"id":"%s","turns":[{"items":[{"type":"agentMessage","text":"previous reply"}]}]},"approvalPolicy":"on-request","sandbox":{"type":"readOnly"}}}\n' "$id"
read -r _
echo '{"id":3,"result":{"turn":{"id":"next"}}}'
echo '{"method":"turn/completed","params":{"threadId":"chat","turn":{"id":"next","status":"completed"}}}'
read -r _
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start();
    let mut c = daemon.connect();
    let bot = c.call(
        "bot.save",
        json!({"bot":{
            "name":"Reviewer","provider":"codex","instructions":"Review only"
        }}),
    )["bots"][0]
        .clone();
    let first = c.call(
        "session.create",
        json!({"op_id":"create","provider":"codex","cwd":"","chat":{"daily":{"root":daemon.home}},
            "bot":{"id":bot["id"],"revision":bot["revision"],"home":true},
            "settings":{"permission_mode":"read-only"}}),
    );
    c.snapshot(&first["id"]);
    c.send(&first["id"], "first", "hello");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    c.call(
        "session.close",
        json!({"op_id":"close","session":first["id"]}),
    );
    daemon.stop();
    daemon.start();
    let mut c = daemon.connect();
    let rows = c.call(
        "provider.threads",
        json!({"provider":"codex","folders":[first["cwd"]]}),
    );
    let open = |c: &mut Client, op: &str, i: usize| {
        c.call(
            "session.open_thread",
            json!({"op_id":op,"handle":rows["items"][i]["handle"],"permission_mode":"read-only"}),
        )
    };
    c.call("bot.enable", json!({"enabled":false}));
    assert_eq!(
        c.request(
            "session.open_thread",
            json!({
                "op_id":"disabled","handle":rows["items"][0]["handle"]
            })
        )["ok"],
        false
    );
    c.call("bot.enable", json!({"enabled":true}));
    let restored = open(&mut c, "restore", 0);
    assert_eq!(restored["chat"], true);
    assert_eq!(restored["bot_id"], bot["id"]);
    assert_eq!(restored["bot_name"], bot["name"]);
    assert_eq!(restored["bot_home"], true);
    assert_eq!(restored["cwd"], first["cwd"]);
    let mut snap = c.snapshot(&restored["id"]);
    if snap["info"]["status"] == "working" {
        snap = c.event("session.snapshot");
    }
    assert_eq!(snap["info"]["status"], "idle");
    assert_eq!(snap["info"]["chat"], true);
    assert_eq!(snap["items"][0]["text"], "previous reply");
    assert_eq!(open(&mut c, "again", 0)["id"], restored["id"]);
    c.send(&restored["id"], "next", "continue");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let other = open(&mut c, "unrelated", 1);
    assert_ne!(other["chat"], true);
    assert!(other["bot_id"].is_null());
    daemon.stop();

    // Simulate an older import without chat or bot ownership.
    let file = daemon
        .home
        .join("sessions")
        .join(format!("{}.jsonl", restored["id"].as_str().unwrap()));
    let log = fs::read_to_string(&file).unwrap();
    let mut legacy = String::new();
    for line in log.lines() {
        let mut record: Value = serde_json::from_str(line).unwrap();
        for key in ["chat", "bot_id", "bot_name", "bot_home"] {
            record["info"].as_object_mut().unwrap().remove(key);
        }
        record.as_object_mut().unwrap().remove("instructions");
        legacy.push_str(&record.to_string());
        legacy.push('\n');
    }
    fs::write(&file, legacy).unwrap();
    daemon.start();
    let mut c = daemon.connect();
    let recovered = c.snapshot(&restored["id"]);
    assert_eq!(recovered["info"]["chat"], true);
    assert_eq!(recovered["info"]["bot_id"], bot["id"]);
    assert_eq!(recovered["info"]["bot_home"], true);
    assert_eq!(recovered["info"]["status"], "idle");
    assert_ne!(c.snapshot(&other["id"])["info"]["chat"], true);
    daemon.stop();
}

#[test]
fn chats_share_a_daily_directory_and_survive_restart() {
    let mut daemon = Daemon::new();
    daemon.start();
    let root = daemon.home.join("My Chats");
    let mut client = daemon.connect();
    let create =
        |op: &str| json!({"op_id":op,"provider":"fake","cwd":"","chat":{"daily":{"root":root}}});
    let first = client.call("session.create", create("one"));
    let cwd = PathBuf::from(first["cwd"].as_str().unwrap());
    assert!(cwd.is_dir());
    assert_eq!(cwd.parent(), Some(root.as_path()));
    let day = cwd.file_name().unwrap().to_str().unwrap();
    assert_eq!(day.len(), 10);
    assert_eq!(day.split('-').map(str::len).collect::<Vec<_>>(), [4, 2, 2]);
    assert_eq!(first["chat"], true);
    let other = client.call("session.create", create("two"));
    assert_eq!(first["cwd"], other["cwd"]);
    client.send(&first["id"], "msg", "Hello");
    daemon.stop();
    daemon.start();
    let mut client = daemon.connect();
    let sessions = client.call("session.list", json!({}));
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 2);
    for session in sessions["sessions"].as_array().unwrap() {
        assert_eq!(session["chat"], true);
        assert_eq!(session["cwd"], first["cwd"]);
    }
    daemon.stop();
}

#[test]
fn automation_runs_and_handoff_survive_restart() {
    let mut daemon = Daemon::new();
    daemon.start();
    let mut c = daemon.connect();
    let bot = c.call(
        "bot.save",
        json!({"bot":{"name":"Inspect","provider":"fake","memory":"old"}}),
    )["bots"][0]
        .clone();
    assert!(bot.get("memory").is_none());
    let other = c.call(
        "bot.save",
        json!({"bot":{"name":"Review","provider":"fake"}}),
    )["bots"][1]
        .clone();
    let step = json!({"bot":bot["id"],"folder":daemon.home,"prompt":"inspect"});
    let mut next = step.clone();
    next["after"] = json!([0]);
    next["prompt"] = json!("review");
    let board=c.call("work.update",json!({"action":{"op":"save","revision":0,"rule":{
        "name":"Weekly","trigger":"schedule","schedule":"0 9 * * 1-5","zone":"Asia/Shanghai","steps":[step,next]
    }}}));
    let rule = &board["rules"][0];
    assert!(rule["next"].is_u64());
    c.call(
        "work.update",
        json!({"action":{"op":"run","revision":board["revision"],"id":rule["id"]}}),
    );
    let completed = |c: &mut Client| {
        for _ in 0..180 {
            let b = c.call("work.update", json!({"action":{"op":"list"}}));
            if b["tasks"][0]["reported"] == true {
                assert_eq!(b["tasks"][0]["runs"][1]["state"], "done", "{b}");
                return b;
            }
            sleep(Duration::from_millis(50));
        }
        panic!("task not finished")
    };
    let b = completed(&mut c);
    let task = &b["tasks"][0];
    assert!(
        task["runs"][1]["result"]
            .as_str()
            .unwrap()
            .contains("inspect")
    );
    c.call("work.update",json!({"action":{"op":"update","id":task["id"],"revision":b["revision"],"change":{"transfer":{"index":1,"bot":other["id"],"note":"verify"}}}}));
    let b = completed(&mut c);
    assert_eq!(
        b["tasks"][0]["runs"][1]["previous"][0],
        task["runs"][1]["session"]
    );
    daemon.stop();
    daemon.start();
    let b = daemon
        .connect()
        .call("work.update", json!({"action":{"op":"list"}}));
    assert_eq!(b["tasks"][0]["id"], task["id"]);
    assert_eq!(b["tasks"][0]["runs"][1]["step"]["bot"], other["id"]);
    let mut c = daemon.connect();
    let repair=c.call("work.update",json!({"action":{"op":"update","id":task["id"],"revision":b["revision"],"change":{"repair_step":{"index":0,"bot":bot["id"],"prompt":"fix"}}}}));
    let child = &repair["tasks"][0];
    assert_eq!(child["source"], task["id"]);
    assert_eq!(
        child["runs"][0]["step"]["folder"],
        task["runs"][0]["step"]["folder"]
    );
    assert_eq!(
        child["context"],
        format!(
            "[Step 1]\n{}",
            task["runs"][0]["result"].as_str().unwrap().trim()
        )
    );
    daemon.stop();
}

#[test]
fn antigravity_uses_live_acp_options_and_separates_questions_from_approvals() {
    let mut daemon = Daemon::new();
    let skill = daemon.home.join(".agents/skills/audit");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "Review the project").unwrap();
    let cli = daemon.home.join("agy");
    fs::write(&cli, r#"#!/bin/sh
[ "$*" = 'acp --stdio' ] || exit 1
if [ "$PWD" != "$HELMR_HOME" ]; then echo probe >> "$HELMR_HOME/agy-probes"; fi
mode=auto
model=flash
level=low
state() {
 printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s","configOptions":[{"id":"model","currentValue":"%s","options":[{"value":"flash","name":"Flash"},{"value":"pro","name":"Pro"}]},{"id":"mode","currentValue":"%s","options":[{"value":"default"},{"value":"auto"}]},{"id":"thought_level","currentValue":"%s","options":[{"value":"low"},{"value":"high"}]}]}}\n' "$1" "$model" "$mode" "$level"
}
while IFS= read -r line; do
 case "$line" in
  *initialize*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{}},"_meta":{"antigravity":{"systemPrompt":{"append":true}}}}}}';;
  *session/list*)
    printf '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"saved","title":"Saved chat","cwd":"%s","updatedAt":"2026-11-01T00:00:00Z"}]}}\n' "$HELMR_HOME";;
  *session/load*saved*)
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"history"}}}}'
    echo '{"jsonrpc":"2.0","id":2,"result":{"configOptions":[{"id":"model","currentValue":"flash"},{"id":"mode","currentValue":"default"}]}}';;
  *session/new*)
    case "$line" in
      *'"systemPrompt":{"append":"test instructions"}'*) bot=ok;;
    esac
    state 2
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"audit"},{"name":"usage"}]}}}';;
  *session/set_config_option*'"configId":"model"'*'"value":"pro"'*) model=pro; state 3;;
  *session/set_config_option*'"configId":"thought_level"'*'"value":"high"'*) level=high; state 4;;
  *session/set_config_option*'"configId":"mode"'*'"value":"default"'*) mode=default; state 5;;
  *session/prompt*pause*) ;;
  *session/prompt*)
    [ "$model/$mode/$level/$bot" = "pro/default/high/ok" ] || exit 1
    echo '{"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"title":"Edit file"},"options":[{"kind":"allow_always","optionId":"persist"},{"kind":"allow_once","optionId":"once"}]}}';;
  *'"optionId":"once"'*)
    echo '{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"interaction_1","title":"Which color?"},"options":[{"kind":"allow_once","name":"Blue","optionId":"a"},{"kind":"allow_once","name":"Green","optionId":"b"}]}}';;
  *'"optionId":"b"'*)
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
    echo '{"jsonrpc":"2.0","id":6,"result":{"stopReason":"end_turn"}}';;
  *session/cancel*) echo '{"jsonrpc":"2.0","id":7,"result":{"stopReason":"cancelled"}}';;
  *) exit 2;;
 esac
done
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    daemon.start();
    let mut c = daemon.connect();
    let query = json!({"provider":"antigravity","cwd":daemon.home});
    let models = c.call("provider.models", query.clone())["models"].clone();
    assert_eq!(models[0]["id"], "flash");
    let caps = &models[0]["controls"]["capabilities"];
    assert_eq!(caps["images"], false);
    assert_eq!(caps["history"], true);
    assert!(
        !caps["permission_modes"]
            .as_array()
            .unwrap()
            .contains(&json!("plan"))
    );
    assert_eq!(models[1]["controls"]["needs_probe"], true);
    assert_eq!(c.call("provider.models", query.clone())["models"], models);
    let probes = || {
        fs::read_to_string(daemon.home.join("agy-probes"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(probes(), 1);
    let mut refresh = query.clone();
    refresh["refresh"] = json!(true);
    c.call("provider.models", refresh);
    assert_eq!(probes(), 2);
    let mut target = query;
    target["model"] = json!("pro");
    let options = c.call("provider.models", target);
    let selected = options["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "pro")
        .unwrap();
    assert_eq!(
        selected["controls"]["effort_levels"],
        json!(["low", "high"])
    );
    assert_eq!(
        c.request(
            "session.create",
            json!({
                "provider":"antigravity","cwd":daemon.home,"op_id":"unsupported-mode",
                "model":"pro","settings":{"permission_mode":"plan"}
            })
        )["error"]["code"],
        "invalid_params"
    );
    assert_eq!(
        models[0]["controls"]["effort_levels"],
        json!(["low", "high"])
    );
    let menu = c.call(
        "workspace.complete",
        json!({"cwd":daemon.home,"source":{"kind":"agent","provider":"antigravity"}}),
    );
    assert_eq!(probes(), 4);
    assert_eq!(menu["commands"][0]["invocation"], "/usage");
    assert_eq!(menu["commands"][1]["invocation"], "/audit");
    assert_eq!(menu["commands"][1]["skill"], true);
    let session = c.call("session.create",json!({
        "provider":"antigravity","cwd":daemon.home,"op_id":"new","instructions":"test instructions",
        "model":"pro","model_source":models[1]["source"],"settings":{"effort":"high"}
    }));
    assert_eq!(session["settings"]["permission_mode"], "on-request");
    let s = &session["id"];
    c.snapshot(s);
    let turn = c.send(s, "first", "check");
    assert_eq!(c.event("item.upsert")["item"]["kind"], "user");
    let item = c.event("item.upsert")["item"].clone();
    assert_eq!(item["kind"], "approval", "{item}");
    c.call("approval.answer",json!({"op_id":"accept","session":s,"action_id":item["meta"]["action_id"],"turn_id":turn["turn_id"],"decision":"accept"}));
    let question = c.event("item.upsert")["item"].clone();
    assert_eq!(question["kind"], "question");
    c.call(
        "question.answer",
        json!({"op_id":"choose","session":s,"action_id":question["id"],
        "turn_id":turn["turn_id"],"answers":{"answer":{"answers":["Green"]}}}),
    );
    assert_eq!(c.event("item.append_text")["delta"], "done");
    assert_eq!(c.event("turn.done")["outcome"], "completed");
    let turn = c.send(s, "pause", "pause");
    c.call(
        "run.interrupt",
        json!({"op_id":"stop","session":s,"turn_id":turn["turn_id"]}),
    );
    assert_eq!(c.event("turn.done")["outcome"], "interrupted");
    let threads = c.call(
        "provider.threads",
        json!({"provider":"antigravity","folders":[daemon.home]}),
    );
    let opened = c.call(
        "session.open_thread",
        json!({"op_id":"open","handle":threads["items"][0]["handle"]}),
    );
    let mut history = c.snapshot(&opened["id"]);
    if history["info"]["status"] == "working" {
        history = c.event("session.snapshot");
    }
    assert_eq!(history["items"][0]["text"], "history");
    daemon.stop();
}
