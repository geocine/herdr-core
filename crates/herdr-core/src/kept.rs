//! Lost kept terminals stay live without a holder until recovery starts.
use crate::holder_proto as proto;
use crate::runtime::{Core, now_ms};
use crate::terminals::{KEEP_RETRY_MS, Terminal};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Kept terminals whose programs end within this of each other (by themselves, not
/// killed) were swept away together: they come back instead of finishing.
pub(crate) const SWEEP_WINDOW: Duration = Duration::from_millis(1500);

impl Terminal {
    pub(crate) fn schedule_restart(&mut self, now: u64) {
        let stable = self.program_started_ms.is_some_and(|at| now.saturating_sub(at) >= 10_000);
        self.restart_delay_ms = if stable {
            KEEP_RETRY_MS
        } else {
            match self.restart_delay_ms {
                0 => KEEP_RETRY_MS,
                KEEP_RETRY_MS => 3000,
                3000 => 6000,
                6000 => 12_000,
                12_000 => 30_000,
                _ => 60_000,
            }
        };
        self.restart_after_ms = now + self.restart_delay_ms;
        self.program_started_ms = None;
    }
}

/// Under what the lost program left on screen, so it isn't taken for something still running.
// geocine: screens come back through `revive::keep_restored`; upstream's divider stays unused.
#[allow(dead_code)]
const RESTORED: &[u8] = b"\x1b[0m\r\n\x1b[2m-- the program above ended; this is a new shell --\x1b[0m\r\n";
#[allow(dead_code)]
const RESUMING: &[u8] = b"\x1b[0m\r\n\x1b[2m-- the program above ended; starting it again --\x1b[0m\r\n";

/// What a lost terminal comes back running, and where: the command its program said
/// resumes it (OSC 7577, its own word: `reported`, as prepared, with its launch file),
/// else a known agent's resume mode inside the shell (`revive`), else the shell.
fn comeback<F>(
    reported: Option<(F, Vec<String>, String)>,
    revive: Option<&[String]>,
    shell: &[String],
    cwd: String,
) -> (Option<F>, Vec<String>, String) {
    match reported {
        Some((file, argv, cwd)) => (Some(file), argv, cwd),
        None => (None, revive.and_then(|cmd| crate::revive::launch(shell, cmd)).unwrap_or_else(|| shell.to_vec()), cwd),
    }
}

impl Core {
    /// Judges kept terminals' own exits once they settle (`finish` queues them).
    pub(crate) async fn settle_exits(self: Arc<Self>) {
        loop {
            self.settle_due.notified().await;
            loop {
                let wait = {
                    let mut st = self.lock();
                    self.judge_exits(&mut st, Instant::now())
                };
                match wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => break,
                }
            }
        }
    }

    /// Finishes the queued exits whose run has settled: a run is exits each within
    /// `SWEEP_WINDOW` of the one before, settled once none came for a window. Two or
    /// more in a run were swept away (an installer, a session closing every console):
    /// they come back like after a reboot, agents resumed. One alone finished as usual.
    /// Returns how long until the next run can be judged.
    pub(crate) fn judge_exits(&self, st: &mut crate::runtime::State, now: Instant) -> Option<Duration> {
        loop {
            if st.settling.is_empty() {
                return None;
            }
            st.settling.sort_by_key(|(_, _, at)| *at);
            let mut n = 1;
            while n < st.settling.len() && st.settling[n].2.duration_since(st.settling[n - 1].2) <= SWEEP_WINDOW {
                n += 1;
            }
            let quiet = now.saturating_duration_since(st.settling[n - 1].2);
            if quiet < SWEEP_WINDOW {
                return Some(SWEEP_WINDOW - quiet);
            }
            let run: Vec<_> = st.settling.drain(..n).collect();
            let swept = run.len() >= 2;
            for (id, exit, _) in run {
                let reason = crate::runtime::finish_reason(
                    st.killing.contains(&id),
                    st.stopping,
                    crate::platform::host_shutdown_in_progress(),
                );
                let reason = if reason == "exited" && swept { "swept" } else { reason };
                if reason == "swept" {
                    eprintln!("core: {} ended with others at once: kept, it comes back", crate::terminals::address(id));
                }
                self.record_finish(st, id, exit, reason);
            }
            self.save(st);
            self.changed.notify_waiters();
        }
    }

    /// Saves each kept terminal's screen every 30 s when it printed since (in a pause), so
    /// one lost with its machine (a reboot) comes back with its history.
    pub(crate) async fn keep_screens(self: Arc<Self>) {
        let mut saved: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let due: Vec<(u32, u64, Vec<u8>)> = {
                let st = self.lock();
                saved.retain(|id, _| st.screens.contains_key(id));
                st.screens
                    .iter()
                    .filter(|(id, _)| st.reg.terminals.get(id).is_some_and(|t| t.keep && t.is_live()))
                    // Between bursts only: a printing agent is never held up, and is saved when it pauses.
                    .filter(|(id, _)| {
                        st.last_output.get(id).is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(2))
                    })
                    .filter_map(|(id, screen)| {
                        let seq = st.output_seq.get(id).copied().unwrap_or(0);
                        (saved.get(id) != Some(&seq)).then(|| screen.snapshot().map(|snap| (*id, seq, snap))).flatten()
                    })
                    .collect()
            };
            for (id, seq, snap) in due {
                // Written aside, then moved in only while the terminal still runs here:
                // a finished one's final screen (saved under the lock) is never replaced.
                let path = self.snapshot_path(id);
                let aside = path.with_extension("kept");
                if std::fs::create_dir_all(path.parent().expect("screens dir")).is_err()
                    || std::fs::write(&aside, &snap).is_err()
                {
                    continue;
                }
                let st = self.lock();
                if st.screens.contains_key(&id) && std::fs::rename(&aside, &path).is_ok() {
                    saved.insert(id, seq);
                } else {
                    let _ = std::fs::remove_file(&aside);
                }
            }
        }
    }

    pub(crate) fn spawn_failed(&self, st: &mut crate::runtime::State, id: u32) {
        let t = st.reg.terminals.get_mut(&id).expect("failed spawn");
        if let Some(resume) = t.resume.take() {
            crate::resume::remove_launch(&self.paths.state, resume.launch.as_deref());
        }
        t.holder = None;
        t.pid = None;
        if st.killing.contains(&id) || !t.keep || t.reason.as_deref().is_none_or(|r| r == "spawn_pending") {
            let reason = t.reason.clone().filter(|r| r != "spawn_pending").unwrap_or_else(|| "holder_lost".into());
            self.record_finish(st, id, proto::Exit { code: None, signal: None }, &reason);
        } else {
            t.schedule_restart(now_ms());
        }
        self.save(st);
        self.changed.notify_waiters();
    }

    pub(crate) async fn recover_kept(self: Arc<Self>, startup: bool) {
        let pending = self.lock().reg.terminals.values().any(|t| t.is_live() && t.keep && t.holder.is_none());
        if !pending || crate::platform::host_shutdown_in_progress() {
            return;
        }
        if self.sweeps.load(Ordering::SeqCst) != 0 || self.lock().stopping || self.restart.load(Ordering::SeqCst) {
            return;
        }
        if let Err(e) = self.ensure_holder().await {
            let _ = writeln!(io::stderr(), "core: kept terminals waiting for a holder: {e}");
            return;
        }
        let config = crate::config::load(&self.paths.config);
        let resume_agents = config.as_ref().is_ok_and(|c| c.resume_agents());
        let shell = match config.and_then(|settings| settings.shell()) {
            Ok(shell) => shell,
            Err(e) => {
                let _ = writeln!(io::stderr(), "core: kept terminals waiting for a shell: {}", e.message);
                return;
            }
        };
        let base_env = crate::platform::program_env().await;
        let mut st = self.lock();
        if st.stopping
            || self.restart.load(Ordering::SeqCst)
            || self.sweeps.load(Ordering::SeqCst) != 0
            || crate::platform::host_shutdown_in_progress()
        {
            return;
        }
        let ids: Vec<u32> = st
            .reg
            .terminals
            .values()
            .filter(|t| t.is_live() && t.keep && t.holder.is_none() && (startup || t.restart_after_ms <= now_ms()))
            .map(|t| t.id())
            .collect();
        // What each comes back in, never two on one conversation: not with each
        // other, nor with one still running.
        let running: Vec<(String, Option<Vec<String>>)> = st
            .reg
            .terminals
            .values()
            .filter(|t| t.is_live() && t.holder.is_some() && !ids.contains(&t.id()))
            .map(|t| (t.last_cwd.clone().unwrap_or_else(|| t.cwd.clone()), t.revive.clone()))
            .collect();
        let mut plan: Vec<(String, Option<Vec<String>>)> = running.clone();
        plan.extend(ids.iter().map(|id| {
            let t = &st.reg.terminals[id];
            (t.last_cwd.clone().unwrap_or_else(|| t.cwd.clone()), t.revive.clone().filter(|_| resume_agents))
        }));
        crate::revive::distinct(&mut plan);
        let plan = plan.split_off(running.len());
        for (id, (_, revive)) in ids.into_iter().zip(plan) {
            let Some(holder) = st.current() else { break };
            let instance = holder.instance.clone();
            let t = st.reg.terminals.get_mut(&id).expect("pending");
            let env = crate::api::child_env(base_env.clone(), t.restart_env.clone());
            t.identity = crate::api::terminal_identity(&env);
            let cwd = t
                .last_cwd
                .as_ref()
                .filter(|p| std::path::Path::new(p).is_dir())
                .or_else(|| std::path::Path::new(&t.cwd).is_dir().then_some(&t.cwd))
                .cloned()
                .unwrap_or_else(|| {
                    env.get("HOME").or_else(|| env.get("USERPROFILE")).cloned().unwrap_or_else(|| "/".into())
                });
            let mut resume = crate::resume::Resume::new(&self.paths.state);
            let attempt = t
                .resume
                .take()
                .filter(|_| resume.is_some())
                .and_then(|old| old.prepare(&self.paths.state, id, &shell, &cwd));
            let (launch, argv, cwd) = comeback(attempt, revive.as_deref(), &shell, cwd);
            let resuming = launch.is_some();
            let (env, scope) = crate::api::terminal_env(&self, id, &cwd, env, resume.as_ref());
            if let Some(resume) = &mut resume {
                resume.rearmed = resuming;
                resume.launch = launch;
            }
            t.resume = resume;
            t.scope = Some(scope);
            t.holder = Some(instance);
            // A lost agent stays the one to revive until the watcher sees it again (or the grace
            // runs out): lost again right away, it comes back the same.
            t.revive = revive;
            t.revive_gone_ms = None;
            t.argv = if resuming { shell.clone() } else { argv.clone() };
            t.cwd = cwd.clone();
            t.template = None;
            t.reported = false;
            if !resuming {
                t.afar.clear();
            }
            t.title.clear();
            t.full_screen = false;
            t.win32_input = false;
            t.printed = 0;
            t.screen = "exact".into();
            t.submit = None;
            t.stop = None;
            t.paste_gap_ms = None;
            let spawn = proto::Spawn { argv, env, cwd, cols: t.cols, rows: t.rows };
            // The screen as it was last saved (scrollback and all), marked, else a fresh one.
            let saved = std::fs::read(self.snapshot_path(id))
                .ok()
                .and_then(|bytes| ghostty_vt::Terminal::restore(&bytes, self.history_bytes()));
            let t = st.reg.terminals.get_mut(&id).expect("pending");
            let mut screen = match saved {
                Some(mut screen) => {
                    screen.resize(t.cols, t.rows);
                    crate::revive::keep_restored(&mut screen, t.rows);
                    t.screen = "inexact".into();
                    screen
                }
                None => ghostty_vt::Terminal::new(t.cols, t.rows, self.history_bytes()),
            };
            screen.set_xtversion(&t.identity);
            st.screens.insert(id, screen);
            if !resuming {
                st.afar_notes.remove(&id);
            }
            // Claim and queue the snapshot before sending: a slow holder never gets a second spawn.
            // If a crash leaves the spawn unrecorded, the next start kills it.
            self.save(&st);
            if let Some(link) = st.link(id) {
                link.send(&proto::json_frame(proto::SPAWN, id, &spawn));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::terminals::{NewTerminal, Registry};

    #[test]
    fn a_reported_resume_wins_over_a_known_agent_which_wins_over_the_shell() {
        let s = |v: &[&str]| v.iter().map(|w| w.to_string()).collect::<Vec<String>>();
        let shell = s(&["bash", "-l"]);
        let claude = s(&["claude", "--resume", "8d3c9a1e-0000-4000-8000-000000000001"]);
        let reported = || Some(("launch-1", s(&["pi", "--session", "x"]), "/pi".to_owned()));
        // Both: the program's own word, in its folder, never the two at once.
        let (launch, argv, cwd) = super::comeback(reported(), Some(&claude), &shell, "/w".into());
        assert_eq!(
            (launch, argv.as_slice(), cwd.as_str()),
            (Some("launch-1"), &s(&["pi", "--session", "x"])[..], "/pi")
        );
        // Only a known agent: its resume mode inside the shell.
        let (launch, argv, cwd) = super::comeback(None::<(&str, _, _)>, Some(&claude), &shell, "/w".into());
        assert_eq!((launch, cwd.as_str()), (None, "/w"));
        assert_eq!(argv, crate::revive::launch(&shell, &claude).unwrap());
        assert!(argv.iter().any(|w| w.contains("claude")), "{argv:?}");
        // Neither: the shell.
        let (launch, argv, _) = super::comeback(None::<(&str, _, _)>, None, &shell, "/w".into());
        assert_eq!((launch, argv), (None, shell));
    }

    #[test]
    fn retries_back_off_forever_and_reset_only_after_a_stable_program() {
        let mut reg = Registry::default();
        let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        for delay in [1500, 3000, 6000, 12_000, 30_000, 60_000, 60_000] {
            t.schedule_restart(100_000);
            assert_eq!(t.restart_delay_ms, delay);
            assert_eq!(t.restart_after_ms, 100_000 + delay);
        }
        t.program_started_ms = Some(90_001);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 60_000, "a short-lived program does not reset retries");
        t.program_started_ms = Some(90_000);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 1500);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 3000);
        assert!(t.is_live());
    }
}
