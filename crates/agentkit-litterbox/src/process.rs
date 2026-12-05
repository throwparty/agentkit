//! Bounded host-process execution with injectable runners.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often a running child is checked against its deadline and consumer.
const POLL: Duration = Duration::from_millis(10);

/// What a command wrote and how it exited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// The exit status, or -1 when the process was signalled.
    pub status: i32,
    /// Standard output, up to the requested capture limit.
    pub stdout: Vec<u8>,
    /// Standard error, up to the requested capture limit.
    pub stderr: Vec<u8>,
    /// Whether standard output exceeded its capture limit.
    pub stdout_truncated: bool,
    /// Whether standard error exceeded its capture limit.
    pub stderr_truncated: bool,
}

impl CommandOutput {
    /// Whether the command exited successfully.
    pub fn success(&self) -> bool {
        self.status == 0
    }

    /// Standard output as text.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Standard error as text.
    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// The first line of standard error, trimmed.
    pub fn first_line(&self) -> String {
        self.stderr_text()
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    /// The last non-empty line of standard error, trimmed.
    pub fn last_line(&self) -> String {
        self.stderr_text()
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_string())
            .unwrap_or_default()
    }
}

/// A consumer of a command's standard output.
///
/// The consumer must drain the stream unless it returns an error. An error
/// cancels the whole process group rather than leaving a producer blocked on a
/// pipe nobody reads.
pub type StreamConsumer<'a> = dyn FnMut(&mut dyn Read) -> Result<(), String> + Send + 'a;

/// Run one host command.
pub trait CommandRunner: Send + Sync {
    /// Execute a program with arguments, an optional environment and working
    /// directory.
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<CommandOutput, String>;

    /// Execute a program, retaining at most `limit` bytes of each stream.
    fn run_bounded(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        limit: usize,
    ) -> Result<CommandOutput, String> {
        self.run_captured(program, args, env, cwd, limit, limit)
    }

    /// Execute a program with independent output and diagnostic limits.
    ///
    /// Both streams are drained even after their retained prefix reaches the
    /// limit. Truncation is explicit so callers never parse partial facts.
    fn run_captured(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Result<CommandOutput, String> {
        let mut output = self.run(program, args, env, cwd)?;
        output.stdout_truncated |= output.stdout.len() > stdout_limit;
        output.stderr_truncated |= output.stderr.len() > stderr_limit;
        output.stdout.truncate(stdout_limit);
        output.stderr.truncate(stderr_limit);
        Ok(output)
    }

    /// Stream standard output to `consume`, capturing only standard error.
    ///
    /// The default supports simple recorded runners. The system runner
    /// overrides it to connect the child's stdout directly to the consumer.
    fn run_stream(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        stderr_limit: usize,
        consume: &mut StreamConsumer<'_>,
    ) -> Result<CommandOutput, String> {
        let output = self.run_captured(program, args, env, cwd, usize::MAX, stderr_limit)?;
        let mut stdout = std::io::Cursor::new(output.stdout.clone());
        consume(&mut stdout)?;
        Ok(CommandOutput {
            stdout: Vec::new(),
            stdout_truncated: false,
            ..output
        })
    }
}

/// Acquire an interprocess file lock without waiting past `timeout`.
pub fn lock_file(path: &Path, timeout: Duration) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(error) => {
                let error: std::io::Error = error.into();
                if error.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(error);
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("{} lock acquisition timed out", path.display()),
                    ));
                }
                std::thread::sleep(std::cmp::min(POLL, deadline - now));
            }
        }
    }
}

/// The runner that spawns real processes in their own process groups.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRunner {
    /// An absolute deadline, used by host preparation.
    pub deadline: Option<Instant>,
    /// A fresh budget for each captured command.
    timeout: Option<Duration>,
    /// A separate, normally larger, budget for each streamed command.
    stream_timeout: Option<Duration>,
}

impl SystemRunner {
    /// A runner that kills and reaps commands past `deadline`.
    pub fn with_deadline(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..Self::default()
        }
    }

    /// A runner with independent captured-command and streaming budgets.
    pub fn with_budgets(timeout: Duration, stream_timeout: Duration) -> Self {
        Self {
            deadline: None,
            timeout: Some(timeout),
            stream_timeout: Some(stream_timeout),
        }
    }

    fn command(
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Command {
        let mut command = Command::new(program);
        command.args(args);
        if let Some(env) = env {
            command.env_clear();
            command.envs(env);
        }
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command
    }

    fn deadline(&self, streaming: bool) -> Option<Instant> {
        self.deadline.or_else(|| {
            let budget = if streaming {
                self.stream_timeout
            } else {
                self.timeout
            };
            budget.map(|budget| Instant::now() + budget)
        })
    }

    fn execute(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        stdout_limit: Option<usize>,
        stderr_limit: Option<usize>,
    ) -> Result<CommandOutput, String> {
        let mut child = Self::command(program, args, env, cwd)
            .spawn()
            .map_err(|error| format!("{program}: {error}"))?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let deadline = self.deadline(false);

        let (status, stdout, stderr) = std::thread::scope(|scope| {
            let stdout = scope.spawn(move || read_stream(stdout, stdout_limit));
            let stderr = scope.spawn(move || read_stream(stderr, stderr_limit));
            let status = wait(program, &mut child, deadline, None).map(|(status, _)| status);
            let stdout = stdout.join().unwrap_or_default();
            let stderr = stderr.join().unwrap_or_default();
            (status, stdout, stderr)
        });
        let status = status?;
        Ok(CommandOutput {
            status: status.code().unwrap_or(-1),
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
        })
    }

    fn execute_stream(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        stderr_limit: usize,
        consume: &mut StreamConsumer<'_>,
    ) -> Result<CommandOutput, String> {
        let mut child = Self::command(program, args, env, cwd)
            .spawn()
            .map_err(|error| format!("{program}: {error}"))?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let deadline = self.deadline(true);
        let (sender, receiver) = mpsc::channel();

        let (status, consumed, stderr) = std::thread::scope(|scope| {
            let stderr = scope.spawn(move || read_stream(stderr, Some(stderr_limit)));
            scope.spawn(move || {
                let mut stdout = stdout;
                let _ = sender.send(consume(&mut stdout));
            });
            let status = wait(program, &mut child, deadline, Some(&receiver));
            let stderr = stderr.join().unwrap_or_default();
            let consumed = status
                .as_ref()
                .ok()
                .and_then(|(_, consumed)| consumed.clone());
            let consumed = consumed.or_else(|| receiver.try_recv().ok());
            (status.map(|(status, _)| status), consumed, stderr)
        });

        let status = status?;
        let consumed = consumed
            .unwrap_or_else(|| Err("the stdout consumer stopped without a result".to_string()));
        let output = CommandOutput {
            status: status.code().unwrap_or(-1),
            stdout: Vec::new(),
            stderr: stderr.bytes,
            stdout_truncated: false,
            stderr_truncated: stderr.truncated,
        };
        // Prefer the command's own diagnostics when it failed and the consumer
        // also observed a broken or incomplete stream.
        if output.success() {
            consumed?;
        }
        Ok(output)
    }
}

impl CommandRunner for SystemRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<CommandOutput, String> {
        self.execute(program, args, env, cwd, None, None)
    }

    fn run_captured(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Result<CommandOutput, String> {
        self.execute(
            program,
            args,
            env,
            cwd,
            Some(stdout_limit),
            Some(stderr_limit),
        )
    }

    fn run_stream(
        &self,
        program: &str,
        args: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        stderr_limit: usize,
        consume: &mut StreamConsumer<'_>,
    ) -> Result<CommandOutput, String> {
        self.execute_stream(program, args, env, cwd, stderr_limit, consume)
    }
}

/// The retained prefix of a fully drained stream.
#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Read a stream to EOF, keeping at most `limit` bytes and draining the rest.
fn read_stream(mut stream: impl Read, limit: Option<usize>) -> Captured {
    let mut captured = Captured {
        bytes: Vec::with_capacity(limit.unwrap_or(0).min(8 * 1024)),
        truncated: false,
    };
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => match limit {
                Some(limit) if captured.bytes.len() >= limit => {
                    captured.truncated = true;
                }
                Some(limit) => {
                    let keep = (limit - captured.bytes.len()).min(read);
                    captured.bytes.extend_from_slice(&buffer[..keep]);
                    captured.truncated |= keep < read;
                }
                None => captured.bytes.extend_from_slice(&buffer[..read]),
            },
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    captured
}

/// Kill every process in the child's group, leaving no inherited pipe behind.
fn kill_group(child: &Child) {
    #[cfg(unix)]
    {
        // SAFETY: the child was started with its own process group whose id is
        // its pid. A negative pid addresses that group, never the caller.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
}

/// Kill the group and reap the direct child on every abnormal exit.
fn terminate(child: &mut Child) {
    kill_group(child);
    let _ = child.kill();
    let _ = child.wait();
}

/// Wait for a child, or for a streaming consumer to cancel it.
fn wait(
    program: &str,
    child: &mut Child,
    deadline: Option<Instant>,
    consumer: Option<&mpsc::Receiver<Result<(), String>>>,
) -> Result<(ExitStatus, Option<Result<(), String>>), String> {
    let mut consumed = None;
    loop {
        if let Some(consumer) = consumer {
            match consumer.try_recv() {
                Ok(Ok(())) => consumed = Some(Ok(())),
                Ok(Err(error)) => {
                    terminate(child);
                    return Err(error);
                }
                Err(mpsc::TryRecvError::Disconnected) if consumed.is_none() => {
                    terminate(child);
                    return Err("the stdout consumer stopped without a result".to_string());
                }
                Err(mpsc::TryRecvError::Disconnected | mpsc::TryRecvError::Empty) => {}
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // A command must not leave descendants holding its output
                // pipes open. The leader is already reaped; stop any remainder
                // of its private group before joining the reader threads.
                kill_group(child);
                return Ok((status, consumed));
            }
            Ok(None) => {}
            Err(error) => {
                terminate(child);
                return Err(format!("{program}: {error}"));
            }
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            terminate(child);
            return Err(format!(
                "{program} did not finish before the command deadline"
            ));
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::io::{BufRead, BufReader};

    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["-c".to_string(), script.to_string()]
    }

    #[test]
    fn file_lock_acquisition_is_bounded_and_recovers() {
        let directory = tempfile::TempDir::new().expect("lock directory");
        let path = directory.path().join("clone.lock");
        let first = lock_file(&path, Duration::from_secs(1)).expect("first lock");
        let error = lock_file(&path, Duration::ZERO).expect_err("contended lock");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        drop(first);
        lock_file(&path, Duration::from_secs(1)).expect("released lock");
    }

    #[test]
    fn bounded_output_is_fully_drained_and_explicitly_capped() {
        let runner = SystemRunner::default();
        let output = runner
            .run_captured(
                "sh",
                &sh("printf '%100000d' 0; printf '%100000d' 0 >&2"),
                None,
                None,
                4096,
                2048,
            )
            .expect("run");
        assert!(output.success(), "{output:?}");
        assert_eq!(output.stdout.len(), 4096);
        assert_eq!(output.stderr.len(), 2048);
        assert!(output.stdout_truncated);
        assert!(output.stderr_truncated);
    }

    #[test]
    fn an_unbounded_run_keeps_everything() {
        let runner = SystemRunner::default();
        let output = runner
            .run("sh", &sh("printf '%100000d' 0"), None, None)
            .expect("run");
        assert!(output.success(), "{output:?}");
        assert_eq!(output.stdout.len(), 100000);
        assert!(!output.stdout_truncated);
    }

    #[test]
    fn an_expired_deadline_terminates_and_reaps_the_command() {
        let runner = SystemRunner::with_deadline(Instant::now());
        let error = runner
            .run("sh", &sh("while :; do :; done"), None, None)
            .expect_err("a command past the deadline is stopped");
        assert!(error.contains("deadline"), "{error}");
    }

    #[test]
    fn a_running_captured_command_exceeds_its_budget() {
        let runner = SystemRunner::with_budgets(Duration::from_millis(25), Duration::from_secs(5));
        let started = Instant::now();
        let error = runner
            .run("sh", &sh("sleep 5"), None, None)
            .expect_err("the running command exceeds its budget");
        assert!(error.contains("deadline"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(target_os = "linux")]
    fn process_is_live(pid: i32) -> bool {
        // SAFETY: signal zero only probes the pid and sends no signal.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(") ").next().map(str::to_string))
            .is_none_or(|rest| !rest.starts_with("Z "))
    }

    /// Wait for a killed process to leave `/proc`.
    ///
    /// A group kill only queues SIGKILL; a member still holds the CPU until it
    /// takes the signal, so liveness right after the kill proves nothing.
    #[cfg(target_os = "linux")]
    fn assert_killed(pid: i32, who: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_is_live(pid) {
            assert!(
                Instant::now() < deadline,
                "{who} (pid {pid}) survived the process-group kill"
            );
            std::thread::sleep(POLL);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_a_stream_kills_and_reaps_its_process_group() {
        let runner = SystemRunner::default();
        let mut leader = None;
        let mut descendant = None;
        let mut consume = |stdout: &mut dyn Read| {
            let mut line = String::new();
            BufReader::new(stdout)
                .read_line(&mut line)
                .map_err(|error| error.to_string())?;
            let mut pids = line
                .split_whitespace()
                .map(|pid| pid.parse::<i32>().map_err(|error| error.to_string()));
            leader = Some(pids.next().expect("leader pid")?);
            descendant = Some(pids.next().expect("descendant pid")?);
            Err("archive unpacking cancelled".to_string())
        };
        let error = runner
            .run_stream(
                "sh",
                &sh(
                    "while :; do :; done & child=$!; printf '%s %s\\n' \"$$\" \"$child\"; \
                     while :; do printf x; done",
                ),
                None,
                None,
                4096,
                &mut consume,
            )
            .expect_err("the consumer cancels the producer");
        assert_eq!(error, "archive unpacking cancelled");
        assert_killed(leader.expect("leader"), "the leader");
        assert_killed(descendant.expect("descendant"), "a group member");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_running_stream_and_its_descendant_exceed_the_stream_budget() {
        let runner = SystemRunner::with_budgets(Duration::from_secs(5), Duration::from_millis(100));
        let mut leader = None;
        let mut descendant = None;
        let mut consume = |stdout: &mut dyn Read| {
            let mut line = String::new();
            BufReader::new(&mut *stdout)
                .read_line(&mut line)
                .map_err(|error| error.to_string())?;
            let mut pids = line
                .split_whitespace()
                .map(|pid| pid.parse::<i32>().map_err(|error| error.to_string()));
            leader = Some(pids.next().expect("leader pid")?);
            descendant = Some(pids.next().expect("descendant pid")?);
            stdout
                .read_to_end(&mut Vec::new())
                .map_err(|error| error.to_string())?;
            Ok(())
        };
        let error = runner
            .run_stream(
                "sh",
                &sh(
                    "while :; do :; done & child=$!; printf '%s %s\\n' \"$$\" \"$child\"; \
                     while :; do printf x; done",
                ),
                None,
                None,
                4096,
                &mut consume,
            )
            .expect_err("the stream exceeds its budget");
        assert!(error.contains("deadline"), "{error}");
        assert_killed(leader.expect("leader"), "the leader");
        assert_killed(descendant.expect("descendant"), "a group member");
    }

    #[test]
    fn a_stream_reaches_its_consumer_without_a_captured_stdout_copy() {
        let runner = SystemRunner::default();
        let mut received = Vec::new();
        let mut consume = |stdout: &mut dyn Read| {
            stdout
                .read_to_end(&mut received)
                .map_err(|error| error.to_string())?;
            Ok(())
        };
        let output = runner
            .run_stream(
                "sh",
                &sh("printf '%100000d' 0"),
                None,
                None,
                4096,
                &mut consume,
            )
            .expect("stream");
        assert!(output.success());
        assert!(output.stdout.is_empty());
        assert_eq!(received.len(), 100000);
    }
}
