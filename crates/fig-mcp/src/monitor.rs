//! What the server tells the window about itself: whether agents can reach it, which tool an agent is running, and
//! what the last one was. The window shows it in its title bar.

use std::sync::{Arc, Mutex};

use fig_api::{ExtensionStatus, FigApi, Light};

pub struct Monitor {
    api: Arc<dyn FigApi>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    url: Option<String>,
    failed: Option<String>,
    /// Tool calls in progress: (call number, who, tool).
    running: Vec<(u64, String, String)>,
    calls: u64,
    last: Option<String>,
}

impl Monitor {
    pub fn new(api: Arc<dyn FigApi>) -> Arc<Monitor> {
        Arc::new(Monitor { api, state: Mutex::new(State::default()) })
    }

    pub fn serving(&self, url: String) {
        self.change(|s| s.url = Some(url));
    }

    pub fn failed(&self, why: String) {
        self.change(|s| s.failed = Some(why));
    }

    /// A tool call starting; it counts as finished when the guard drops.
    pub fn begin(self: &Arc<Self>, who: String, tool: String) -> Running {
        let mut n = 0;
        self.change(|s| {
            s.calls += 1;
            n = s.calls;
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
        self.api.show_status(status);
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
    fn status(&self) -> ExtensionStatus {
        let (light, detail) = if let Some(why) = &self.failed {
            (Light::Failed, format!("Agents can't reach Fig: {why}"))
        } else if let Some(url) = &self.url {
            let mut detail = format!("Agents can connect at {url}");
            if let Some((_, who, tool)) = self.running.last() {
                detail += &format!("\n{who} is running {tool}");
            } else if let Some(last) = &self.last {
                detail += &format!("\nLast: {last}");
            } else {
                detail += "\nNo agent has used it yet";
            }
            (if self.running.is_empty() { Light::Ready } else { Light::Busy }, detail)
        } else {
            (Light::Busy, "Starting…".into())
        };
        ExtensionStatus { extension: "mcp", light, label: "MCP".into(), detail }
    }
}
