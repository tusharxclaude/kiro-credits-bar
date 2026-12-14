//! Getting a reading from Kiro, with the credit-burn guard from ADR 0001.
//!
//! The command is pinned to `--v2`: on the V3 engine, `/usage` in headless mode is
//! sent to the AI model as a prompt and costs credits. So any surprise (output that
//! does not parse, a non-zero exit) halts polling. It is never retried
//! automatically; the user must resume.
//!
//! One exception: a timeout that produced no output at all. That is what a stalled
//! network after a Mac sleep/wake looks like, and with `--v2` pinned it cannot have
//! reached the model (the model path prints something). Such a timeout is retried on
//! the next poll, and only [`MAX_CONSECUTIVE_TIMEOUTS`] in a row halt.

use crate::usage::{parse_usage, UsageReading};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_LOG_SNIPPET: usize = 1000;

/// Silent timeouts in a row before the poller gives up and halts.
pub const MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;

fn snippet(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= MAX_LOG_SNIPPET {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(MAX_LOG_SNIPPET).collect();
        format!("{head}… [truncated, {} bytes total]", s.len())
    }
}

fn snapshot(buf: &Mutex<String>) -> String {
    buf.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Reads `pipe` to EOF on a thread, appending to `buf` as data arrives.
fn drain(
    mut pipe: impl Read + Send + 'static,
    buf: Arc<Mutex<String>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    pending.extend_from_slice(&chunk[..n]);
                    // Keep an incomplete UTF-8 tail for the next read.
                    let valid = match std::str::from_utf8(&pending) {
                        Ok(_) => pending.len(),
                        Err(e) => e.valid_up_to(),
                    };
                    let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
                    buf.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_str(&text);
                    pending.drain(..valid);
                }
            }
        }
        if !pending.is_empty() {
            let text = String::from_utf8_lossy(&pending).into_owned();
            buf.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_str(&text);
        }
    })
}

/// The exact arguments. Do not change without re-reading ADR 0001.
pub const USAGE_ARGS: [&str; 4] = ["chat", "--v2", "--no-interactive", "/usage"];

#[derive(Debug, Clone, PartialEq)]
pub enum SourceError {
    /// The CLI could not be started at all (not installed, not on PATH). Safe to retry.
    NotInstalled(String),
    /// The CLI ran but misbehaved: non-zero exit, or a timeout that had already printed
    /// something. Might have reached the model.
    Failed(String),
    /// The CLI hung and was killed without printing anything, e.g. a stalled network
    /// after sleep/wake. Retried a few times before it halts.
    TimedOut(String),
}

/// Something that can produce the raw text of `/usage`.
pub trait UsageSource {
    fn read(&mut self) -> Result<String, SourceError>;
}

/// Runs the real `kiro-cli`.
pub struct CliSource {
    pub program: PathBuf,
    pub timeout: Duration,
}

impl CliSource {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        CliSource {
            program: program.into(),
            timeout: Duration::from_secs(30),
        }
    }
}

impl UsageSource for CliSource {
    fn read(&mut self) -> Result<String, SourceError> {
        let started = Instant::now();
        log::debug!(
            "spawning kiro-cli: {} {:?}",
            self.program.display(),
            USAGE_ARGS
        );
        let mut child = Command::new(&self.program)
            .args(USAGE_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                log::warn!("failed to spawn {}: {e}", self.program.display());
                SourceError::NotInstalled(e.to_string())
            })?;

        // Drain both pipes on threads so a full pipe can never stall the child. They append
        // to shared buffers so a timeout can look at what was printed without waiting for
        // the pipes to close (a grandchild may keep them open after the kill).
        let out_buf = Arc::new(Mutex::new(String::new()));
        let err_buf = Arc::new(Mutex::new(String::new()));
        let out_t = drain(child.stdout.take().expect("piped"), out_buf.clone());
        let err_t = drain(child.stderr.take().expect("piped"), err_buf.clone());

        let deadline = started + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    log::error!(
                        "kiro-cli timed out after {}s; killing process",
                        self.timeout.as_secs()
                    );
                    if let Err(e) = child.kill() {
                        log::warn!("failed to kill timed-out kiro-cli: {e}");
                    }
                    if let Err(e) = child.wait() {
                        log::warn!("failed to reap timed-out kiro-cli: {e}");
                    }
                    let stdout = snapshot(&out_buf);
                    let stderr = snapshot(&err_buf);
                    let msg = format!("timed out after {}s", self.timeout.as_secs());
                    if stdout.trim().is_empty() {
                        log::warn!("{msg} with no output | stderr={:?}", snippet(&stderr));
                        return Err(SourceError::TimedOut(msg));
                    }
                    log::error!("{msg} after printing | stdout={:?}", snippet(&stdout));
                    return Err(SourceError::Failed(msg));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    log::error!("error waiting for kiro-cli: {e}");
                    return Err(SourceError::Failed(e.to_string()));
                }
            }
        };

        let elapsed_ms = started.elapsed().as_millis();
        // The child exited, so both pipes reach EOF and the readers finish.
        let _ = out_t.join();
        let _ = err_t.join();
        let stdout = snapshot(&out_buf);
        let stderr = snapshot(&err_buf);
        if !status.success() {
            log::warn!(
                "kiro-cli exited with {status} in {elapsed_ms}ms | stderr={:?} | stdout={:?}",
                snippet(&stderr),
                snippet(&stdout)
            );
            let hint = stderr
                .lines()
                .chain(stdout.lines())
                .find(|l| !l.trim().is_empty());
            return Err(SourceError::Failed(format!(
                "exited with {status}{}",
                hint.map(|h| format!(": {}", h.trim())).unwrap_or_default()
            )));
        }
        log::debug!(
            "kiro-cli succeeded in {elapsed_ms}ms ({} bytes stdout, {} bytes stderr)",
            stdout.len(),
            stderr.len()
        );
        Ok(stdout)
    }
}

/// What one poll produced.
#[derive(Debug, Clone, PartialEq)]
pub enum PollOutcome {
    Reading(UsageReading),
    /// The CLI is missing. Show the last reading as stale; the next poll may try again.
    Unavailable(String),
    /// Polling has stopped and will not resume on its own. Offer manual entry and a Resume button.
    Halted(String),
}

/// Wraps a source with the halt-on-surprise rule.
pub struct Poller<S: UsageSource> {
    source: S,
    halted: Option<String>,
    consecutive_timeouts: u32,
}

impl<S: UsageSource> Poller<S> {
    pub fn new(source: S) -> Self {
        Poller {
            source,
            halted: None,
            consecutive_timeouts: 0,
        }
    }

    /// Access to the source, e.g. to point it at a different `kiro-cli` path.
    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    pub fn halted_reason(&self) -> Option<&str> {
        self.halted.as_deref()
    }

    /// The user pressed Resume after fixing the cause.
    pub fn resume(&mut self) {
        log::info!("resuming poller (previous halt: {:?})", self.halted);
        self.halted = None;
        self.consecutive_timeouts = 0;
    }

    pub fn poll(&mut self) -> PollOutcome {
        if let Some(reason) = &self.halted {
            // Do not touch the CLI at all while halted.
            log::debug!("poll skipped: poller is halted ({reason})");
            return PollOutcome::Halted(reason.clone());
        }
        let text = match self.source.read() {
            Ok(t) => t,
            Err(SourceError::NotInstalled(why)) => return PollOutcome::Unavailable(why),
            Err(SourceError::Failed(why)) => return self.halt(format!("kiro-cli failed: {why}")),
            Err(SourceError::TimedOut(why)) => {
                self.consecutive_timeouts += 1;
                if self.consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                    return self.halt(format!(
                        "kiro-cli failed: {why} ({} times in a row)",
                        self.consecutive_timeouts
                    ));
                }
                log::warn!(
                    "kiro-cli {why} with no output ({}/{MAX_CONSECUTIVE_TIMEOUTS}); will retry on the next poll",
                    self.consecutive_timeouts
                );
                return PollOutcome::Unavailable(format!(
                    "kiro-cli {why}; retrying on the next check"
                ));
            }
        };
        self.consecutive_timeouts = 0;
        match parse_usage(&text) {
            Ok(reading) => PollOutcome::Reading(reading),
            Err(e) => {
                log::error!(
                    "failed to parse kiro-cli /usage output: {e} | raw stdout={:?}",
                    snippet(&text)
                );
                self.halt(e.to_string())
            }
        }
    }

    fn halt(&mut self, reason: String) -> PollOutcome {
        log::error!("halting poller: {reason}");
        self.halted = Some(reason.clone());
        PollOutcome::Halted(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    const PRO_PLUS: &str = include_str!("../../tests/fixtures/usage_pro_plus_org_managed.txt");

    /// A scripted source that counts how many times the CLI was "run".
    struct Fake {
        replies: Vec<Result<String, SourceError>>,
        calls: Rc<Cell<u32>>,
    }

    impl UsageSource for Fake {
        fn read(&mut self) -> Result<String, SourceError> {
            self.calls.set(self.calls.get() + 1);
            if self.replies.len() > 1 {
                self.replies.remove(0)
            } else {
                self.replies[0].clone()
            }
        }
    }

    fn poller(replies: Vec<Result<String, SourceError>>) -> (Poller<Fake>, Rc<Cell<u32>>) {
        let calls = Rc::new(Cell::new(0));
        (
            Poller::new(Fake {
                replies,
                calls: calls.clone(),
            }),
            calls,
        )
    }

    #[test]
    fn pins_the_v2_engine_in_the_arguments() {
        assert!(USAGE_ARGS.contains(&"--v2"));
        assert!(USAGE_ARGS.contains(&"--no-interactive"));
        assert!(!USAGE_ARGS.contains(&"--v3"));
    }

    #[test]
    fn a_good_reply_becomes_a_reading() {
        let (mut p, _) = poller(vec![Ok(PRO_PLUS.to_string())]);
        match p.poll() {
            PollOutcome::Reading(r) => assert_eq!(r.total, 2000.0),
            other => panic!("expected a reading, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_cli_is_retried_on_the_next_poll() {
        let (mut p, calls) = poller(vec![
            Err(SourceError::NotInstalled("no such file".into())),
            Ok(PRO_PLUS.to_string()),
        ]);
        assert!(matches!(p.poll(), PollOutcome::Unavailable(_)));
        assert!(matches!(p.poll(), PollOutcome::Reading(_)));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn output_that_does_not_parse_halts_and_is_never_retried() {
        // The V3 failure: the model answers in prose.
        let (mut p, calls) = poller(vec![Ok("Run Kiro CLI and type /usage.".to_string())]);
        assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        for _ in 0..5 {
            assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        }
        assert_eq!(calls.get(), 1, "the CLI must not be run again while halted");
    }

    #[test]
    fn failures_halt_too() {
        let (mut p, calls) = poller(vec![Err(SourceError::Failed("exited with 1".into()))]);
        assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_silent_timeout_is_retried_not_halted() {
        // A stall after sleep/wake: one bad poll, then the CLI is fine again.
        let (mut p, calls) = poller(vec![
            Err(SourceError::TimedOut("timed out after 30s".into())),
            Ok(PRO_PLUS.to_string()),
        ]);
        assert!(matches!(p.poll(), PollOutcome::Unavailable(_)));
        assert!(matches!(p.poll(), PollOutcome::Reading(_)));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn repeated_silent_timeouts_halt() {
        let (mut p, calls) = poller(vec![Err(SourceError::TimedOut(
            "timed out after 30s".into(),
        ))]);
        for _ in 0..MAX_CONSECUTIVE_TIMEOUTS - 1 {
            assert!(matches!(p.poll(), PollOutcome::Unavailable(_)));
        }
        assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        assert_eq!(
            calls.get(),
            MAX_CONSECUTIVE_TIMEOUTS,
            "no CLI calls once halted"
        );
    }

    #[test]
    fn a_success_resets_the_timeout_count() {
        let t = || Err(SourceError::TimedOut("timed out after 30s".into()));
        let (mut p, _) = poller(vec![t(), t(), Ok(PRO_PLUS.to_string()), t(), t()]);
        for _ in 0..2 {
            assert!(matches!(p.poll(), PollOutcome::Unavailable(_)));
        }
        assert!(matches!(p.poll(), PollOutcome::Reading(_)));
        for _ in 0..2 {
            assert!(matches!(p.poll(), PollOutcome::Unavailable(_)));
        }
    }

    #[test]
    fn resume_allows_polling_again() {
        let (mut p, calls) = poller(vec![Ok("garbage".to_string()), Ok(PRO_PLUS.to_string())]);
        assert!(matches!(p.poll(), PollOutcome::Halted(_)));
        assert!(p.halted_reason().is_some());
        p.resume();
        assert!(matches!(p.poll(), PollOutcome::Reading(_)));
        assert_eq!(calls.get(), 2);
    }

    // ---- the real process runner, exercised with tiny stand-in scripts ----

    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Mutex, MutexGuard};

        /// These tests write a script and then run it. If another test forks a process in between,
        /// the child briefly inherits the still-open write handle and Linux refuses to run the
        /// script ("Text file busy"). Running them one at a time avoids that race.
        static SERIAL: Mutex<()> = Mutex::new(());

        fn serial() -> MutexGuard<'static, ()> {
            SERIAL.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn script(name: &str, body: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("kcb-test-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("fake-kiro-cli");
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        #[test]
        fn passes_the_pinned_arguments_and_returns_stdout() {
            let _guard = serial();
            // The stand-in only prints a valid reading if it was given exactly the pinned args.
            let path = script(
                "args",
                r#"[ "$1 $2 $3 $4" = "chat --v2 --no-interactive /usage" ] || { echo wrong args "$@" >&2; exit 9; }
printf 'Estimated Usage | resets on 2026-12-01 | KIRO PRO+\nCredits (10 of 2000 covered in plan), 0.5%%\n'"#,
            );
            let mut src = CliSource::new(path);
            let text = src.read().unwrap();
            assert!(parse_usage(&text).is_ok());
        }

        #[test]
        fn a_missing_program_is_not_installed() {
            let _guard = serial();
            let mut src = CliSource::new("/definitely/not/here/kiro-cli");
            assert!(matches!(src.read(), Err(SourceError::NotInstalled(_))));
        }

        #[test]
        fn a_nonzero_exit_is_a_failure_with_a_hint() {
            let _guard = serial();
            let path = script("exit", "echo 'not logged in' >&2; exit 1");
            let err = CliSource::new(path).read().unwrap_err();
            match err {
                SourceError::Failed(msg) => assert!(msg.contains("not logged in"), "{msg}"),
                other => panic!("{other:?}"),
            }
        }

        #[test]
        fn a_hung_cli_is_killed_at_the_timeout() {
            let _guard = serial();
            let path = script("hang", "sleep 30");
            let mut src = CliSource::new(path);
            src.timeout = Duration::from_millis(300);
            let started = Instant::now();
            let err = src.read().unwrap_err();
            assert!(matches!(err, SourceError::TimedOut(m) if m.contains("timed out")));
            assert!(started.elapsed() < Duration::from_secs(5));
        }

        #[test]
        fn a_timeout_that_already_printed_is_a_failure() {
            let _guard = serial();
            let path = script("hang-output", "echo thinking...; exec sleep 30");
            let mut src = CliSource::new(path);
            src.timeout = Duration::from_millis(500);
            let err = src.read().unwrap_err();
            assert!(matches!(err, SourceError::Failed(m) if m.contains("timed out")));
        }
    }
}
