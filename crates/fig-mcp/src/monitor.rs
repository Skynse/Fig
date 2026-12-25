//! What the server tells the window about itself: which agents are connected, which tool one is running, and what
//! the last one was. The window shows it in its title bar, and only while an agent is connected.

use std::sync::{Arc, Mutex};

use fig_api::{ExtensionStatus, FigApi, Light};

const EXTENSION: &str = "mcp";

pub struct Monitor {
    api: Arc<dyn FigApi>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    url: Option<String>,
    /// Agents connected: (session number, who).
    sessions: Vec<(u64, String)>,
    /// Tool calls in progress: (call number, who, tool).
    running: Vec<(u64, String, String)>,
    /// Numbers handed to sessions and calls.
    next: u64,
    last: Option<String>,
}

impl Monitor {
    pub fn new(api: Arc<dyn FigApi>) -> Arc<Monitor> {
        Arc::new(Monitor { api, state: Mutex::new(State::default()) })
    }

    pub fn serving(&self, url: String) {
        self.change(|s| s.url = Some(url));
    }

    /// A session with an agent; it counts as connected from `Session::connected` until it drops.
    pub fn session(self: &Arc<Self>) -> Session {
        let mut n = 0;
        self.change(|s| n = s.number());
        Session { monitor: self.clone(), n, who: Mutex::new(None) }
    }

    /// A tool call starting; it counts as finished when the guard drops.
    pub fn begin(self: &Arc<Self>, who: String, tool: String) -> Running {
        let mut n = 0;
        self.change(|s| {
            n = s.number();
            s.running.push((n, who, tool));
        });
        Running { monitor: self.clone(), n }
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        let status = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut s);
            s.status()
        };
        match status {
            Some(status) => self.api.show_status(status),
            None => self.api.hide_status(EXTENSION),
        }
    }
}

/// One agent's session: the server makes one for each, and drops it when the agent disconnects (or goes quiet long
/// enough for the session to expire).
pub struct Session {
    monitor: Arc<Monitor>,
    n: u64,
    who: Mutex<Option<String>>,
}

impl Session {
    /// The agent finished connecting, calling itself `who`.
    pub fn connected(&self, who: String) {
        *self.who.lock().unwrap_or_else(|e| e.into_inner()) = Some(who.clone());
        let n = self.n;
        self.monitor.change(|s| {
            s.sessions.retain(|(m, _)| *m != n);
            s.sessions.push((n, who));
        });
    }

    pub fn who(&self) -> String {
        self.who.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| "An agent".into())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let n = self.n;
        self.monitor.change(|s| s.sessions.retain(|(m, _)| *m != n));
    }
}

pub struct Running {
    monitor: Arc<Monitor>,
    n: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        let n = self.n;
        self.monitor.change(|s| {
            if let Some(i) = s.running.iter().position(|r| r.0 == n) {
                let (_, who, tool) = s.running.remove(i);
                s.last = Some(format!("{who} ran {tool}"));
            }
        });
    }
}

impl State {
    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Nothing while no agent is connected.
    fn status(&self) -> Option<ExtensionStatus> {
        if self.sessions.is_empty() && self.running.is_empty() {
            return None;
        }
        let mut who: Vec<&str> = self.sessions.iter().map(|(_, w)| w.as_str()).collect();
        who.sort_unstable();
        who.dedup();
        let mut detail =
            if who.is_empty() { "An agent is connected".to_string() } else { format!("Connected: {}", who.join(", ")) };
        if let Some(url) = &self.url {
            detail += &format!(" at {url}");
        }
        if let Some((_, who, tool)) = self.running.last() {
            detail += &format!("\n{who} is running {tool}");
        } else if let Some(last) = &self.last {
            detail += &format!("\nLast: {last}");
        }
        let light = if self.running.is_empty() { Light::Ready } else { Light::Busy };
        Some(ExtensionStatus { extension: EXTENSION, light, label: "MCP".into(), detail })
    }
}
