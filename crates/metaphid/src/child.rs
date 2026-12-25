use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

const STDERR_TAIL: usize = 4000;

/// A child process that leads a group of its own, so that it stops together
/// with everything it started. Dropping it kills the group.
pub struct ChildGroup {
    child: Child,
    status: Option<ExitStatus>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl ChildGroup {
    /// Starts `command` with `input` on its stdin. The calling thread must
    /// outlive the child: on Linux the child dies with it.
    pub fn spawn(command: &mut Command, input: String) -> Result<(Self, ChildStdout)> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        #[cfg(target_os = "linux")]
        die_with_parent(command);
        let mut child = command
            .spawn()
            .with_context(|| format!("cannot start {}", command.get_program().display()))?;
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!("all three are piped");
        };
        std::thread::spawn(move || {
            // A child that ends without reading its input is reported by its status.
            let _ = stdin.write_all(input.as_bytes());
        });
        let kept = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&kept);
        std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(size @ 1..) = stderr.read(&mut chunk) {
                let mut kept = sink.lock().unwrap();
                kept.extend_from_slice(&chunk[..size]);
                let extra = kept.len().saturating_sub(STDERR_TAIL);
                kept.drain(..extra);
            }
        });
        let group = Self {
            child,
            status: None,
            stderr: kept,
        };
        Ok((group, stdout))
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }

    pub fn wait_until(&mut self, deadline: Instant) -> Result<Option<ExitStatus>> {
        loop {
            let status = self.try_wait()?;
            if status.is_some() || Instant::now() >= deadline {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asks the group to end, and kills what is left of it after `grace`.
    pub fn terminate(&mut self, grace: Duration) {
        if self.status.is_none() {
            self.signal(libc::SIGTERM);
            let _ = self.wait_until(Instant::now() + grace);
            self.signal(libc::SIGKILL);
            if self.status.is_none() {
                self.status = self.child.wait().ok();
            }
        }
    }

    /// The end of what the child wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        let kept = self.stderr.lock().unwrap();
        String::from_utf8_lossy(&kept).trim().to_owned()
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the group is that of our own child.
        unsafe { libc::killpg(self.child.id() as libc::pid_t, signal) };
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        self.terminate(Duration::ZERO);
    }
}

#[cfg(target_os = "linux")]
fn die_with_parent(command: &mut Command) {
    let parent = std::process::id();
    // SAFETY: the closure makes only async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may have died before the call above.
            if libc::getppid() as u32 != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}
