//! Replay state is portable across clients. Only applied detail events advance the cursor.
use helmr_protocol::{Command, Item, Snapshot, State, Summary};
use serde_json::Value;

#[derive(Default)]
pub struct Timeline {
    pub seq: u64,
    pub items: Vec<Item>,
    pub queue: Vec<helmr_protocol::QueuedMessage>,
    pub can_queue: bool,
    pub before: Option<u64>,
    pub loading: bool,
    pub synced: bool,
    through: Option<u64>,
    pub resume: bool,
    pub capabilities: Option<helmr_protocol::Capabilities>,
    pub interrupted: bool,
}

impl Timeline {
    pub fn pending(&self) -> Option<&Item> {
        self.items
            .iter()
            .filter(|i| i.state == State::Pending)
            .min_by_key(|i| i.meta["blocking"] == false)
    }
    pub fn steering(&self) -> bool {
        self.queue.iter().any(|q| q.steering.is_some())
            || self
                .items
                .iter()
                .rev()
                .find(|i| i.kind == helmr_protocol::Kind::User)
                .is_some_and(|i| i.state == State::Streaming && i.meta["steer"] == true)
    }
    pub fn apply(&mut self, event: &str, d: &Value) -> Option<()> {
        let seq = d["seq"].as_u64()?;
        if seq <= self.seq {
            return Some(());
        }
        if seq != self.seq + 1 {
            return None;
        }
        match event {
            "queue.added" => self
                .queue
                .push(serde_json::from_value(d["message"].clone()).ok()?),
            "queue.removed" => self.queue.retain(|q| d["item_id"] != q.id),
            "queue.steering" => {
                let message = self.queue.iter_mut().find(|q| d["item_id"] == q.id)?;
                message.steering = d["attempt"].as_str().map(str::to_owned);
            }
            "item.upsert" => {
                let item: Item = serde_json::from_value(d["item"].clone()).ok()?;
                if let Some(i) = self.items.iter_mut().find(|i| i.id == item.id) {
                    *i = item;
                } else {
                    self.items.push(item);
                }
            }
            "item.append_text" | "item.patch" => {
                let i = self.items.iter_mut().rev().find(|i| d["item_id"] == i.id)?;
                if event == "item.append_text" {
                    i.text.push_str(d["delta"].as_str()?);
                } else {
                    i.state = serde_json::from_value(d["patch"]["state"].clone()).ok()?;
                }
                i.updated_seq = seq;
            }
            "session.status" => {
                if d["status"] == "working" {
                    self.interrupted = false;
                }
                if let Ok(caps) = serde_json::from_value(d["capabilities"].clone()) {
                    self.capabilities = Some(caps);
                }
                self.can_queue = d["capabilities"]["queue"].as_bool().unwrap_or(false);
                if let Some(resume) = d["capabilities"]["resume"].as_bool() {
                    self.resume = resume;
                }
            }
            "turn.done" => self.interrupted = d["outcome"] == "interrupted",
            _ => return None,
        }
        self.seq = seq;
        if self.through == Some(seq) {
            self.synced = true;
        }
        Some(())
    }
}

impl Timeline {
    pub fn subscribe(&mut self, session: String, reset: bool) -> Command {
        self.synced = false;
        self.through = None;
        let from_seq = (!reset && self.seq > 0).then_some(self.seq);
        Command::Subscribe { session, from_seq }
    }

    pub fn subscribed(&mut self, result: &Value) {
        self.through = result["through_seq"].as_u64();
        self.synced = result["mode"] == "delta" && self.through == Some(self.seq);
    }

    pub fn snapshot(s: Snapshot) -> (String, Summary, Self) {
        (
            s.session,
            s.info.summary,
            Self {
                seq: s.seq,
                items: s.items,
                queue: s.queue,
                can_queue: s.info.capabilities.queue,
                before: s.before,
                resume: s.info.capabilities.resume,
                capabilities: Some(s.info.capabilities),
                synced: true,
                ..Default::default()
            },
        )
    }

    pub fn history(&mut self, page: Option<Value>) {
        self.loading = false;
        if let Some(mut page) = page
            && let Ok(items) = serde_json::from_value::<Vec<Item>>(page["items"].take())
        {
            self.before = page["before"].as_u64();
            let ids: std::collections::HashSet<_> =
                self.items.iter().map(|v| v.id.as_str()).collect();
            let mut earlier: Vec<_> = items
                .into_iter()
                .filter(|i| !ids.contains(i.id.as_str()))
                .collect();
            earlier.append(&mut self.items);
            earlier.sort_by_key(|i| i.created_seq);
            self.items = earlier;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use helmr_protocol::Kind;
    use serde_json::json;

    #[test]
    fn stream_replay_is_contiguous_and_final_text_replaces_deltas() {
        let mut view = Timeline {
            through: Some(3),
            ..Default::default()
        };
        let mut item = Item {
            id: "m".into(),
            session: "s".into(),
            turn_id: None,
            created_seq: 1,
            updated_seq: 1,
            kind: Kind::Assistant,
            state: State::Streaming,
            text: String::new(),
            blocks: vec![],
            meta: Value::Null,
        };
        view.apply("item.upsert", &json!({"seq":1,"item":item}))
            .unwrap();
        let delta = json!({"seq":2,"item_id":"m","delta":"中文"});
        view.apply("item.append_text", &delta).unwrap();
        view.apply("item.append_text", &delta).unwrap();
        assert_eq!(view.items[0].text, "中文");
        assert!(view.apply("turn.done", &json!({"seq":4})).is_none());
        assert_eq!(view.seq, 2);
        item.updated_seq = 3;
        item.state = State::Done;
        item.text = "中文 **Markdown**".into();
        view.apply("item.upsert", &json!({"seq":3,"item":item}))
            .unwrap();
        assert!(view.synced);
        assert_eq!(view.items.len(), 1);
        assert_eq!(view.items[0].text, item.text);
    }
}
