use super::*;
use anyhow::Context;
use std::time::Duration;

pub(super) struct Limits {
    pub idle_seconds: u64,
    pub max_agents: usize,
    pub memory_bytes: u64,
}

impl Limits {
    pub fn load() -> Result<Self> {
        let idle_seconds = std::env::var("HELMR_IDLE_SECONDS")
            .unwrap_or_else(|_| "900".into())
            .parse()
            .context("invalid HELMR_IDLE_SECONDS")?;
        let max_agents = std::env::var("HELMR_MAX_AGENTS")
            .unwrap_or_else(|_| "32".into())
            .parse()
            .context("invalid HELMR_MAX_AGENTS")?;
        anyhow::ensure!(
            (1..=1024).contains(&max_agents),
            "HELMR_MAX_AGENTS must be 1..1024"
        );
        let memory_bytes = std::env::var("HELMR_AGENT_MEMORY_MIB")
            .unwrap_or_else(|_| "0".into())
            .parse::<u64>()?
            .checked_mul(1024 * 1024)
            .context("invalid HELMR_AGENT_MEMORY_MIB")?;
        Ok(Self {
            memory_bytes,
            idle_seconds,
            max_agents,
        })
    }
}

pub(super) fn can_sleep(j: &Journal) -> bool {
    let s = &j.info.summary;
    s.status == Status::Idle
        && s.active_turn_id.is_none()
        && s.pending_count == 0
        && j.queue.is_empty()
        && j.thread.is_some()
        && j.info.capabilities.resume
}

impl Engine {
    pub(super) fn sleep_agent(&mut self, key: &str) -> Result<()> {
        if self.runtimes.remove(key).is_some() {
            self.sessions.get_mut(key).unwrap().binding = None;
            Control::Release(key.into()).send()?;
        }
        Ok(())
    }

    pub(super) fn sleeping_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|(key, j)| can_sleep(j) && !self.runtimes.contains_key(*key))
            .count()
    }

    // RSS is a soft watermark, not a per-process OS quota. Never evict a
    // working agent or one waiting for a decision to meet either limit.
    pub(super) fn pressure(&self, admitting: bool) -> (Vec<String>, bool) {
        let mut slots = self.runtimes.len() + usize::from(admitting);
        let budget = self.limits.memory_bytes;
        if slots <= self.limits.max_agents && budget == 0 {
            return (vec![], false);
        }
        let mut idle = Vec::new();
        let mut total = 0u64;
        for (key, live) in &self.runtimes {
            let bytes = if budget == 0 {
                0
            } else {
                live.pid.and_then(resident).unwrap_or(0)
            };
            total = total.saturating_add(bytes);
            let j = &self.sessions[key];
            if can_sleep(j) {
                idle.push((j.info.summary.updated_at, key, bytes));
            }
        }
        let over =
            |slots, bytes| slots > self.limits.max_agents || (budget != 0 && bytes >= budget);
        idle.sort_unstable();
        let mut victims = Vec::new();
        for (_, key, bytes) in idle {
            if !over(slots, total) {
                break;
            }
            victims.push(key.clone());
            slots -= 1;
            total = total.saturating_sub(bytes);
        }
        (victims, over(slots, total))
    }

    pub(super) fn arm_reaper(&mut self) {
        if (self.limits.idle_seconds == 0 && self.limits.memory_bytes == 0)
            || self.reaper.is_some()
            || self.runtimes.is_empty()
        {
            return;
        }
        let period = Duration::from_secs(match self.limits.idle_seconds {
            0 => 30,
            ttl => ttl.min(30),
        });
        let tx = self.tx.clone();
        self.reaper = Some(tokio::spawn(async move {
            tokio::time::sleep(period).await;
            let _ = tx.send(EngineMsg::Reap).await;
        }));
    }

    pub(super) fn reap(&mut self) -> Result<()> {
        self.reaper = None;
        let at = now();
        let ttl = self.limits.idle_seconds.saturating_mul(1000);
        let victims = self
            .runtimes
            .keys()
            .filter(|key| {
                let j = &self.sessions[*key];
                ttl > 0 && can_sleep(j) && at.saturating_sub(j.info.summary.updated_at) >= ttl
            })
            .cloned()
            .collect::<Vec<_>>();
        for key in victims {
            self.sleep_agent(&key)?;
        }
        for key in self.pressure(false).0 {
            self.sleep_agent(&key)?;
        }
        self.arm_reaper();
        Ok(())
    }

    // Keep individual sequence numbers and replay events. Subscribers see
    // only a durable batch, and every non-streaming commit also flushes it.
    pub(super) fn defer(&mut self, key: &str, bytes: usize) -> bool {
        if !self.flushing {
            self.flushing = true;
            let tx = self.tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = tx.send(EngineMsg::Flush).await;
            });
        }
        let count = self.pending.entry(key.into()).or_default();
        count.0 += 1;
        count.1 += bytes;
        count.0 < 32 && count.1 < 32 * 1024
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        for key in self.pending.keys().cloned().collect::<Vec<_>>() {
            self.commit(&key, None)?;
        }
        Ok(())
    }

    pub(super) fn deliver(&mut self, event: crate::holder::Event) -> Result<()> {
        let crate::holder::Event {
            session: key,
            generation,
            seq,
            output,
        } = event;
        if let Some(binding) = self.sessions.get_mut(&key).and_then(|j| j.binding.as_mut())
            && binding.generation == generation
            && seq > binding.received
        {
            binding.received = seq;
            self.output(&key, output)?;
            if self.pending.contains_key(&key) {
                return Ok(());
            }
        }
        Control::Ack(key, seq).send()
    }

    pub(super) fn resources(&self) -> Value {
        let mut agents = self
            .runtimes
            .iter()
            .map(|(key, live)| {
                let journal = &self.sessions[key];
                let session = &journal.info.summary;
                json!({
                    "session": key, "provider": session.provider, "status": session.status,
                    "pid": live.pid, "resident_bytes": live.pid.and_then(resident),
                    "updated_at": session.updated_at, "can_sleep": can_sleep(journal)
                })
            })
            .collect::<Vec<_>>();
        agents.sort_by(|a, b| a["session"].as_str().cmp(&b["session"].as_str()));
        json!({
            "agents": agents, "idle_seconds": self.limits.idle_seconds,
            "max_agents": self.limits.max_agents, "agent_memory_bytes": self.limits.memory_bytes,
            "sleeping": self.sleeping_count(), "engine_pid": std::process::id(),
            "holder_pid": self.holder_pid
        })
    }
}

#[cfg(target_os = "macos")]
fn resident(pid: u32) -> Option<u64> {
    let mut task = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: the output buffer has the size and type expected for PROC_PIDTASKINFO.
    unsafe {
        let n = libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTASKINFO,
            0,
            task.as_mut_ptr().cast(),
            size,
        );
        (n == size).then(|| task.assume_init().pti_resident_size)
    }
}

#[cfg(target_os = "linux")]
fn resident(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kb = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?;
    kb.parse::<u64>().ok()?.checked_mul(1024)
}

#[cfg(windows)]
fn resident(pid: u32) -> Option<u64> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    // SAFETY: the handle is closed once and the counter is read only on success.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut counters = std::mem::zeroed::<PROCESS_MEMORY_COUNTERS>();
        let ok = K32GetProcessMemoryInfo(
            handle,
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        );
        CloseHandle(handle);
        (ok != 0).then_some(counters.WorkingSetSize as u64)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn resident(_: u32) -> Option<u64> {
    None
}
