//! Only count live connections, never aggregate a host twice. No automatic
//! SSH logins are performed for saved aliases.
use super::*;
use helmr_protocol::workspace::Activity;

impl Engine {
    pub(super) fn activity(&self) -> Activity {
        let mut a = Activity::default();
        for j in self.sessions.values() {
            match j.info.summary.status {
                Status::Working => a.working += 1,
                Status::Blocked => a.blocked += 1,
                Status::Idle => a.idle += 1,
                Status::Failed => a.failed += 1,
                Status::Closed => {}
            }
        }
        a
    }
    pub(super) fn machines(&self) -> Value {
        let mut active = std::collections::BTreeMap::new();
        active.insert("", self.activity());
        for (host, links) in &self.links {
            if let Some((_, counts)) = links.last() {
                active.insert(host.as_str(), counts.clone());
            }
        }
        json!({"hosts":self.registry.hosts,"revision":self.registry.revision,"activity":active})
    }
    pub(super) fn broadcast_activity(&mut self, local: bool) {
        if local && self.clients.values().any(|c| c.relay) {
            let data = event_bytes(&Event {
                event: "core.activity".into(),
                data: json!(self.activity()),
            });
            self.clients
                .retain(|_, c| !c.relay || c.out.try_send(data.clone()).is_ok());
        }
        if self.clients.values().any(|c| c.machine_watch) {
            let data = event_bytes(&Event {
                event: "machine.changed".into(),
                data: self.machines(),
            });
            self.clients
                .retain(|_, c| !c.machine_watch || c.out.try_send(data.clone()).is_ok());
        }
    }
    pub(super) fn remote_activity(&mut self, host: String, id: String, activity: Option<Activity>) {
        let links = self.links.entry(host.clone()).or_default();
        let old = links.last().map(|(_, a)| a.clone());
        links.retain(|(k, _)| *k != id);
        if let Some(counts) = activity {
            links.push((id, counts));
        }
        let changed = old.as_ref() != links.last().map(|(_, a)| a);
        if links.is_empty() {
            self.links.remove(&host);
        }
        if changed {
            self.broadcast_activity(false);
        }
    }
}
