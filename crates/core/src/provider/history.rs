//! A single turn can contain very large command outputs, diffs and tool results.
//! Keep the full conversation, but skip those fields while decoding the page.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::io::{self, Cursor, Read};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt},
    sync::mpsc,
};

const CHUNK: usize = 256 * 1024;
// Also bound malicious or malformed replies with huge retained fields.
const MAX_PAGE: u64 = 256 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
struct CodexReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
    result: Option<Page>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<Turn>,
    next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Turn {
    items: Vec<Item>,
}

// Keep the fields used by native::codex_messages. A tagged enum would buffer
// each item's payload before inspecting its type, including ignored tool data.
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
struct Item {
    r#type: String,
    content: Value,
    text: Value,
    phase: Value,
    delivery: Value,
    questions: Value,
}

pub(super) async fn codex(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let mut reply: CodexReply = read(reader).await?;
    if let Some(page) = &mut reply.result {
        for turn in &mut page.data {
            turn.items
                .retain(|item| matches!(item.r#type.as_str(), "userMessage" | "agentMessage"));
        }
    }
    Ok(serde_json::to_value(reply)?)
}

#[derive(Deserialize, Serialize)]
struct PiReply {
    id: Option<Value>,
    r#type: String,
    method: Option<String>,
    success: Option<bool>,
    data: Option<PiData>,
}

#[derive(Deserialize, Serialize)]
struct PiData {
    messages: Option<Vec<PiMessage>>,
}

// Pi returns the entire history in one reply. Release each message's tools,
// images and private reasoning before reading the next message.
#[derive(Deserialize, Serialize)]
#[serde(from = "Value")]
struct PiMessage(Value);

impl From<Value> for PiMessage {
    fn from(message: Value) -> Self {
        match message["role"].as_str() {
            Some(role @ ("user" | "assistant")) => {
                let text = super::activity::visible(&message);
                let content = super::limited(&text, super::MAX_TEXT);
                Self(serde_json::json!({"role":role, "content":content}))
            }
            _ => Self(Value::Null),
        }
    }
}

pub(super) async fn pi(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let reply: PiReply = read(reader).await?;
    Ok(serde_json::to_value(reply)?)
}

struct Chunks {
    current: Cursor<Vec<u8>>,
    rx: mpsc::Receiver<Vec<u8>>,
}

impl Read for Chunks {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if self.current.position() as usize == self.current.get_ref().len() {
            let Some(next) = self.rx.blocking_recv() else {
                return Ok(0);
            };
            self.current = Cursor::new(next);
        }
        Read::read(&mut self.current, dst)
    }
}

async fn read<T: DeserializeOwned + Send + 'static>(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<T> {
    // Limit each read to avoid buffering a whole JSON line. Never read past
    // the newline, since the next frame may already be in the same pipe.
    let mut page = reader.take(MAX_PAGE);
    let mut first = Vec::new();
    (&mut page)
        .take(CHUNK as u64)
        .read_until(b'\n', &mut first)
        .await?;
    if first.ends_with(b"\n") {
        return Ok(serde_json::from_slice(&first)?);
    }
    let (tx, rx) = mpsc::channel(2);
    let parse = tokio::task::spawn_blocking(move || {
        serde_json::from_reader(Chunks {
            current: Cursor::new(first),
            rx,
        })
    });
    loop {
        let mut buf = Vec::with_capacity(CHUNK);
        let len = (&mut page)
            .take(CHUNK as u64)
            .read_until(b'\n', &mut buf)
            .await?;
        ensure!(len > 0, "connection closed");
        let end = buf.ends_with(b"\n");
        ensure!(end || page.limit() > 0, "历史对话单次响应过大");
        if tx.send(buf).await.is_err() || end {
            break;
        }
    }
    drop(tx);
    Ok(parse.await??)
}

#[tokio::test]
async fn large_turn_keeps_chat_and_cursor_without_consuming_the_next_frame() {
    use helmr_protocol::Kind;
    use serde_json::json;
    let turn = json!({"items":[
        {"type":"userMessage","content":[{"type":"text","text":"开始"}]},
        {"type":"commandExecution","aggregatedOutput":"x".repeat(CHUNK * 3)},
        {"type":"userMessage","content":[{"type":"text","text":"补充"}]},
        {"type":"agentMessage","questions":[{"title":"继续？","options":["是"]}]},
        {"type":"agentMessage","text":"Done"}
    ]});
    let page = json!({"id":3,"result":{"data":[turn],"nextCursor":"more"}});
    let wire = format!("{page}\n{{\"id\":4}}\n");
    let mut input = wire.as_bytes();
    let reply = codex(&mut input).await.unwrap();
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["result"]["nextCursor"], "more");
    let turns = reply["result"]["data"].as_array().unwrap();
    assert_eq!(turns[0]["items"].as_array().unwrap().len(), 4);
    assert_eq!(
        super::native::codex_messages(turns),
        vec![
            (Kind::User, "开始".into()),
            (Kind::User, "补充".into()),
            (Kind::Assistant, "继续？\n- 是".into()),
            (Kind::Assistant, "Done".into()),
        ]
    );
    assert_eq!(codex(&mut input).await.unwrap()["id"], 4);
}

#[tokio::test]
async fn pi_history_keeps_only_visible_text_and_rejects_truncated_replies() {
    use serde_json::json;
    let reply = json!({"id":"history","type":"response","success":true,"data":{"messages":[
        {"role":"user","content":"hello"},
        {"role":"toolResult","content":[{"type":"text","text":"x".repeat(CHUNK * 2)}]},
        {"role":"assistant","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"done"}]}
    ]}});
    let wire = format!("{reply}\n");
    let result = pi(&mut wire.as_bytes()).await.unwrap();
    assert_eq!(result["id"], "history");
    assert_eq!(result["success"], true);
    assert_eq!(result["data"]["messages"][0]["content"], "hello");
    assert_eq!(result["data"]["messages"][1], Value::Null);
    assert_eq!(result["data"]["messages"][2]["content"], "done");
    assert!(pi(&mut &wire.as_bytes()[..CHUNK + 10]).await.is_err());
}
