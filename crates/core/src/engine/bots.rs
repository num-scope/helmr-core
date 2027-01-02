//! Bots and their timers live on the machine that executes their jobs.
use super::*;
use helmr_protocol::{Bot, BotRef};
use std::{fs, io::Write, path::Path, time::Duration};

pub(super) fn load(dir: &Path) -> Result<(Vec<Bot>, bool)> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Config {
        Current { bots: Vec<Bot>, enabled: bool },
        Legacy(Vec<Bot>),
    }
    let file = dir.with_file_name("bots.json");
    match fs::read(file) {
        Ok(bytes) => match serde_json::from_slice(&bytes)? {
            Config::Current { bots, enabled } => Ok((bots, enabled)),
            Config::Legacy(bots) => Ok((bots, true)),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), true)),
        Err(e) => Err(e.into()),
    }
}

impl Engine {
    pub(super) fn has_bot_home(&self, id: &str) -> bool {
        self.sessions.values().any(|j| {
            let s = &j.info.summary;
            s.bot_home && s.bot_id.as_deref() == Some(id) && s.status != Status::Closed
        })
    }

    pub(super) fn enable_bots(&mut self, enabled: bool) -> Reply {
        let mut bots = self.bots.clone();
        if self.bots_enabled != enabled {
            for bot in &mut bots {
                bot.next_run = (enabled && !bot.paused && bot.every_minutes > 0)
                    .then(|| now() + u64::from(bot.every_minutes) * 60_000);
            }
        }
        self.store_bots(bots, enabled)
    }

    fn store_bots(&mut self, bots: Vec<Bot>, enabled: bool) -> Reply {
        let bytes = serde_json::to_vec(&json!({"bots":bots, "enabled":enabled}))
            .map_err(|_| invalid("无法序列化 Bots"))?;
        if bytes.len() > MAX_FRAME / 2 {
            return Err(invalid("Bot 配置超过大小限制"));
        }
        let file = self.dir.with_file_name("bots.json");
        let tmp = file.with_extension(id());
        let save = || -> std::io::Result<()> {
            let mut out = helmr_protocol::private_file()
                .create_new(true)
                .write(true)
                .open(&tmp)?;
            out.write_all(&bytes)?;
            out.sync_all()?;
            fs::rename(&tmp, &file)
        };
        save().map_err(|e| failure("storage", &e.to_string()))?;
        self.bots = bots;
        self.work.sync_bots(&self.bots);
        self.bots_enabled = enabled;
        self.arm_schedule();
        let event = event_bytes(&Event {
            event: "bot.changed".into(),
            data: json!({}),
        });
        self.clients
            .retain(|_, c| !c.watch || c.out.try_send(event.clone()).is_ok());
        Ok(json!({"bots":self.bots,"enabled":enabled}))
    }

    pub(super) fn change_bot(
        &mut self,
        input: Option<Bot>,
        remove: Option<(String, u64)>,
    ) -> Reply {
        let mut bots = self.bots.clone();
        let deleted = remove.as_ref().map(|(id, _)| id.clone());
        if let Some((id, revision)) = remove {
            let Some(index) = bots
                .iter()
                .position(|b| b.id == id && b.revision == revision)
            else {
                return Err(invalid("Bot 已被其他客户端修改"));
            };
            bots.remove(index);
        }
        if let Some(mut bot) = input {
            if bot.name.trim().is_empty()
                || bot.name.chars().count() > 24
                || bot.name.contains(char::is_control)
                || bot.group.len() > 128
                || bot.avatar.len() > 32
                || bot.task.len() > MAX_TEXT
                || bot.instructions.len() > 16 * 1024
                || bot.model.len() > 256
                || bot.model.contains(char::is_whitespace)
                || bot.model.contains(char::is_control)
                || bot.folder.len() > 4096
                || bot.instructions.contains('\0')
                || !matches!(bot.every_minutes, 0 | 60 | 1440 | 10080)
            {
                return Err(invalid("请检查 Bot 名称、模型、指令与任务长度"));
            }
            if !bot.paused && self.is_removing(&bot.folder) {
                return Err(invalid("此目录所在的工作树正在移除"));
            }
            if !bot.folder.is_empty()
                && (!Path::new(&bot.folder).is_absolute() || !Path::new(&bot.folder).is_dir())
                && !bot.paused
            {
                return Err(invalid("Bot 工作目录不可用"));
            }
            if bot.every_minutes > 0 && (bot.folder.is_empty() || bot.task.trim().is_empty()) {
                return Err(invalid("定时任务需要固定的工作目录和任务内容"));
            }
            if !(bot.paused
                || self.agents.resolve(&bot.provider).is_some()
                || bot.provider == "fake" && self.fake)
            {
                return Err(failure("provider_unavailable", "此 Agent 不可用"));
            }
            let configured = crate::provider::capabilities(&bot.provider).model_pick;
            if !(configured
                || bot.instructions.is_empty()
                    && bot.model.is_empty()
                    && bot.model_source.is_none())
            {
                return Err(unsupported());
            }
            let old = bots.iter().find(|b| b.id == bot.id);
            // A removed profile must never prevent pausing an existing schedule.
            let pausing = bot.paused
                && old.is_some_and(|b| {
                    b.provider == bot.provider
                        && b.model == bot.model
                        && b.model_source == bot.model_source
                });
            if configured && !pausing {
                let selected = crate::models::resolve(
                    &self.agents,
                    &bot.provider,
                    (!bot.folder.is_empty()).then_some(bot.folder.as_str()),
                    (!bot.model.is_empty()).then_some(bot.model.as_str()),
                    bot.model_source.as_ref(),
                )
                .map_err(|e| failure("model_not_configured", e))?;
                if !bot.instructions.is_empty()
                    && selected
                        .controls
                        .capabilities
                        .is_some_and(|c| !c.instructions)
                {
                    return Err(unsupported());
                }
                if !bot.model.is_empty() {
                    bot.model_source = Some(selected.source);
                }
            }
            if bots.iter().any(|b| b.name == bot.name && b.id != bot.id) {
                return Err(invalid("Bot 名称已存在"));
            }
            if !bot.id.is_empty() && old.is_none_or(|b| b.revision != bot.revision) {
                return Err(invalid("Bot 已被其他客户端修改"));
            }
            if bot.id.is_empty() {
                bot.id = id();
                bot.revision = 0;
            }
            bot.revision += 1;
            bot.last_error = None;
            bot.next_run = if !self.bots_enabled || bot.paused || bot.every_minutes == 0 {
                None
            } else if let Some(b) = old
                && b.every_minutes == bot.every_minutes
                && b.task == bot.task
                && !b.paused
            {
                b.next_run
            } else {
                Some(now() + u64::from(bot.every_minutes) * 60_000)
            };
            if let Some(previous) = bots.iter_mut().find(|b| b.id == bot.id) {
                *previous = bot;
            } else {
                bots.push(bot);
            }
        }
        let reply = self.store_bots(bots, self.bots_enabled)?;
        if let Some(id) = deleted {
            self.remove_automation_owner(&id)?;
        }
        Ok(reply)
    }

    pub(super) fn arm_schedule(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
        if !self.bots_enabled {
            return;
        }
        if let Some(deadline) = self.bots.iter().filter_map(|b| b.next_run).min() {
            let tx = self.tx.clone();
            self.timer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(
                    deadline.saturating_sub(now()).min(60_000),
                ))
                .await;
                let _ = tx.send(EngineMsg::Schedule).await;
            }));
        }
    }

    pub(super) fn due_bots(&mut self) -> Result<()> {
        if !self.bots_enabled {
            return Ok(());
        }
        let at = now();
        let mut bots = self.bots.clone();
        let mut due = Vec::new();
        for b in &mut bots {
            if !b.paused
                && b.every_minutes > 0
                && let Some(slot) = b.next_run
                && slot <= at
            {
                b.next_run = Some(at + u64::from(b.every_minutes) * 60_000);
                b.last_error = None;
                due.push((b.clone(), slot));
            }
        }
        if due.is_empty() {
            self.arm_schedule();
            return Ok(());
        }
        // Reserve this occurrence durably before starting any external process.
        if self.store_bots(bots, self.bots_enabled).is_err() {
            let tx = self.tx.clone();
            self.timer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let _ = tx.send(EngineMsg::Schedule).await;
            }));
            return Ok(());
        }
        for (b, slot) in due {
            let op = format!("timer-{}-{slot}", b.id);
            let busy = self.sessions.values().any(|j| {
                let s = &j.info.summary;
                s.bot_id.as_ref() == Some(&b.id)
                    && matches!(s.status, Status::Blocked | Status::Working)
            });
            let result = if busy {
                Err(invalid("已有任务正在处理，已跳过本次运行"))
            } else {
                match self.write(Command::Create {
                    chat: None,
                    op_id: op.clone(),
                    provider: b.provider,
                    cwd: b.folder,
                    model: None,
                    model_source: None,
                    settings: None,
                    instructions: None,
                    bot: Some(BotRef {
                        id: b.id.clone(),
                        revision: b.revision,
                        home: false,
                    }),
                })? {
                    Ok(session) => self.write(Command::Send {
                        session: session["id"].as_str().unwrap().into(),
                        op_id: format!("{op}-send"),
                        mode: "start".into(),
                        turn_id: None,
                        turn: None,
                        text: b.task,
                        attachments: Vec::new(),
                    })?,
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = result {
                let mut bots = self.bots.clone();
                if let Some(item) = bots.iter_mut().find(|bot| bot.id == b.id) {
                    item.last_error = Some(e.message);
                }
                let _ = self.store_bots(bots, self.bots_enabled);
            }
        }
        Ok(())
    }
}
