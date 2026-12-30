/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashSet;
use std::process::Child;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Select};
use ipc_channel::IpcError;
use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::SendError;
use servo_base::id::ScriptEventLoopId;

/// How long a new process may take to connect. The browser waits for it, but slow computers can
/// need a while.
const TIME_TO_START: Duration = Duration::from_secs(60);

/// How long a process may take to end by itself, once it has no open pages.
const TIME_TO_END: Duration = Duration::from_secs(5);

pub enum Process {
    Unsandboxed(Child),
    Sandboxed(u32),
}

impl Process {
    pub(crate) fn pid(&self) -> u32 {
        match self {
            Self::Unsandboxed(child) => child.id(),
            Self::Sandboxed(pid) => *pid,
        }
    }

    /// Gives a new process its content. If that fails, the process is ended.
    pub(crate) fn start<T>(
        mut self,
        server: IpcOneShotServer<IpcSender<T>>,
        content: T,
    ) -> Result<Self, IpcError>
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        let end = Instant::now() + TIME_TO_START;
        let result = server
            .accept_from(self.pid(), || !self.has_failed() && Instant::now() < end)
            .and_then(|(_, sender)| sender.send(content));
        if let Err(error) = result {
            self.wait();
            return Err(error);
        }
        Ok(self)
    }

    /// Whether the process ended before it connected.
    fn has_failed(&mut self) -> bool {
        match self {
            // On Windows this is a launcher, which ends as soon as it has started the real process.
            Self::Unsandboxed(child) => child
                .try_wait()
                .is_ok_and(|end| end.is_some_and(|status| !cfg!(windows) || !status.success())),
            Self::Sandboxed(_) => false,
        }
    }

    fn kill(&mut self) {
        if let Self::Unsandboxed(child) = self {
            let _ = child.kill();
            #[cfg(windows)]
            ipc_channel::broker::end_process(child.id());
        }
    }

    fn wait(&mut self) {
        // A page that has taken over its process can close the channel and stay alive.
        // Without this, the browser would wait for it forever.
        self.kill();
        match self {
            Self::Unsandboxed(child) => {
                let _ = child.wait();
            }
            Self::Sandboxed(_pid) => {
                // TODO: use nix::waitpid() on supported platforms.
                warn!("wait() is not yet implemented for sandboxed processes.");
            }
        }
    }
}

type ProcessReceiver = Receiver<Result<(), SendError>>;

pub(crate) struct ProcessManager {
    /// Processes for service workers don't have an event loop. The last value is when to end a
    /// process that has no open pages.
    processes: Vec<(
        Process,
        ProcessReceiver,
        Option<ScriptEventLoopId>,
        Option<Instant>,
    )>,
}

impl ProcessManager {
    pub fn new() -> Self {
        Self { processes: vec![] }
    }

    pub fn add(
        &mut self,
        receiver: ProcessReceiver,
        process: Process,
        event_loop_id: Option<ScriptEventLoopId>,
    ) {
        debug!("Adding process pid={}", process.pid());
        self.processes
            .push((process, receiver, event_loop_id, None));
    }

    /// Ends the process of an event loop. Its channel closes, so it's removed afterwards.
    pub fn kill(&mut self, event_loop_id: ScriptEventLoopId) {
        for (process, _, id, _) in &mut self.processes {
            if *id == Some(event_loop_id) {
                process.kill();
            }
        }
    }

    /// Gives the processes of all other event loops a few seconds to end by themselves.
    pub fn keep_only(&mut self, used: &HashSet<ScriptEventLoopId>) {
        for (_, _, id, end) in &mut self.processes {
            if id.is_some_and(|id| !used.contains(&id)) {
                end.get_or_insert_with(|| Instant::now() + TIME_TO_END);
            } else {
                *end = None;
            }
        }
    }

    /// Ends the processes whose time is up. Returns their event loops, and when the time of the next
    /// one is up.
    pub fn kill_unused(&mut self) -> (Vec<ScriptEventLoopId>, Option<Instant>) {
        let now = Instant::now();
        let mut killed = vec![];
        for (process, _, id, end) in &mut self.processes {
            if end.is_some_and(|end| end <= now) {
                *end = None;
                process.kill();
                killed.extend(*id);
            }
        }
        let next_end = self.processes.iter().filter_map(|process| process.3).min();
        (killed, next_end)
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for (_, receiver, _, _) in &self.processes {
            select.recv(receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        let (_, receiver, _, _) = &self.processes[index];
        receiver
    }

    /// Returns the event loop that the process was for.
    pub fn remove(&mut self, index: usize) -> Option<ScriptEventLoopId> {
        let (mut process, _, event_loop_id, _) = self.processes.swap_remove(index);
        debug!("Removing process pid={}", process.pid());
        process.wait();
        event_loop_id
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    /// It ends at once, because there is no such option.
    fn process() -> Process {
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--content-process")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Process::Unsandboxed(child)
    }

    #[test]
    fn a_process_that_ends_too_early_does_not_keep_the_browser_waiting() {
        let (server, _name) = IpcOneShotServer::<IpcSender<u8>>::new().unwrap();
        let process = process();
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(process.start(server, 5).is_err()));
        assert_eq!(result.recv_timeout(TIME_TO_START / 2), Ok(true));
    }

    #[test]
    fn only_processes_without_pages_are_ended() {
        let mut processes = ProcessManager::new();
        let id = ScriptEventLoopId::new();
        processes.add(crossbeam_channel::never(), process(), Some(id));
        processes.keep_only(&HashSet::new());
        let (killed, next_end) = processes.kill_unused();
        assert!(killed.is_empty() && next_end.is_some());
        // It got a new page in time.
        processes.keep_only(&HashSet::from([id]));
        assert_eq!(processes.kill_unused(), (vec![], None));

        processes.processes[0].3 = Some(Instant::now());
        assert_eq!(processes.kill_unused(), (vec![id], None));
        processes.remove(0);
    }
}
