/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::{HashMap, HashSet};
use std::process::Child;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Select};
use ipc_channel::IpcError;
use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
use log::{debug, warn};
use rustybrowser_media::sounds::Ending;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::SendError;
use servo_base::id::ScriptEventLoopId;

use crate::process_starts::{PageProcess, ProcessStarts, Purpose};

/// How long a new process may take to connect. Slow computers can need a while.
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
        is_wanted: &dyn Fn() -> bool,
    ) -> Result<Self, IpcError>
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        let end = Instant::now() + TIME_TO_START;
        let result = server
            .accept_from(self.pid(), || {
                is_wanted() && !self.has_failed() && Instant::now() < end
            })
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

    pub(crate) fn kill(&mut self) {
        if let Self::Unsandboxed(child) = self {
            let _ = child.kill();
            #[cfg(windows)]
            ipc_channel::broker::end_process(child.id());
        }
    }

    pub(crate) fn wait(&mut self) {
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

struct Entry {
    process: PageProcess,
    receiver: ProcessReceiver,
    /// Processes for service workers don't have one.
    event_loop_id: Option<ScriptEventLoopId>,
    /// When to end it, because it has no open pages.
    end: Option<Instant>,
    /// Ends its sounds and decoders when it's dropped, also if other processes keep the channels of
    /// this one open.
    ending: Option<Ending>,
}

pub(crate) struct ProcessManager {
    pub(crate) starts: Arc<ProcessStarts>,
    processes: Vec<Entry>,
}

impl ProcessManager {
    pub fn new() -> Self {
        Self {
            starts: Default::default(),
            processes: vec![],
        }
    }

    pub fn add(
        &mut self,
        receiver: ProcessReceiver,
        process: PageProcess,
        event_loop: Option<(ScriptEventLoopId, Ending)>,
    ) {
        let (event_loop_id, ending) = event_loop.unzip();
        debug!("Adding a process for {event_loop_id:?}");
        self.processes.push(Entry {
            process,
            receiver,
            event_loop_id,
            end: None,
            ending,
        });
    }

    /// Ends the process of an event loop. Its channel closes, so it's removed afterwards.
    pub fn kill(&mut self, event_loop_id: ScriptEventLoopId) {
        for entry in &mut self.processes {
            if entry.event_loop_id == Some(event_loop_id) {
                entry.process.kill();
                entry.ending = None;
            }
        }
        self.starts.forget_unwanted();
    }

    /// Another page gets into this process, which may still wait for its start.
    pub(crate) fn add_purpose(&self, event_loop_id: ScriptEventLoopId, purpose: Purpose) {
        for entry in &self.processes {
            if entry.event_loop_id == Some(event_loop_id) {
                self.starts.add_purpose(&entry.process, purpose);
            }
        }
    }

    /// Gives the processes of all other event loops a few seconds to end by themselves. Those that
    /// still wait for their start have nothing to end.
    pub fn keep_only(&mut self, used: &HashSet<ScriptEventLoopId>) {
        for entry in &mut self.processes {
            if entry.event_loop_id.is_some_and(|id| !used.contains(&id)) {
                let time = if entry.process.is_waiting() {
                    Duration::ZERO
                } else {
                    TIME_TO_END
                };
                entry.end.get_or_insert_with(|| Instant::now() + time);
            } else {
                entry.end = None;
            }
        }
    }

    /// The number that the sounds of each event loop go by.
    pub fn sound_processes(&self) -> HashMap<ScriptEventLoopId, u64> {
        let entries = self.processes.iter();
        entries
            .filter_map(|entry| Some((entry.event_loop_id?, entry.ending.as_ref()?.process)))
            .collect()
    }

    /// Ends the processes whose time is up. Returns their event loops, and when the time of the next
    /// one is up.
    pub fn kill_unused(&mut self) -> (Vec<ScriptEventLoopId>, Option<Instant>) {
        let now = Instant::now();
        let mut killed = vec![];
        for entry in &mut self.processes {
            if entry.end.is_some_and(|end| end <= now) {
                entry.end = None;
                entry.process.kill();
                entry.ending = None;
                killed.extend(entry.event_loop_id);
            }
        }
        if !killed.is_empty() {
            self.starts.forget_unwanted();
        }
        let next_end = self.processes.iter().filter_map(|entry| entry.end).min();
        (killed, next_end)
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for entry in &self.processes {
            select.recv(&entry.receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        &self.processes[index].receiver
    }

    /// Returns the event loop that the process was for.
    pub fn remove(&mut self, index: usize) -> Option<ScriptEventLoopId> {
        let mut entry = self.processes.swap_remove(index);
        debug!("Removing the process for {:?}", entry.event_loop_id);
        entry.process.wait();
        entry.event_loop_id
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    const PURPOSE: Purpose = Purpose {
        webview_id: None,
        is_frame: false,
        is_hidden: false,
    };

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
    fn a_process_that_ends_too_early_is_not_waited_for() {
        let (server, _name) = IpcOneShotServer::<IpcSender<u8>>::new().unwrap();
        let process = process();
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(process.start(server, 5, &|| true).is_err()));
        assert_eq!(result.recv_timeout(TIME_TO_START / 2), Ok(true));
    }

    #[test]
    fn a_process_that_still_waits_ends_at_once() {
        let mut processes = ProcessManager::new();
        let (keep_starting, is_over) = crossbeam_channel::bounded::<()>(0);
        // More than can start at once.
        let ids = [(); 5].map(|()| ScriptEventLoopId::new());
        for id in ids {
            let is_over = is_over.clone();
            let start = move |_: &dyn Fn() -> bool| {
                let _ = is_over.recv();
                Err(ipc_channel::IpcError::Disconnected)
            };
            let process = processes.starts.add(PURPOSE, Box::new(start));
            let (_, ending) = rustybrowser_media::sounds::Sounds::new().unwrap();
            processes.add(crossbeam_channel::never(), process, Some((id, ending)));
        }
        processes.keep_only(&HashSet::new());
        let (killed, next_end) = processes.kill_unused();
        assert!(killed.contains(&ids[4]));
        assert_eq!(next_end.is_some(), killed.len() < ids.len());
        drop(keep_starting);
    }

    #[test]
    fn only_processes_without_pages_are_ended() {
        let mut processes = ProcessManager::new();
        let id = ScriptEventLoopId::new();
        let (sender, has_started) = std::sync::mpsc::channel();
        let start = move |_: &dyn Fn() -> bool| {
            sender.send(()).unwrap();
            Ok(process())
        };
        let page_process = processes.starts.add(PURPOSE, Box::new(start));
        has_started.recv().unwrap();
        let (_, ending) = rustybrowser_media::sounds::Sounds::new().unwrap();
        processes.add(crossbeam_channel::never(), page_process, Some((id, ending)));
        processes.keep_only(&HashSet::new());
        let (killed, next_end) = processes.kill_unused();
        assert!(killed.is_empty() && next_end.is_some());
        // It got a new page in time.
        processes.keep_only(&HashSet::from([id]));
        assert_eq!(processes.kill_unused(), (vec![], None));

        processes.processes[0].end = Some(Instant::now());
        assert_eq!(processes.kill_unused(), (vec![id], None));
        processes.remove(0);
    }
}
