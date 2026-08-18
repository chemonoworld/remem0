#![allow(dead_code)]

use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    path::Path,
    process::{ExitStatus, Output},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt;

use portable_pty::{Child, CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A command launched directly under a real pseudo-terminal.
///
/// This intentionally mirrors the small subset of `std::process::Command` used by
/// the integration tests. Direct argv construction avoids shell interpolation and
/// keeps selectors and fixture paths byte-for-byte intact.
pub struct PtyCommand {
    inner: CommandBuilder,
    label: String,
}

impl PtyCommand {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        let program = program.as_ref();
        Self {
            inner: CommandBuilder::new(program),
            label: program.to_string_lossy().into_owned(),
        }
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.inner.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.inner.args(args);
        self
    }

    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.inner.env(key, value);
        self
    }

    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.inner.env_remove(key);
        self
    }

    pub fn current_dir(&mut self, directory: impl AsRef<Path>) -> &mut Self {
        self.inner.cwd(directory.as_ref());
        self
    }
}

pub struct PtyWaitedOutput {
    pub output: Output,
    pub timed_out: bool,
}

/// A running PTY process whose merged terminal transcript is drained concurrently.
pub struct PtyProcess {
    child: Box<dyn Child + Send + Sync>,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    #[cfg(unix)]
    process_group: Option<libc::pid_t>,
    transcript: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<std::io::Result<()>>>,
    finished: bool,
    label: String,
}

impl PtyProcess {
    pub fn spawn(command: PtyCommand) -> Self {
        Self::spawn_inner(command, None)
    }

    /// Mirrors the live transcript to `path`, flushing every received chunk.
    pub fn spawn_with_transcript(command: PtyCommand, path: &Path) -> Self {
        let transcript_file = File::create(path).unwrap_or_else(|error| {
            panic!(
                "failed to create PTY transcript {}: {error}",
                path.display()
            )
        });
        Self::spawn_inner(command, Some(transcript_file))
    }

    fn spawn_inner(command: PtyCommand, mut transcript_file: Option<File>) -> Self {
        let pty_system = NativePtySystem::default();
        let pair = pty_system
            .openpty(PtySize {
                rows: 40,
                cols: 160,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap_or_else(|error| panic!("failed to open PTY for {}: {error:#}", command.label));
        #[cfg(unix)]
        disable_input_echo(pair.master.as_ref(), &command.label);
        let mut reader = pair.master.try_clone_reader().unwrap_or_else(|error| {
            panic!(
                "failed to clone PTY reader for {}: {error:#}",
                command.label
            )
        });
        let writer = pair.master.take_writer().unwrap_or_else(|error| {
            panic!("failed to take PTY writer for {}: {error:#}", command.label)
        });
        let child = pair
            .slave
            .spawn_command(command.inner)
            .unwrap_or_else(|error| {
                panic!("failed to launch {} under a PTY: {error:#}", command.label)
            });
        drop(pair.slave);
        #[cfg(unix)]
        let process_group = pair
            .master
            .process_group_leader()
            .or_else(|| child.process_id().map(|pid| pid as libc::pid_t));

        let transcript = Arc::new(Mutex::new(Vec::new()));
        let reader_transcript = Arc::clone(&transcript);
        let reader_thread = thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            loop {
                let count = reader.read(&mut chunk)?;
                if count == 0 {
                    break;
                }
                if let Some(file) = transcript_file.as_mut() {
                    file.write_all(&chunk[..count])?;
                    file.flush()?;
                }
                // Publish to the in-memory view only after the optional mirror is
                // flushed. A prompt waiter may immediately inspect that file.
                reader_transcript
                    .lock()
                    .unwrap()
                    .extend_from_slice(&chunk[..count]);
            }
            Ok(())
        });

        Self {
            child,
            writer: Some(writer),
            master: Some(pair.master),
            #[cfg(unix)]
            process_group,
            transcript,
            reader: Some(reader_thread),
            finished: false,
            label: command.label,
        }
    }

    pub fn write_line(&mut self, line: &str) {
        let writer = self
            .writer
            .as_mut()
            .unwrap_or_else(|| panic!("PTY input for {} was already closed", self.label));
        writer.write_all(line.as_bytes()).unwrap_or_else(|error| {
            panic!("failed to write PTY input for {}: {error}", self.label)
        });
        writer.write_all(b"\n").unwrap_or_else(|error| {
            panic!("failed to terminate PTY input for {}: {error}", self.label)
        });
        writer.flush().unwrap_or_else(|error| {
            panic!("failed to flush PTY input for {}: {error}", self.label)
        });
    }

    pub fn close_input(&mut self) {
        drop(self.writer.take());
    }

    pub fn transcript(&self) -> Vec<u8> {
        self.transcript.lock().unwrap().clone()
    }

    pub fn wait_for_transcript(&mut self, needle: &str, timeout: Duration) {
        let started = Instant::now();
        loop {
            let transcript = self.transcript();
            if String::from_utf8_lossy(&transcript).contains(needle) {
                return;
            }
            if let Some(status) = self
                .child
                .try_wait()
                .unwrap_or_else(|error| panic!("failed to poll PTY child {}: {error}", self.label))
            {
                panic!(
                    "PTY child {} exited with {status} before {needle:?} appeared; transcript:\n{}",
                    self.label,
                    String::from_utf8_lossy(&transcript)
                );
            }
            if started.elapsed() >= timeout {
                self.terminate_process_group();
                panic!(
                    "timed out after {timeout:?} waiting for {needle:?} from {}; transcript:\n{}",
                    self.label,
                    String::from_utf8_lossy(&transcript)
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn wait(mut self, timeout: Duration) -> PtyWaitedOutput {
        let started = Instant::now();
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .unwrap_or_else(|error| panic!("failed to poll PTY child {}: {error}", self.label))
            {
                return PtyWaitedOutput {
                    output: self.finish(status),
                    timed_out: false,
                };
            }
            if started.elapsed() >= timeout {
                self.terminate_process_group();
                let status = self.child.wait().unwrap_or_else(|error| {
                    panic!("failed to reap timed-out PTY child {}: {error}", self.label)
                });
                return PtyWaitedOutput {
                    output: self.finish(status),
                    timed_out: true,
                };
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn terminate_process_group(&mut self) {
        #[cfg(unix)]
        {
            if let Some(process_group) = self.process_group {
                // The PTY child is a session/process-group leader. Killing the whole
                // group also terminates hooks or helpers that inherited the slave fd,
                // so transcript draining cannot hang after a timeout.
                unsafe {
                    libc::kill(-process_group, libc::SIGKILL);
                }
            }
        }
        let _ = self.child.kill();
    }

    fn finish(&mut self, status: portable_pty::ExitStatus) -> Output {
        self.close_input();
        drop(self.master.take());
        if let Some(reader) = self.reader.take() {
            reader
                .join()
                .unwrap_or_else(|panic_payload| std::panic::resume_unwind(panic_payload))
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to capture PTY transcript for {}: {error}",
                        self.label
                    )
                });
        }
        self.finished = true;
        Output {
            status: std_exit_status(&status),
            stdout: self.transcript(),
            // A terminal intentionally merges the child's stdout and stderr.
            stderr: Vec::new(),
        }
    }
}

#[cfg(unix)]
fn disable_input_echo(master: &dyn MasterPty, label: &str) {
    let fd = master
        .as_raw_fd()
        .unwrap_or_else(|| panic!("native PTY for {label} did not expose a file descriptor"));
    let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is the live native PTY master and `attributes` points to
    // writable storage large enough for `tcgetattr` to initialize.
    if unsafe { libc::tcgetattr(fd, attributes.as_mut_ptr()) } != 0 {
        panic!(
            "failed to read terminal attributes for {label}: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: the successful `tcgetattr` above initialized every field.
    let mut attributes = unsafe { attributes.assume_init() };
    attributes.c_lflag &= !(libc::ECHO | libc::ECHONL);
    // SAFETY: `fd` remains open and `attributes` is a valid termios value
    // obtained from that same PTY.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &attributes) } != 0 {
        panic!(
            "failed to disable PTY input echo for {label}: {}",
            std::io::Error::last_os_error()
        );
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.terminate_process_group();
        let _ = self.child.wait();
        self.close_input();
        drop(self.master.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

pub fn run_lines<'a>(
    command: PtyCommand,
    lines: impl IntoIterator<Item = &'a str>,
    timeout: Duration,
) -> Output {
    let mut process = PtyProcess::spawn(command);
    for line in lines {
        process.write_line(line);
    }
    process.close_input();
    let waited = process.wait(timeout);
    assert!(
        !waited.timed_out,
        "PTY command timed out after {timeout:?}; transcript:\n{}",
        String::from_utf8_lossy(&waited.output.stdout)
    );
    waited.output
}

#[cfg(unix)]
fn std_exit_status(status: &portable_pty::ExitStatus) -> ExitStatus {
    let code = if status.success() {
        0
    } else {
        status.exit_code().clamp(1, 255) as i32
    };
    ExitStatus::from_raw(code << 8)
}

#[cfg(windows)]
fn std_exit_status(status: &portable_pty::ExitStatus) -> ExitStatus {
    ExitStatus::from_raw(status.exit_code())
}
