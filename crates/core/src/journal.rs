use crate::{id, now};
use anyhow::{Context, Result, ensure};
use helmr_protocol::{
    Event, Item, Kind, MAX_FRAME, QueuedMessage, Session, Snapshot, State, Status,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const PAGE: usize = 32;
const REPLAY: usize = 128;

fn attachments(files: &[String]) -> Value {
    let blocks: Vec<_> = files
        .iter()
        .map(|path| {
            json!({
                "type": if helmr_protocol::image_path(path) {"image"} else {"file"},
                "path":path
            })
        })
        .collect();
    json!({"attachments":blocks})
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    pub fingerprint: String,
    pub result: Value,
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<crate::holder::Binding>,
    #[serde(default)]
    stopping: bool,
    #[serde(default)]
    turn_started_at: Option<u64>,
    info: Session,
    thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    operation: Option<Operation>,
    events: Vec<Event>,
}

pub struct Journal {
    pub binding: Option<crate::holder::Binding>,
    pub info: Session,
    pub queue: Vec<QueuedMessage>,
    pub stopping: bool,
    pub thread: Option<String>,
    pub instructions: Option<String>,
    turn_started_at: Option<u64>,
    path: PathBuf,
    items: VecDeque<Item>,
    recent: VecDeque<Event>,
    staged: Vec<Event>,
    older: bool,
    // Byte range from item creation to its last update, indexed by creation seq.
    ranges: BTreeMap<u64, (u64, u64)>,
}

fn read_records(
    path: &Path,
    start: u64,
    end: u64,
    mut visit: impl FnMut(Record, u64, u64) -> Result<()>,
) -> Result<()> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    reader.seek(SeekFrom::Start(start))?;
    let mut offset = start;
    while offset < end {
        line.clear();
        let len = reader.read_until(b'\n', &mut line)?;
        if len == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            ensure!(end == u64::MAX, "truncated history page");
            let mut tail = helmr_protocol::private_file()
                .create_new(true)
                .write(true)
                .open(path.with_extension(format!("partial-{}", id())))?;
            tail.write_all(&line)?;
            tail.sync_data()?;
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_len(offset)?;
            break;
        }
        visit(
            serde_json::from_slice(&line)
                .with_context(|| format!("invalid journal at offset {offset}"))?,
            offset,
            offset + len as u64,
        )?;
        offset += len as u64;
    }
    Ok(())
}

impl Journal {
    pub fn new(dir: &Path, info: Session) -> Self {
        Self {
            binding: None,
            path: dir.join(format!("{}.jsonl", info.summary.id)),
            info,
            queue: Vec::new(),
            stopping: false,
            turn_started_at: None,
            thread: None,
            instructions: None,
            items: VecDeque::new(),
            recent: VecDeque::new(),
            staged: Vec::new(),
            older: false,
            ranges: BTreeMap::new(),
        }
    }

    pub fn load(dir: &Path, ops: &mut HashMap<String, Operation>) -> Result<HashMap<String, Self>> {
        let mut sessions = HashMap::new();
        for file in fs::read_dir(dir)? {
            let path = file?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            ensure!(path.is_file() && !path.is_symlink(), "unsafe journal");
            let mut journal = None;
            let mut seq = 0;
            read_records(&path, 0, u64::MAX, |record, start, end| {
                let j = journal.get_or_insert_with(|| Self::new(dir, record.info.clone()));
                ensure!(
                    j.path == path && record.info.summary.id == j.info.summary.id,
                    "session mismatch"
                );
                for event in record.events {
                    seq += 1;
                    ensure!(event.data["seq"] == seq, "missing event {seq}");
                    j.index(&event, start, end);
                    j.apply(&event, u64::MAX, PAGE)?;
                    j.remember(event);
                }
                ensure!(seq == record.info.summary.seq, "invalid journal sequence");
                if let Some(op) = record.operation {
                    ops.insert(op.id.clone(), op);
                }
                if start == 0 {
                    j.instructions = record.instructions;
                }
                j.binding = record.binding;
                j.stopping = record.stopping;
                j.turn_started_at = record.turn_started_at;
                j.info = record.info;
                j.thread = record.thread;
                Ok(())
            })
            .with_context(|| format!("reading {}", path.display()))?;
            if let Some(j) = journal {
                sessions.insert(j.info.summary.id.clone(), j);
            }
        }
        Ok(sessions)
    }

    fn index(&mut self, event: &Event, start: u64, end: u64) {
        let seq = match event.event.as_str() {
            "item.upsert" => event.data["item"]["created_seq"].as_u64(),
            "item.patch" | "item.append_text" => event.data["created_seq"].as_u64(),
            _ => None,
        };
        if let Some(seq) = seq {
            self.ranges.entry(seq).or_insert((start, end)).1 = end;
        }
    }

    fn remember(&mut self, event: Event) {
        self.recent.push_back(event);
        if self.recent.len() > REPLAY {
            self.recent.pop_front();
        }
    }

    fn apply(&mut self, event: &Event, before: u64, limit: usize) -> Result<()> {
        let data = &event.data;
        match event.event.as_str() {
            "queue.added" if before == u64::MAX => {
                self.queue
                    .push(serde_json::from_value(data["message"].clone())?);
            }
            "queue.removed" if before == u64::MAX => {
                self.queue.retain(|q| data["item_id"] != q.id);
            }
            "queue.steering" if before == u64::MAX => {
                if let Some(q) = self.queue.iter_mut().find(|q| data["item_id"] == q.id) {
                    q.steering = data["attempt"].as_str().map(str::to_owned);
                }
            }
            "item.upsert" => {
                let item: Item = serde_json::from_value(data["item"].clone())?;
                if item.created_seq >= before {
                    return Ok(());
                }
                if let Some(existing) = self.items.iter_mut().find(|i| i.id == item.id) {
                    *existing = item;
                } else {
                    self.items.push_back(item);
                }
            }
            "item.append_text" | "item.patch" => {
                let Some(item) = self.items.iter_mut().find(|i| data["item_id"] == i.id) else {
                    ensure!(before != u64::MAX, "unknown item");
                    return Ok(());
                };
                item.updated_seq = data["seq"].as_u64().context("missing seq")?;
                if event.event == "item.append_text" {
                    item.text
                        .push_str(data["delta"].as_str().context("missing delta")?);
                } else {
                    item.state = serde_json::from_value(data["patch"]["state"].clone())?;
                }
            }
            _ => return Ok(()),
        }
        while self.items.len() > limit {
            let Some(index) = self
                .items
                .iter()
                .position(|i| !matches!(i.state, State::Pending | State::Streaming))
            else {
                break;
            };
            self.items.remove(index);
            self.older = true;
        }
        Ok(())
    }

    pub fn emit(&mut self, event: &str, mut data: Value) {
        if let Some(item_id) = data.get("item_id").and_then(Value::as_str)
            && let Some(item) = self.item(item_id)
        {
            data["created_seq"] = json!(item.created_seq);
        }
        self.info.summary.seq += 1;
        self.info.summary.updated_at = now();
        data["session"] = json!(self.info.summary.id);
        data["seq"] = json!(self.info.summary.seq);
        let event = Event {
            event: event.into(),
            data,
        };
        self.apply(&event, u64::MAX, PAGE)
            .expect("valid internal event");
        self.staged.push(event);
    }

    // One complete line binds the receipt and all events of a write.
    pub fn commit(&mut self, operation: Option<Operation>) -> Result<Vec<Event>> {
        let record = Record {
            binding: self.binding.clone(),
            stopping: self.stopping,
            turn_started_at: self.turn_started_at,
            info: self.info.clone(),
            thread: self.thread.clone(),
            // Session instructions are immutable and private to the provider.
            instructions: if self
                .staged
                .first()
                .is_some_and(|event| event.data["seq"] == 1)
            {
                self.instructions.clone()
            } else {
                None
            },
            operation,
            events: std::mem::take(&mut self.staged),
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let mut file = helmr_protocol::private_file()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let start = file.metadata()?.len();
        file.write_all(&line)?;
        file.sync_data()?;
        for e in &record.events {
            self.index(e, start, start + line.len() as u64);
            self.remember(e.clone());
        }
        Ok(record.events)
    }

    pub fn pristine_thread(&self) -> bool {
        let s = &self.info.summary;
        matches!(s.provider.as_str(), "codex" | "claude" | "antigravity")
            && s.title.is_none()
            && s.last_completed_seq.is_none()
            && self.items.is_empty()
            && !self.older
    }

    pub fn record_input(&mut self) -> Result<()> {
        self.binding
            .as_mut()
            .context("missing agent binding")?
            .inputs += 1;
        Ok(())
    }

    pub fn item(&self, key: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == key)
    }

    pub fn put(&mut self, key: String, kind: Kind, state: State, text: String, mut meta: Value) {
        let seq = self.info.summary.seq + 1;
        if let Some(start) = self.turn_started_at {
            meta["turn_started_at"] = json!(start);
            meta["updated_at"] = json!(now());
        }
        let blocks = meta
            .as_object_mut()
            .and_then(|m| m.remove("attachments"))
            .and_then(|v| {
                if let Value::Array(blocks) = v {
                    Some(blocks)
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let item = Item {
            created_seq: self.item(&key).map_or(seq, |i| i.created_seq),
            id: key,
            session: self.info.summary.id.clone(),
            turn_id: self.info.summary.active_turn_id.clone(),
            updated_seq: seq,
            kind,
            state,
            text,
            blocks,
            meta,
        };
        self.emit("item.upsert", json!({"item":item}));
    }

    pub fn patch(&mut self, key: &str, state: State) {
        self.emit("item.patch", json!({"item_id":key,"patch":{"state":state}}));
    }

    pub fn status(&mut self, status: Status) {
        let mut pending = self.items.iter().filter(|i| i.state == State::Pending);
        self.info.summary.pending_count = pending.clone().count();
        self.info.summary.status = if pending.any(|i| i.meta["blocking"] != false) {
            Status::Blocked
        } else {
            status
        };
        self.emit("session.status", json!({
            "status":self.info.summary.status,"active_turn_id":self.info.summary.active_turn_id,
            "open_elsewhere":self.info.summary.open_elsewhere,
            "pending_count":self.info.summary.pending_count,"capabilities":self.info.capabilities,"model":self.info.summary.model,
            "model_source":self.info.summary.model_source, "settings":self.info.summary.settings
        }));
    }

    pub fn start_continuation(&mut self) {
        self.stopping = false;
        self.info.summary.active_turn_id = Some(id());
        self.turn_started_at = Some(now());
        self.put(
            id(),
            Kind::Notice,
            State::Done,
            "Codex 正在继续执行任务".into(),
            json!({}),
        );
        self.status(Status::Working);
    }

    pub fn start_message(&mut self, item_id: String, text: String, files: &[String]) -> String {
        let turn = id();
        self.stopping = false;
        self.info.summary.active_turn_id = Some(turn.clone());
        if self.info.summary.title.is_none() {
            self.info.summary.title = Some(
                text.lines()
                    .next()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        files
                            .first()
                            .and_then(|p| std::path::Path::new(p).file_name()?.to_str())
                    })
                    .unwrap_or("附件")
                    .chars()
                    .take(64)
                    .collect(),
            );
        }
        self.turn_started_at = Some(now());
        self.put(item_id, Kind::User, State::Done, text, attachments(files));
        self.status(Status::Working);
        turn
    }

    pub fn start_steer(
        &mut self,
        key: &str,
        queued: Option<&str>,
        text: &str,
        files: &[String],
    ) -> bool {
        if self.queue.iter().any(|q| q.steering.is_some())
            || self
                .items
                .iter()
                .any(|i| i.kind == Kind::User && i.state == State::Streaming)
        {
            return false;
        }
        if let Some(item) = queued {
            // Keep the original position until the provider acknowledges this attempt.
            self.emit("queue.steering", json!({"item_id":item,"attempt":key}));
        } else {
            let mut meta = attachments(files);
            meta["steer"] = json!(true);
            self.put(key.into(), Kind::User, State::Streaming, text.into(), meta);
        }
        true
    }

    pub fn finish_steer(&mut self, key: &str, accepted: bool) {
        if let Some(q) = self
            .queue
            .iter()
            .find(|q| q.steering.as_deref() == Some(key))
            .cloned()
        {
            if accepted {
                self.emit("queue.removed", json!({"item_id":q.id}));
                let mut meta = attachments(&q.attachments);
                meta["steer"] = json!(true);
                self.put(q.id, Kind::User, State::Done, q.text, meta);
            } else {
                self.emit("queue.steering", json!({"item_id":q.id,"attempt":null}));
            }
            return;
        }
        let Some(item) = self.item(key).filter(|i| {
            i.kind == Kind::User && i.state == State::Streaming && i.meta["steer"] == true
        }) else {
            return;
        };
        if accepted {
            self.patch(key, State::Done);
        } else {
            // A rejected or unconfirmed steer must never run later as a separate task.
            let meta = json!({"unsent":true,"steer":true,"attachments":item.blocks});
            self.put(
                key.into(),
                Kind::Notice,
                State::Cancelled,
                item.text.clone(),
                meta,
            );
        }
    }

    pub fn cancel_queued(&mut self, key: &str) -> bool {
        let Some(message) = self.queue.iter().find(|q| q.id == key).cloned() else {
            return false;
        };
        self.emit("queue.removed", json!({"item_id":key}));
        self.put(message.id, Kind::Notice, State::Cancelled, message.text, {
            let mut data = attachments(&message.attachments);
            data["unsent"] = json!(true);
            if message.steering.is_some() {
                data["steer"] = json!(true);
            }
            data
        });
        true
    }

    pub fn clear_queue(&mut self) {
        while let Some(key) = self.queue.first().map(|q| q.id.clone()) {
            self.cancel_queued(&key);
        }
    }

    pub fn finish(&mut self, outcome: &str, status: Status, error: Option<String>) {
        if outcome != "completed" {
            self.clear_queue();
        } else if let Some(key) = self
            .queue
            .iter()
            .find(|q| q.steering.is_some())
            .map(|q| q.id.clone())
        {
            // Without an acknowledgement, automatically starting this message risks running it twice.
            self.cancel_queued(&key);
        }
        let unfinished = self
            .items
            .iter()
            .filter(|i| matches!(i.state, State::Pending | State::Streaming))
            .map(|i| (i.id.clone(), i.state))
            .collect::<Vec<_>>();
        for (key, state) in unfinished {
            if self.item(&key).is_some_and(|i| i.meta["steer"] == true) {
                self.finish_steer(&key, false);
                continue;
            }
            self.patch(
                &key,
                match (state, outcome) {
                    (State::Streaming, "completed") => State::Done,
                    (State::Streaming, "failed") => State::Failed,
                    _ => State::Cancelled,
                },
            );
        }
        if let Some(message) = error {
            self.put(id(), Kind::Error, State::Failed, message, Value::Null);
        }
        if let Some(turn) = self.info.summary.active_turn_id.take() {
            self.emit("turn.done", json!({"turn_id":turn,"outcome":outcome}));
            if outcome == "completed" {
                self.info.summary.last_completed_seq = Some(self.info.summary.seq);
            }
        }
        self.turn_started_at = None;
        self.status(status);
    }

    pub fn replay(&self, from: Option<u64>) -> Option<Vec<Event>> {
        let start = from?;
        let n = self.info.summary.seq.checked_sub(start)?;
        if n > self.recent.len() as u64 {
            return None;
        }
        Some(
            self.recent
                .iter()
                .skip(self.recent.len() - n as usize)
                .cloned()
                .collect(),
        )
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut size = 0;
        let mut items = Vec::new();
        let mut before = None;
        // Active items stay visible even when they predate the last page.
        for i in self.items.iter().rev() {
            let active = matches!(i.state, State::Pending | State::Streaming);
            if !active && before.is_some() && size > MAX_FRAME / 3 {
                continue;
            }
            size += serde_json::to_vec(i).unwrap().len();
            if !active {
                before = Some(i.created_seq);
            }
            items.push(i.clone());
        }
        if !self.older && items.len() == self.items.len() {
            before = None;
        }
        items.reverse();
        Snapshot {
            session: self.info.summary.id.clone(),
            seq: self.info.summary.seq,
            info: self.info.clone(),
            items,
            queue: self.queue.clone(),
            before,
        }
    }

    pub fn history(&self, before: u64, limit: usize) -> Result<Snapshot> {
        let mut page = Self::new(self.path.parent().unwrap(), self.info.clone());
        let end = before.min(self.info.summary.seq.saturating_add(1));
        let mut entries = self.ranges.range(..end).rev();
        let selected = entries
            .by_ref()
            .take(limit.clamp(1, PAGE))
            .collect::<Vec<_>>();
        let Some((first, _)) = selected.last() else {
            return Ok(page.snapshot());
        };
        page.older = entries.next().is_some();
        let start = selected.iter().map(|(_, range)| range.0).min().unwrap();
        let stop = selected.iter().map(|(_, range)| range.1).max().unwrap();
        read_records(&self.path, start, stop, |record, _, _| {
            for e in record.events {
                let created = e.data["created_seq"]
                    .as_u64()
                    .or_else(|| e.data["item"]["created_seq"].as_u64());
                if created.is_some_and(|seq| seq >= **first && seq < end) {
                    page.apply(&e, end, PAGE)?;
                }
            }
            Ok(())
        })?;
        let mut snapshot = page.snapshot();
        if page.older {
            snapshot.before = Some(snapshot.before.unwrap_or(**first));
        }
        Ok(snapshot)
    }
}
