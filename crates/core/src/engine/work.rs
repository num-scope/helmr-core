//! Independent rules and task ownership. Only the engine mutates the board.
use super::*;
use helmr_protocol::work::*;
use std::{fs, io::Write, path::Path, time::Duration};
mod diff;
mod hooks;
mod runner;
type Checked<T> = Result<T, Error>;
pub(crate) enum Signal {
    Tick,
    Probe(String, String, Result<String, String>),
    Ready(
        String,
        usize,
        Result<Option<helmr_protocol::git::Loaded>, String>,
    ),
    Hook(String, String, String, tokio::sync::oneshot::Sender<bool>),
    DeliveryFailed(String),
}
pub(super) struct Hub {
    board: Board,
    path: PathBuf,
    dirty: bool,
    probing: HashSet<String>,
    poll: u64,
    pub(super) disconnected: bool,
    pub(super) applying: bool,
    paused: HashSet<String>,
    outbound: Option<String>,
}
impl Hub {
    pub(super) fn load(dir: &Path) -> Result<Self> {
        let path = dir.with_file_name("work.json");
        let mut board: Board = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Board::default(),
            Err(e) => return Err(e.into()),
        };
        board.inbound = false;
        board.outbound = false;
        let mut dirty = false;
        for task in &mut board.tasks {
            for run in &mut task.runs {
                if run.state == Phase::Preparing {
                    run.state = Phase::Failed;
                    run.result = "Interrupted during startup. Check the worktree and session before retrying.".into();
                    dirty = true;
                }
            }
        }
        Ok(Self {
            board,
            path,
            dirty,
            probing: HashSet::new(),
            poll: 0,
            disconnected: false,
            applying: false,
            paused: HashSet::new(),
            outbound: None,
        })
    }
    fn persist(&mut self) -> Checked<()> {
        let mut bytes =
            serde_json::to_vec(&self.board).map_err(|_| invalid("Invalid task state"))?;
        while bytes.len() > MAX_FRAME * 2 / 3 || self.board.tasks.len() > 160 {
            let Some(i) = self
                .board
                .tasks
                .iter()
                .rposition(|t| t.reported && !t.attention && !t.state().active())
            else {
                break;
            };
            self.board.tasks.remove(i);
            bytes = serde_json::to_vec(&self.board).map_err(|_| invalid("Invalid task state"))?;
        }
        if bytes.len() > MAX_FRAME - 8192 {
            return Err(invalid("Task data exceeds limit"));
        }
        let write = || -> std::io::Result<()> {
            let mut f = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
            f.write_all(&bytes)?;
            f.as_file().sync_all()?;
            f.persist(&self.path)?;
            Ok(())
        };
        write().map_err(|e| failure("storage", &e.to_string()))
    }
    fn remember(&mut self, tag: String) -> bool {
        if self.board.seen.contains(&tag) {
            return false;
        }
        self.board.seen.push(tag);
        if self.board.seen.len() > 1024 {
            self.board.seen.remove(0);
        }
        self.dirty = true;
        true
    }
    pub(super) fn sync_bots(&mut self, bots: &[helmr_protocol::Bot]) {
        self.paused = bots
            .iter()
            .filter(|b| b.paused)
            .map(|b| b.id.clone())
            .collect();
    }
    pub(super) fn reconnect(&mut self) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        let rules = self
            .board
            .rules
            .iter()
            .filter(|r| r.trigger == Trigger::Reconnect && !r.paused)
            .cloned()
            .collect::<Vec<_>>();
        for rule in rules {
            self.enqueue(&rule, "Reconnect".into(), String::new(), false);
        }
    }
    fn observe_turn(&mut self, j: &Journal, turn: &str, outcome: &str) {
        let s = &j.info.summary;
        if s.bot_id.is_some() || s.chat || !matches!(outcome, "completed" | "failed") {
            return;
        }
        let kind = if outcome == "failed" {
            Trigger::Failure
        } else {
            Trigger::Review
        };
        let matches = self
            .board
            .rules
            .iter()
            .filter(|r| r.trigger == kind && !r.paused && r.steps[0].folder == s.cwd)
            .cloned()
            .collect::<Vec<_>>();
        if matches.is_empty() {
            return;
        }
        let snapshot = j.snapshot();
        let data = snapshot
            .items
            .iter()
            .filter(|i| {
                i.turn_id.as_deref() == Some(turn)
                    && (if kind == Trigger::Review {
                        i.kind == Kind::Diff
                    } else {
                        matches!(i.kind, Kind::Error | Kind::ToolResult)
                    })
            })
            .map(|i| format!("{} {}", i.text, i.meta))
            .collect::<Vec<_>>()
            .join("\n");
        if kind == Trigger::Review && data.trim().is_empty() {
            return;
        }
        for r in matches {
            if !r.filter.is_empty() && !data.contains(&r.filter) {
                continue;
            }
            let tag = digest(&format!("{}:{}:{turn}", r.id, s.id));
            if self.remember(tag) {
                self.enqueue(&r, format!("{} / {turn}", s.id), clip(&data, 12000), false);
            }
        }
    }
    pub(super) fn observe(&mut self, j: &Journal, events: &[Event], enabled: bool) {
        for event in events.iter().filter(|e| e.event == "turn.done") {
            let outcome = event.data["outcome"].as_str().unwrap_or_default();
            if enabled && let Some(turn) = event.data["turn_id"].as_str() {
                self.observe_turn(j, turn, outcome)
            }
            let key = &j.info.summary.id;
            for t in &mut self.board.tasks {
                for run in &mut t.runs {
                    if &run.session != key || !matches!(run.state, Phase::Running | Phase::Waiting)
                    {
                        continue;
                    }
                    run.state = match outcome {
                        "completed" => Phase::Done,
                        "failed" => Phase::Failed,
                        _ => Phase::Cancelled,
                    };
                    run.result = summary(j, &t.title);
                    self.dirty = true;
                }
            }
        }
    }
    fn enqueue(&mut self, r: &Rule, source: String, context: String, force: bool) -> bool {
        if r.steps.iter().any(|s| self.paused.contains(&s.bot)) {
            return false;
        }
        let busy = !r.id.is_empty()
            && self
                .board
                .tasks
                .iter()
                .any(|t| t.rule == r.id && t.state().active());
        if self
            .board
            .tasks
            .iter()
            .filter(|t| t.state().active())
            .count()
            >= 48
        {
            return false;
        }
        if self.board.tasks.len() > 256 {
            return false;
        }
        let skip = busy && !r.queue && !force;
        let runs = r
            .steps
            .iter()
            .map(|step| Run {
                step: step.clone(),
                state: if skip { Phase::Skipped } else { Phase::Pending },
                ..Default::default()
            })
            .collect();
        self.board.tasks.insert(
            0,
            Task {
                id: id(),
                at: now(),
                rule: r.id.clone(),
                title: r.name.clone(),
                source,
                context,
                runs,
                notify: r.notify || r.trigger == Trigger::Patrol,
                outbound: r.outbound,
                notes: if skip {
                    vec!["Previous run still active".into()]
                } else {
                    vec![]
                },
                ..Default::default()
            },
        );
        self.dirty = true;
        true
    }
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.into()
    } else {
        format!(
            "{}…",
            &s[..(0..=n).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0)]
        )
    }
}
fn summary(j: &Journal, title: &str) -> String {
    j.snapshot()
        .items
        .iter()
        .rev()
        .find(|i| matches!(i.kind, Kind::Assistant | Kind::Error) && !i.text.is_empty())
        .map(|i| clip(&i.text, if title == "/automation" { 16384 } else { 2048 }))
        .unwrap_or_default()
}

impl Engine {
    pub(super) fn remove_automation_owner(&mut self, bot: &str) -> Checked<()> {
        let rules = &mut self.work.board.rules;
        let removed = rules
            .iter()
            .filter(|r| r.steps.iter().any(|s| s.bot == bot))
            .map(|r| r.id.clone())
            .collect::<HashSet<_>>();
        if !removed.is_empty() {
            rules.retain(|r| {
                !(removed.contains(&r.id)
                    || r.trigger == Trigger::Finished && removed.contains(&r.filter))
            });
            self.work.dirty = true;
            self.flush_board()?;
        }
        Ok(())
    }
    fn flush_board(&mut self) -> Checked<()> {
        if self.work.dirty {
            self.work.board.revision += 1;
            self.work.persist()?;
            self.work.dirty = false;
            let bytes = event_bytes(&Event {
                event: "work.changed".into(),
                data: json!({}),
            });
            self.clients
                .retain(|_, c| !c.watch || c.out.try_send(bytes.clone()).is_ok());
        }
        Ok(())
    }
    pub(super) fn work_action(&mut self, action: Action) -> Reply {
        if !matches!(action, Action::List) {
            if !self.bots_enabled {
                return Err(invalid("Bots disabled on this host"));
            }
            let before = self.work.board.clone();
            let dirty = self.work.dirty;
            if let Err(e) = self.update_work(action).and_then(|_| self.flush_board()) {
                self.work.board = before;
                self.work.dirty = dirty;
                return Err(e);
            }
        }
        Ok(json!(self.work.board))
    }
    fn verify_step(&self, step: &Step) -> Checked<()> {
        let b = self
            .bots
            .iter()
            .find(|b| b.id == step.bot)
            .ok_or_else(|| invalid("Unknown bot"))?;
        if !b.folder.is_empty() && step.folder != b.folder {
            return Err(invalid("Bot belongs to a different project"));
        }
        if !Path::new(&step.folder).is_absolute()
            || step.folder.len() > 4096
            || !Path::new(&step.folder).is_dir()
            || step.prompt.trim().is_empty()
            || step.prompt.len() > 8192
            || step.prompt.contains('\0')
        {
            return Err(invalid("Check project and task instructions"));
        }
        if step.mode == Mode::Read
            && b.provider != "fake"
            && !capabilities(&b.provider, self.holder_steer)
                .permission_modes
                .iter()
                .any(|p| p == "read-only")
        {
            return Err(invalid("Selected provider does not support read-only runs"));
        }
        Ok(())
    }
    fn update_work(&mut self, action: Action) -> Checked<()> {
        let rev = self.work.board.revision;
        let conflict = || invalid("Tasks changed. Refresh before saving.");
        self.work.dirty = true;
        match action {
            Action::List => (),
            Action::Save { revision, mut rule } => {
                if rev != revision {
                    return Err(conflict());
                }
                if rule.trigger == Trigger::File
                    && (rule.filter.trim().is_empty()
                        || Path::new(&rule.filter)
                            .components()
                            .any(|v| !matches!(v, std::path::Component::Normal(_))))
                {
                    return Err(invalid("Specify one relative file path"));
                }
                if rule.trigger == Trigger::Manual && !rule.id.is_empty() {
                    return Err(invalid("Invalid manual plan"));
                }
                if serde_json::to_vec(&rule.steps).map_or(true, |v| v.len() > 32768) {
                    return Err(invalid("Plan too large"));
                }
                if rule.steps.is_empty()
                    || rule.steps.len() > 12
                    || rule.name.trim().is_empty()
                    || rule.name.len() > 180
                    || rule.filter.len() > 256
                    || rule.schedule.len() > 200
                    || rule.zone.len() > 100
                {
                    return Err(invalid("Invalid automation name, schedule or step count"));
                }
                for (i, step) in rule.steps.iter().enumerate() {
                    self.verify_step(step)?;
                    if step.include_edits
                        && (step.mode != Mode::Isolate || rule.trigger != Trigger::Manual)
                    {
                        return Err(invalid(
                            "Only isolated manual steps can include uncommitted edits",
                        ));
                    }
                    if step.after.len() > i
                        || step
                            .after
                            .iter()
                            .enumerate()
                            .any(|(k, n)| *n >= i || step.after[..k].contains(n))
                    {
                        return Err(invalid("Invalid step dependency"));
                    }
                    if matches!(
                        rule.trigger,
                        Trigger::Patrol
                            | Trigger::Webhook
                            | Trigger::Review
                            | Trigger::Failure
                            | Trigger::File
                            | Trigger::Reconnect
                    ) && step.mode != Mode::Read
                    {
                        return Err(invalid(
                            "Inspection and external events require read-only access",
                        ));
                    }
                }
                let mut ancestors = vec![HashSet::new(); rule.steps.len()];
                for (i, step) in rule.steps.iter().enumerate() {
                    let mut prior = HashSet::new();
                    for &j in &step.after {
                        prior.insert(j);
                        prior.extend(&ancestors[j]);
                    }
                    if step.mode == Mode::Current
                        && rule.steps[..i].iter().enumerate().any(|(j, other)| {
                            other.folder == step.folder
                                && other.mode == Mode::Current
                                && !prior.contains(&j)
                        })
                    {
                        return Err(invalid(
                            "Use isolated worktrees or sequence edits to the same folder",
                        ));
                    }
                    ancestors[i] = prior;
                }
                if !rule.paused
                    && ((rule.trigger == Trigger::Webhook && !self.work.board.inbound)
                        || (rule.outbound && !self.work.board.outbound))
                {
                    return Err(invalid(
                        "Configure webhooks.json on the execution host first",
                    ));
                }
                if rule.trigger == Trigger::Finished
                    && !rule.id.is_empty()
                    && self
                        .work
                        .board
                        .rules
                        .iter()
                        .any(|r| r.filter == rule.id && r.trigger == Trigger::Finished)
                {
                    return Err(invalid("Remove dependent rules first"));
                }
                if rule.trigger == Trigger::Finished
                    && !self
                        .work
                        .board
                        .rules
                        .iter()
                        .any(|r| r.id == rule.filter && r.trigger != Trigger::Finished)
                {
                    return Err(invalid(
                        "Choose a source automation. Nested completion triggers are disabled.",
                    ));
                }
                rule.baseline.clear();
                rule.next = if rule.paused {
                    None
                } else {
                    rule.next_after(now()).map_err(invalid)?
                };
                if rule.timed() && !rule.paused && rule.next.is_none() {
                    return Err(invalid("Choose a future time"));
                }
                if rule.trigger == Trigger::Manual {
                    if !self.bots_enabled
                        || !self
                            .work
                            .enqueue(&rule, "Manual".into(), String::new(), true)
                    {
                        return Err(invalid("Bots disabled or queue full"));
                    }
                } else if rule.id.is_empty() {
                    if self.work.board.rules.len() >= 64 {
                        return Err(invalid("Automation limit reached"));
                    }
                    self.work.poll = 0;
                    rule.id = id();
                    self.work.board.rules.push(rule)
                } else {
                    let old = self
                        .work
                        .board
                        .rules
                        .iter_mut()
                        .find(|r| r.id == rule.id)
                        .ok_or_else(conflict)?;
                    if old.steps == rule.steps
                        && old.trigger == rule.trigger
                        && old.filter == rule.filter
                    {
                        rule.baseline = old.baseline.clone();
                    }
                    *old = rule;
                }
                if serde_json::to_vec(&self.work.board.rules)
                    .map_or(true, |v| v.len() > MAX_FRAME / 6)
                {
                    return Err(invalid("Too many automation definitions"));
                }
            }
            Action::Delete { revision, id } => {
                if rev != revision {
                    return Err(conflict());
                }
                if self
                    .work
                    .board
                    .rules
                    .iter()
                    .any(|r| r.trigger == Trigger::Finished && r.filter == id)
                {
                    return Err(invalid("Remove dependent rules first"));
                }
                self.work.board.rules.retain(|r| r.id != id);
            }
            Action::Run { revision, id } => {
                if rev != revision {
                    return Err(conflict());
                }
                let r = self
                    .work
                    .board
                    .rules
                    .iter()
                    .find(|r| r.id == id)
                    .cloned()
                    .ok_or_else(conflict)?;
                if !self.bots_enabled
                    || !self.work.enqueue(&r, "Manual".into(), String::new(), true)
                {
                    return Err(invalid("Bots disabled or queue full"));
                }
            }
            Action::Adopt { session } => {
                if self.work.board.tasks.iter().any(|t| {
                    t.runs
                        .iter()
                        .any(|r| r.session == session || r.previous.contains(&session))
                }) {
                    return Ok(());
                }
                let j = self.sessions.get(&session).ok_or_else(conflict)?;
                let s = &j.info.summary;
                let bot = s
                    .bot_id
                    .clone()
                    .filter(|_| !s.bot_home)
                    .ok_or_else(|| invalid("Choose a separate bot session"))?;
                let prompt = j
                    .snapshot()
                    .items
                    .iter()
                    .rev()
                    .find(|i| i.kind == Kind::User)
                    .map(|i| clip(&i.text, 4096))
                    .ok_or_else(|| invalid("No recent request"))?;
                let step = Step {
                    bot,
                    folder: s.cwd.clone(),
                    prompt,
                    mode: if s.settings.permission_mode.as_deref() == Some("read-only") {
                        Mode::Read
                    } else {
                        Mode::Current
                    },
                    ..Default::default()
                };
                let run = Run {
                    step,
                    session,
                    cwd: s.cwd.clone(),
                    state: Phase::Running,
                    ..Default::default()
                };
                self.work.board.tasks.insert(
                    0,
                    Task {
                        id: id(),
                        title: s.title.clone().unwrap_or_default(),
                        source: "Chat".into(),
                        at: now(),
                        runs: vec![run],
                        ..Default::default()
                    },
                );
            }
            Action::Update {
                revision,
                id,
                change,
            } => {
                if rev != revision {
                    return Err(conflict());
                }
                let index = self
                    .work
                    .board
                    .tasks
                    .iter()
                    .position(|t| t.id == id)
                    .ok_or_else(conflict)?;
                let mut task = self.work.board.tasks[index].clone();
                match change {
                    Change::Dismiss => task.attention = false,
                    Change::Restore if task.reported => task.attention = true,
                    Change::Restore => return Err(conflict()),
                    Change::Pause => task.paused = true,
                    Change::Resume => task.paused = false,
                    Change::Cancel => {
                        for r in &mut task.runs {
                            if r.state == Phase::Preparing {
                                return Err(invalid("Wait for workspace setup"));
                            }
                            if matches!(r.state, Phase::Running | Phase::Waiting) {
                                return Err(invalid(
                                    "Stop active sessions before cancelling the plan",
                                ));
                            }
                            if r.state == Phase::Pending || r.handoff {
                                r.handoff = false;
                                r.state = Phase::Cancelled
                            }
                        }
                        task.paused = false;
                    }
                    Change::RepairStep {
                        index: origin,
                        also,
                        bot,
                        prompt,
                        include_edits,
                    } => {
                        let context = task.repair_context(origin, &also).ok_or_else(conflict)?;
                        let folder = task.runs[origin].step.folder.clone();
                        let step = Step {
                            bot,
                            folder,
                            prompt,
                            include_edits,
                            mode: Mode::Isolate,
                            ..Default::default()
                        };
                        self.verify_step(&step)?;
                        let r = Rule {
                            name: task.title.clone(),
                            steps: vec![step],
                            notify: true,
                            ..Default::default()
                        };

                        if !self.work.enqueue(&r, task.id.clone(), context, true) {
                            return Err(invalid("Queue full"));
                        }
                        self.work.board.tasks[index + 1].attention = false;
                        return Ok(());
                    }
                    Change::Retry(i) => {
                        let run = task.runs.get_mut(i).ok_or_else(conflict)?;
                        if !matches!(run.state, Phase::Failed | Phase::Cancelled | Phase::Skipped) {
                            return Err(invalid("Step is not retryable"));
                        }
                        restart(run);
                        task.reported = false;
                        task.attention = false;
                    }
                    Change::Transfer {
                        index: i,
                        bot,
                        note,
                    } => {
                        let run = task.runs.get_mut(i).ok_or_else(conflict)?;
                        if matches!(
                            run.state,
                            Phase::Preparing | Phase::Running | Phase::Waiting
                        ) || note.len() > 2048
                            || task.notes.len() >= 32
                        {
                            return Err(invalid(
                                "Wait for the current turn to finish or check handoff limits",
                            ));
                        }
                        if !run.session.is_empty()
                            && self.sessions.get(&run.session).is_some_and(|j| {
                                matches!(j.info.summary.status, Status::Working | Status::Blocked)
                            })
                        {
                            return Err(invalid("The session is still active"));
                        }
                        let old = run.step.bot.clone();
                        run.step.bot = bot;
                        if !run.step.bot.is_empty() {
                            self.verify_step(&run.step)?;
                        }
                        let label = |key: &str| {
                            self.bots
                                .iter()
                                .find(|b| b.id == key)
                                .map(|b| b.name.as_str())
                                .unwrap_or("Me")
                        };
                        task.notes.push(format!(
                            "{} → {} · {note}",
                            label(&old),
                            label(&run.step.bot)
                        ));
                        task.paused = run.step.bot.is_empty();
                        if task.paused {
                            run.handoff = false;
                        }
                        if !task.paused && run.state != Phase::Pending {
                            if task.dependent_started(i) {
                                return Err(invalid("A dependent step has started"));
                            }
                            task.runs[i].handoff = true;
                            task.reported = false;
                            task.attention = false;
                        }
                    }
                }
                self.work.board.tasks[index] = task;
            }
        }
        Ok(())
    }
}
fn restart(run: &mut Run) {
    if !run.session.is_empty() {
        run.previous.push(std::mem::take(&mut run.session))
    }
    run.state = Phase::Pending;
    run.handoff = false;
}
