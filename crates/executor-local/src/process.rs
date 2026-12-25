//! Running one command, and stopping all of it.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
};

const POLL: Duration = Duration::from_millis(20);

/// Asks a run to stop. Clones ask the same run.
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicU8>);

impl Stop {
    /// Commands get their grace period to stop. Asked again, they don't.
    pub fn ask(&self) {
        let _ = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_add(1))
            });
    }

    pub fn asked(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 0
    }

    fn insisted(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 1
    }

    /// Waits, unless asked to stop first.
    pub fn sleep(&self, time: Duration) {
        let end = Instant::now() + time;
        while !self.asked() && Instant::now() < end {
            thread::sleep(POLL.min(time));
        }
    }
}

pub enum Ended {
    Exited(ExitStatus),
    TimedOut,
    Stopped,
}

pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

/// Runs a command to its end, giving each line it prints to `sink`. Whatever
/// it leaves running is killed.
pub fn run(
    mut command: Command,
    stop: &Stop,
    deadline: Option<Instant>,
    grace: Duration,
    sink: &Sink,
) -> Result<Ended, String> {
    // A group of its own, so that all it starts can be stopped with it, and
    // so that Ctrl-C in a terminal reaches only us.
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't start {}: {e}", command.get_program().display()))?;
    let (done, readers) = mpsc::channel();
    read(child.stdout.take().expect("piped"), sink, &done);
    read(child.stderr.take().expect("piped"), sink, &done);
    drop(done);

    let group = Pid::from_child(&child);
    let ended = loop {
        if exited(group) {
            // Not yet reaped, so the group's number can't have been reused.
            let _ = kill_process_group(group, Signal::KILL);
            break Ended::Exited(reap(&mut child)?);
        }
        let ended = if stop.asked() {
            Ended::Stopped
        } else if deadline.is_some_and(|d| Instant::now() >= d) {
            Ended::TimedOut
        } else {
            thread::sleep(POLL);
            continue;
        };
        end(&mut child, group, stop, grace)?;
        break ended;
    };
    // The readers finish when nothing holds the other end. A process that left
    // the group could hold it for ever, so don't insist.
    while readers.recv_timeout(Duration::from_secs(2)).is_ok() {}
    Ok(ended)
}

/// Asks a group to stop, and kills what is left of it after `grace`.
fn end(child: &mut Child, group: Pid, stop: &Stop, grace: Duration) -> Result<(), String> {
    let _ = kill_process_group(group, Signal::TERM);
    let limit = Instant::now() + grace;
    let mut reaped = false;
    while Instant::now() < limit && !stop.insisted() {
        if !reaped && exited(group) {
            reap(child)?;
            reaped = true;
        }
        // The first process often goes before those it started.
        if reaped && test_kill_process_group(group).is_err() {
            return Ok(());
        }
        thread::sleep(POLL);
    }
    let _ = kill_process_group(group, Signal::KILL);
    if !reaped {
        reap(child)?;
    }
    Ok(())
}

/// Whether the group's first process has ended, leaving it to be reaped.
fn exited(pid: Pid) -> bool {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    matches!(waitid(WaitId::Pid(pid), options), Ok(Some(_)))
}

fn reap(child: &mut Child) -> Result<ExitStatus, String> {
    child
        .wait()
        .map_err(|e| format!("lost track of a command: {e}"))
}

fn read(from: impl Read + Send + 'static, sink: &Sink, done: &Sender<()>) {
    let (sink, done) = (sink.clone(), done.clone());
    thread::spawn(move || {
        let mut from = BufReader::new(from);
        let mut line = Vec::new();
        while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&line);
            sink(text.trim_end_matches(['\n', '\r']));
            line.clear();
        }
        drop(done);
    });
}

/// How a command that failed did.
pub fn failure(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with {code}"),
        (None, Some(signal)) => format!("was killed by signal {signal}"),
        (None, None) => "failed".into(),
    }
}
