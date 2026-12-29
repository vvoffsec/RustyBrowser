/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::Child;

use crossbeam_channel::{Receiver, Select};
use log::{debug, warn};
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use servo_base::generic_channel::SendError;
use servo_base::id::ScriptEventLoopId;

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

    fn wait(&mut self) {
        match self {
            Self::Unsandboxed(child) => {
                // A page that has taken over its process can close the channel and stay alive.
                // Without this, the browser would wait for it forever.
                let _ = child.kill();
                let _ = child.wait();
            },
            Self::Sandboxed(_pid) => {
                // TODO: use nix::waitpid() on supported platforms.
                warn!("wait() is not yet implemented for sandboxed processes.");
            },
        }
    }
}

type ProcessReceiver = Receiver<Result<(), SendError>>;

pub(crate) struct ProcessManager {
    /// Processes for service workers don't have an event loop.
    processes: Vec<(Process, ProcessReceiver, Option<ScriptEventLoopId>)>,
    mem_profiler_chan: ProfilerChan,
}

impl ProcessManager {
    pub fn new(mem_profiler_chan: ProfilerChan) -> Self {
        Self {
            processes: vec![],
            mem_profiler_chan,
        }
    }

    pub fn add(
        &mut self,
        receiver: ProcessReceiver,
        process: Process,
        event_loop_id: Option<ScriptEventLoopId>,
    ) {
        debug!("Adding process pid={}", process.pid());
        self.processes.push((process, receiver, event_loop_id));
    }

    /// Ends the process of an event loop. Its channel closes, so it's removed afterwards.
    pub fn kill(&mut self, event_loop_id: ScriptEventLoopId) {
        for (process, _, id) in &mut self.processes {
            if let (Process::Unsandboxed(child), true) = (process, *id == Some(event_loop_id)) {
                let _ = child.kill();
            }
        }
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for (_, receiver, _) in &self.processes {
            select.recv(receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        let (_, receiver, _) = &self.processes[index];
        receiver
    }

    /// Returns the event loop that the process was for.
    #[servo_tracing::instrument(skip_all)]
    pub fn remove(&mut self, index: usize) -> Option<ScriptEventLoopId> {
        let (mut process, _, event_loop_id) = self.processes.swap_remove(index);
        debug!("Removing process pid={}", process.pid());
        // Unregister this process system memory profiler. On Windows our launcher starts the page
        // process, so it registered with another id than the one that is known here, and the
        // thread of the profiler ends when it doesn't know an id. The old entries do no harm,
        // because nothing here asks for memory reports.
        if !cfg!(windows) {
            self.mem_profiler_chan
                .send(ProfilerMsg::UnregisterReporter(format!(
                    "system-content-{}",
                    process.pid()
                )));
        }
        process.wait();
        event_loop_id
    }
}
