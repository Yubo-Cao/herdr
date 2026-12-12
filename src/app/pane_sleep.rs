use std::{io, time::Duration};

use super::App;
use crate::config::PaneSleepConfig;
use crate::detect::AgentState;
use crate::layout::PaneId;
use crate::pane::sleep::SleepPolicy;
use crate::terminal::TerminalState;

fn sleep_policy(
    config: &PaneSleepConfig,
    terminal: &TerminalState,
    manual: bool,
) -> Option<SleepPolicy> {
    if terminal.state != AgentState::Idle {
        return None;
    }
    let agent = terminal.effective_agent_label()?;
    let automatic = config.enabled
        && terminal.auto_sleep
        && !config
            .exclude_agents
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(agent));
    (automatic || manual).then(|| SleepPolicy {
        agent: agent.to_owned(),
        after: Duration::from_secs(config.sleep_after.max(1)),
        automatic,
        pageout: config.pageout,
    })
}

impl App {
    pub(super) fn pane_sleep_runtime(
        &self,
        pane_id: PaneId,
    ) -> Option<&crate::terminal::TerminalRuntime> {
        let (ws_idx, _) = self.find_pane(pane_id)?;
        self.state
            .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
    }

    pub(super) fn sync_pane_sleep_policies(&mut self) {
        let panes: Vec<_> = self
            .state
            .workspaces
            .iter()
            .flat_map(|ws| ws.tabs.iter())
            .flat_map(|tab| tab.panes.keys().copied())
            .collect();
        for pane in panes {
            self.sync_pane_sleep_policy(pane);
        }
    }

    pub(super) fn sync_pane_sleep_policy(&mut self, pane_id: PaneId) {
        if let Err(err) = self.apply_pane_sleep_policy(pane_id) {
            tracing::warn!(pane = pane_id.raw(), %err, "failed to update pane sleep policy");
        }
    }

    fn apply_pane_sleep_policy(&mut self, pane_id: PaneId) -> io::Result<bool> {
        let Some((_, pane)) = self.find_pane(pane_id) else {
            return Ok(false);
        };
        let policy = self
            .state
            .terminals
            .get(&pane.attached_terminal_id)
            .and_then(|terminal| sleep_policy(&self.pane_sleep_config, terminal, false));
        if let Some(runtime) = self.pane_sleep_runtime(pane_id) {
            runtime.sleep_control().configure(policy)?;
        }
        Ok(self.sync_pane_sleep_projection(pane_id))
    }

    pub(super) fn sync_pane_sleep_projection(&mut self, pane_id: PaneId) -> bool {
        let Some((ws_idx, pane)) = self.find_pane(pane_id) else {
            return false;
        };
        let terminal_id = pane.attached_terminal_id.clone();
        let sleeping = self
            .state
            .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
            .is_some_and(|runtime| runtime.sleep_control().sleeping());
        let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
            return false;
        };
        if terminal.sleeping != sleeping {
            terminal.sleeping = sleeping;
            terminal.revision = terminal.revision.wrapping_add(1);
            self.emit_pane_updated(ws_idx, pane_id);
            return true;
        }
        false
    }

    pub(crate) fn wake_pane(&mut self, pane_id: PaneId) -> io::Result<()> {
        self.pane_sleep_runtime(pane_id)
            .ok_or_else(no_runtime)?
            .sleep_control()
            .wake()?;
        self.sync_pane_sleep_projection(pane_id);
        Ok(())
    }

    pub(crate) fn wake_all_panes(&self) -> io::Result<()> {
        let mut result = Ok(());
        for runtime in self.terminal_runtimes.values() {
            if let Err(err) = runtime.sleep_control().wake() {
                result = Err(err);
            }
        }
        result
    }

    pub(crate) fn sleep_pane(&mut self, pane_id: PaneId) -> io::Result<()> {
        let (_, pane) = self.find_pane(pane_id).ok_or_else(no_runtime)?;
        let terminal = self
            .state
            .terminals
            .get(&pane.attached_terminal_id)
            .ok_or_else(no_runtime)?;
        let policy = sleep_policy(&self.pane_sleep_config, terminal, true)
            .ok_or_else(|| io::Error::other("pane must contain an agent in the idle state"))?;
        let runtime = self.pane_sleep_runtime(pane_id).ok_or_else(no_runtime)?;
        runtime
            .sleep_control()
            .sleep_now(policy, || runtime.input_drained())?;
        self.sync_pane_sleep_projection(pane_id);
        Ok(())
    }

    pub(crate) fn set_pane_auto_sleep(&mut self, pane_id: PaneId, enabled: bool) -> io::Result<()> {
        let (ws_idx, pane) = self.find_pane(pane_id).ok_or_else(no_runtime)?;
        let id = pane.attached_terminal_id.clone();
        let terminal = self.state.terminals.get_mut(&id).ok_or_else(no_runtime)?;
        if terminal.auto_sleep == enabled {
            if !enabled {
                self.apply_pane_sleep_policy(pane_id)?;
            }
            return Ok(());
        }
        let revision = terminal.revision;
        terminal.auto_sleep = enabled;
        terminal.revision = revision.wrapping_add(1);
        match self.apply_pane_sleep_policy(pane_id) {
            Ok(true) => {}
            Ok(false) => self.emit_pane_updated(ws_idx, pane_id),
            Err(err) => {
                if let Some(terminal) = self.state.terminals.get_mut(&id) {
                    terminal.auto_sleep = !enabled;
                    terminal.revision = revision;
                }
                return Err(err);
            }
        }
        self.state.mark_session_dirty();
        Ok(())
    }
}

fn no_runtime() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "pane runtime unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::Agent;

    #[test]
    fn only_idle_identified_agents_are_eligible_and_each_exclusion_disables_auto_sleep() {
        let mut config = PaneSleepConfig::default();
        let mut terminal = TerminalState::new(crate::terminal::TerminalId::alloc(), "/tmp".into());
        terminal.state = AgentState::Idle;
        assert!(sleep_policy(&config, &terminal, true).is_none());
        terminal.detected_agent = Some(Agent::Claude);
        let policy = sleep_policy(&config, &terminal, false).unwrap();
        assert!(policy.automatic);
        assert_eq!(policy.after, Duration::from_secs(900));
        for state in [
            AgentState::Blocked,
            AgentState::Working,
            AgentState::Unknown,
        ] {
            terminal.state = state;
            assert!(sleep_policy(&config, &terminal, true).is_none());
        }
        terminal.state = AgentState::Idle;
        config.enabled = false;
        assert!(sleep_policy(&config, &terminal, false).is_none());
        config.enabled = true;
        config.exclude_agents.push("CLAUDE".into());
        assert!(sleep_policy(&config, &terminal, false).is_none());
        config.exclude_agents.clear();
        terminal.auto_sleep = false;
        assert!(sleep_policy(&config, &terminal, false).is_none());
        assert!(!sleep_policy(&config, &terminal, true).unwrap().automatic);
    }
}
