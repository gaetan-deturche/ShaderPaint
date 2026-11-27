//! IntelliSense for the code editor. DXC's IntelliSense has no cancel and can crash or hang, so it runs in a
//! worker process (this exe with `--worker`): JSON lines over stdin/stdout. The client kills the worker it started
//! when a request misses its deadline or the worker dies, and starts a new one on the next request.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

pub const WORKER_FLAG: &str = "--worker";
/// A request not answered by then kills the worker (DXC hung).
pub const DEADLINE: Duration = Duration::from_secs(4);

/// 1-based line, UTF-8 byte column in the request's text.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Position {
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum Query {
    Complete(Position),
    Hover(Position),
    Signatures(Position),
    Diagnostics,
    /// Test hooks: the worker aborts / never answers.
    Crash,
    Hang,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    /// Identifies the translation unit kept alive in the worker (reparsed when `text` changes).
    pub document: String,
    pub text: String,
    pub arguments: Vec<String>,
    pub query: Query,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct CompletionItem {
    pub label: String,
    pub detail: String,
    pub kind: u32,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct HoverInfo {
    pub display_name: String,
    pub type_name: String,
    pub declaration: String,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct SignatureInfo {
    pub label: String,
    pub parameters: Vec<String>,
    pub active_parameter: Option<u32>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct DiagnosticInfo {
    pub line: u32,
    pub column: u32,
    pub is_error: bool,
    pub message: String,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum Answer {
    Completions(Vec<CompletionItem>),
    Hover(Option<HoverInfo>),
    Signatures(Vec<SignatureInfo>),
    Diagnostics(Vec<DiagnosticInfo>),
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub result: std::result::Result<Answer, String>,
}

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    /// None when the worker's stdout closed (it exited or crashed).
    responses: Receiver<Option<Response>>,
}

impl WorkerProcess {
    fn start(exe: &PathBuf) -> Result<WorkerProcess> {
        let mut command: Command = Command::new(exe);
        command.arg(WORKER_FLAG).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No console window for the worker
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child: Child =
            command.spawn().with_context(|| format!("can't start {} {WORKER_FLAG}", exe.display()))?;
        let stdin: ChildStdin = child.stdin.take().ok_or_else(|| anyhow!("worker stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("worker stdout"))?;
        let (sender, responses): (Sender<Option<Response>>, Receiver<Option<Response>>) = channel();
        std::thread::Builder::new().name("intellisense reader".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                if let Ok(response) = serde_json::from_str::<Response>(&line)
                    && sender.send(Some(response)).is_err()
                {
                    return;
                }
            }
            let _ = sender.send(None);
        })?;
        Ok(WorkerProcess { child, stdin, responses })
    }

    fn stop(mut self) {
        // Only the child this client started, by its own handle
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The app side: send requests, poll answers. Never blocks the UI.
pub struct LanguageClient {
    exe: PathBuf,
    process: Option<WorkerProcess>,
    next_id: u64,
    /// Request id → when it was sent.
    pending: HashMap<u64, Instant>,
    finished: Vec<(u64, std::result::Result<Answer, String>)>,
    pub deadline: Duration,
    /// How many times a worker was killed or found dead (shown in the UI, checked by tests).
    pub restarts: u32,
    pub last_error: Option<String>,
}

impl LanguageClient {
    pub fn new(exe: PathBuf) -> LanguageClient {
        LanguageClient {
            exe,
            process: None,
            next_id: 1,
            pending: HashMap::new(),
            finished: Vec::new(),
            deadline: DEADLINE,
            restarts: 0,
            last_error: None,
        }
    }

    /// The running exe as the worker.
    pub fn for_this_exe() -> Result<LanguageClient> {
        Ok(LanguageClient::new(std::env::current_exe()?))
    }

    pub fn is_waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Sends a request (starting a worker if needed); its answer comes from `poll`.
    pub fn request(&mut self, document: &str, text: &str, arguments: &[String], query: Query) -> u64 {
        let id: u64 = self.next_id;
        self.next_id += 1;
        let request: Request = Request {
            id,
            document: document.to_string(),
            text: text.to_string(),
            arguments: arguments.to_vec(),
            query,
        };
        if let Err(error) = self.send(&request) {
            self.finished.push((id, Err(format!("{error:#}"))));
            self.drop_worker(&format!("{error:#}"));
        } else {
            self.pending.insert(id, Instant::now());
        }
        id
    }

    fn send(&mut self, request: &Request) -> Result<()> {
        if self.process.is_none() {
            self.process = Some(WorkerProcess::start(&self.exe)?);
        }
        let process: &mut WorkerProcess = self.process.as_mut().expect("started");
        let mut line: String = serde_json::to_string(request)?;
        line.push('\n');
        process.stdin.write_all(line.as_bytes()).context("worker stdin")?;
        process.stdin.flush().context("worker stdin")?;
        Ok(())
    }

    fn drop_worker(&mut self, reason: &str) {
        if let Some(process) = self.process.take() {
            process.stop();
            self.restarts += 1;
        }
        for (id, _) in self.pending.drain() {
            self.finished.push((id, Err(reason.to_string())));
        }
        self.last_error = Some(reason.to_string());
    }

    /// Answers received since the last call; requests past the deadline fail and kill the worker.
    pub fn poll(&mut self) -> Vec<(u64, std::result::Result<Answer, String>)> {
        let mut dead: Option<String> = None;
        if let Some(process) = &self.process {
            while let Ok(message) = process.responses.try_recv() {
                match message {
                    Some(response) => {
                        if self.pending.remove(&response.id).is_some() {
                            self.finished.push((response.id, response.result));
                        }
                    }
                    None => {
                        dead = Some("the IntelliSense worker exited".to_string());
                        break;
                    }
                }
            }
        }
        if dead.is_none()
            && let Some(oldest) = self.pending.values().min()
            && oldest.elapsed() > self.deadline
        {
            dead = Some(format!("IntelliSense didn't answer within {} s", self.deadline.as_secs_f32()));
        }
        if let Some(reason) = dead {
            self.drop_worker(&reason);
        }
        std::mem::take(&mut self.finished)
    }
}

impl Drop for LanguageClient {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            process.stop();
        }
    }
}
