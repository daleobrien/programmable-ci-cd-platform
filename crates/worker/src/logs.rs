//! Sending what a job prints, a batch at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::api::Api;

/// How long a line may wait for others to go with it.
const WAIT: Duration = Duration::from_secs(2);

/// CloudWatch takes a megabyte at once, counting 26 bytes more for a line.
const BATCH: usize = 700_000;
const EACH: usize = 26;
const MOST_LINES: usize = 10_000;
const LONGEST_LINE: usize = 100_000;

/// A job that prints without end would cost more than its machine.
const MOST: usize = 50_000_000;

enum Message {
    Line(u128, String),
    End,
}

#[derive(Clone)]
struct Sender {
    to: SyncSender<Message>,
    printed: Arc<AtomicUsize>,
}

pub struct Logs {
    sender: Sender,
    thread: JoinHandle<()>,
}

impl Sender {
    fn send(&self, line: &str) {
        let line = match line.floor_char_boundary(LONGEST_LINE) {
            end if end < line.len() => format!("{}… (cut short)", &line[..end]),
            _ => line.to_string(),
        };
        let size = line.len() + EACH;
        let before = self.printed.fetch_add(size, Ordering::Relaxed);
        let line = match before + size {
            total if total <= MOST => line,
            _ if before <= MOST => "== too much was printed; the rest isn't kept".into(),
            _ => return,
        };
        let since = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
        // This waits if lines come faster than they can be sent.
        let _ = self.to.send(Message::Line(since.as_millis(), line));
    }
}

impl Logs {
    pub fn start(api: Api) -> Self {
        let (to, from) = mpsc::sync_channel(10_000);
        let printed = Arc::default();
        Self {
            sender: Sender { to, printed },
            thread: thread::spawn(move || forward(&api, &from)),
        }
    }

    pub fn say(&self, line: &str) {
        self.sender.send(line);
    }

    pub fn listener(&self) -> impl Fn(&str) + Send + Sync + 'static {
        let sender = self.sender.clone();
        move |line| sender.send(line)
    }

    /// Waits until everything so far is sent. Something that the job left
    /// running could still hold a listener, so that isn't waited for.
    pub fn finish(self) {
        let _ = self.sender.to.send(Message::End);
        let _ = self.thread.join();
    }
}

fn forward(api: &Api, from: &Receiver<Message>) {
    let (mut lines, mut size) = (Vec::<Value>::new(), 0);
    let mut since = Instant::now();
    loop {
        let message = from.recv_timeout(WAIT.saturating_sub(since.elapsed()));
        let over = matches!(message, Ok(Message::End));
        if let Ok(Message::Line(time, text)) = message {
            size += text.len() + EACH;
            lines.push(json!({ "time": time as u64, "text": text }));
        }
        let full = size + LONGEST_LINE + EACH > BATCH || lines.len() == MOST_LINES;
        let due = full || since.elapsed() >= WAIT;
        if !lines.is_empty() && (over || due) {
            let batch = json!({ "lines": std::mem::take(&mut lines) });
            // They're lost, but the job isn't.
            if let Err(why) = api.post("logs", &batch) {
                eprintln!("couldn't send {size} bytes of the log: {why}");
            }
            size = 0;
        }
        if over {
            return;
        }
        if due {
            since = Instant::now();
        }
    }
}
