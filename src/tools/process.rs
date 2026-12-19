//! A child process owns its Unix process group until its leader is reaped: on exit,
//! timeout or revocation the whole group is terminated, so no descendant outlives the
//! call, and captured output is bounded. Every child runs confined (`sandbox-exec`),
//! with only the environment its confinement gives it.
use crate::tools::confinement::Confinement;
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use std::{
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};

pub(crate) const RETAIN_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    total: u64,
}

impl Capture {
    async fn drain(&mut self, mut pipe: impl AsyncRead + Unpin) -> std::io::Result<()> {
        let mut block = [0; 8192];
        loop {
            let n = pipe.read(&mut block).await?;
            if n == 0 {
                return Ok(());
            }
            self.total = self.total.saturating_add(n as u64);
            self.bytes
                .extend_from_slice(&block[..n.min(RETAIN_BYTES - self.bytes.len())]);
        }
    }
    fn text(&self) -> String {
        let mut s = String::from_utf8_lossy(&self.bytes).into_owned();
        if self.total > self.bytes.len() as u64 {
            s.push_str("\n... [truncated]");
        }
        s
    }
}

struct Group {
    child: Child,
    leader: Option<Pid>,
}
impl Group {
    fn signal(&self, signal: Signal) -> anyhow::Result<()> {
        if let Some(pid) = self.leader {
            match killpg(pid, signal) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                #[cfg(target_os = "macos")]
                Err(nix::errno::Errno::EPERM) if self.exited()? && !live_group_peers(pid) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    // WNOWAIT keeps the leader's PID reserved while we finish its group.
    fn exited(&self) -> std::io::Result<bool> {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let pid = self.leader.expect("live group").as_raw();
        // SAFETY: waitid writes one siginfo_t. WNOHANG leaves si_pid zero
        // when there is no status. This owner alone waits for the child.
        unsafe {
            if libc::waitid(
                libc::P_PID,
                pid as _,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            let info = info.assume_init();
            #[cfg(target_vendor = "apple")]
            let observed = info.si_pid;
            #[cfg(not(target_vendor = "apple"))]
            let observed = info.si_pid();
            Ok(observed == pid)
        }
    }
}
#[cfg(target_os = "macos")]
fn live_group_peers(leader: Pid) -> bool {
    // Darwin returns EPERM for killpg on a group containing only its zombie
    // leader. Exclude only that specific case while the PID is still pinned.
    const PROC_PGRP_ONLY: u32 = 2;
    let mut members = [0i32; 256];
    let bytes = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            leader.as_raw() as u32,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as i32,
        )
    };
    bytes < 0
        || bytes as usize >= std::mem::size_of_val(&members)
        || members
            .iter()
            .any(|&pid| pid != 0 && pid != leader.as_raw())
}
impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.signal(Signal::SIGKILL);
    }
}

/// What to run and the confinement it runs under.
pub struct Program<'a> {
    pub invocation: Invocation<'a>,
    pub confinement: Confinement,
}

/// A shell command line, run by `/bin/sh -lc`, or a program with arguments.
pub enum Invocation<'a> {
    Shell(&'a str),
    Exec { path: &'a Path, args: &'a [String] },
}

impl Program<'_> {
    fn command(&self) -> Command {
        match &self.invocation {
            Invocation::Shell(line) => {
                let mut command = self.confinement.command("/bin/sh");
                command.arg("-lc").arg(line);
                command
            }
            Invocation::Exec { path, args } => {
                let mut command = self.confinement.command(path);
                command.args(args.iter());
                command
            }
        }
    }

    /// What was run, as its caller asked for it: the launcher and profile stay out.
    fn label(&self) -> String {
        match &self.invocation {
            Invocation::Shell(line) => (*line).to_owned(),
            Invocation::Exec { path, args } => std::iter::once(path.display().to_string())
                .chain(args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

pub async fn run(
    command: &str,
    confinement: Confinement,
    cwd: &Path,
    timeout: Duration,
    stopped: impl Fn() -> bool,
) -> anyhow::Result<serde_json::Value> {
    run_program(Program { invocation: Invocation::Shell(command), confinement }, cwd, timeout, stopped).await
}

/// Runs `program` to completion; a timeout or revocation is an error.
pub async fn run_program(
    program: Program<'_>,
    cwd: &Path,
    timeout: Duration,
    stopped: impl Fn() -> bool,
) -> anyhow::Result<serde_json::Value> {
    let output = run_spawned(program, cwd, timeout, stopped, |_| Ok(())).await?;
    if let Some(reason) = output["stop_reason"].as_str() {
        anyhow::bail!("command {reason}; process group terminated and leader reaped");
    }
    Ok(output)
}

pub async fn run_observed(
    command: &str,
    confinement: Confinement,
    cwd: &Path,
    timeout: Duration,
    stopped: impl Fn() -> bool,
    started: impl FnOnce(i32) -> anyhow::Result<()>,
) -> anyhow::Result<serde_json::Value> {
    let program = Program { invocation: Invocation::Shell(command), confinement };
    run_spawned(program, cwd, timeout, stopped, started).await
}

async fn run_spawned(
    program: Program<'_>,
    cwd: &Path,
    timeout: Duration,
    stopped: impl Fn() -> bool,
    started: impl FnOnce(i32) -> anyhow::Result<()>,
) -> anyhow::Result<serde_json::Value> {
    anyhow::ensure!(!stopped(), "execution revoked before spawn");
    let command = program.label();
    let epoch_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    };
    let started_at_ms = epoch_ms();
    let start = Instant::now();
    let child = program
        .command()
        .current_dir(cwd)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let leader = Pid::from_raw(child.id().expect("new child pid") as i32);
    let mut group = Group {
        child,
        leader: Some(leader),
    };
    started(leader.as_raw())?;
    let (mut out, mut err) = (Capture::default(), Capture::default());
    let stdout = group.child.stdout.take().expect("stdout pipe");
    let stderr = group.child.stderr.take().expect("stderr pipe");
    let monitor = async {
        let reason = loop {
            if group.exited()? {
                break None;
            }
            if stopped() {
                break Some("revoked");
            }
            if start.elapsed() >= timeout {
                break Some("timed out");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        if reason.is_some() {
            group.signal(Signal::SIGTERM)?;
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        // End remaining group members, including children that closed their pipes.
        group.signal(Signal::SIGKILL)?;
        let status = group.child.wait().await?;
        group.leader = None;
        anyhow::Ok((status, reason))
    };
    let (status, reason) = {
        let drain = async { tokio::try_join!(out.drain(stdout), err.drain(stderr)) };
        tokio::pin!(drain);
        tokio::pin!(monitor);
        tokio::select! {
            monitored = &mut monitor => {
                let result = monitored?;
                tokio::time::timeout(Duration::from_secs(1), &mut drain).await
                    .map_err(|_| anyhow::anyhow!("output pipes still open after group termination; descendant effects unknown"))??;
                result
            }
            drained = &mut drain => { drained?; monitor.await? }
        }
    };

    Ok(serde_json::json!({
        "started_at_ms":started_at_ms, "finished_at_ms":epoch_ms(),
        "command":command, "cwd":cwd, "pid":leader.as_raw(), "exit_code":status.code(),
        "success":status.success() && reason.is_none(),"stop_reason":reason,"leader_reaped":true,"process_scope":"owned_group", "stdout":out.text(),"stderr":err.text(),
        "stdout_bytes":out.total,"stderr_bytes":err.total,
        "stdout_truncated":out.total>RETAIN_BYTES as u64,"stderr_truncated":err.total>RETAIN_BYTES as u64,
        "duration_ms":start.elapsed().as_millis()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::Sandbox;

    fn shell(dir: &Path) -> Confinement {
        Sandbox::new(dir.to_path_buf(), Default::default()).unwrap().shell_confinement(None).unwrap()
    }

    #[tokio::test]
    async fn b1_drains_both_pipes_and_reaps_a_stubborn_child_group() {
        let d = tempfile::tempdir().unwrap();
        let output = run(
            "head -c 300000 /dev/zero; head -c 400000 /dev/zero >&2",
            shell(d.path()),
            d.path(),
            Duration::from_secs(5),
            || false,
        )
        .await
        .unwrap();
        assert_eq!(output["stdout_bytes"], 300000);
        assert_eq!(output["stderr_bytes"], 400000);
        assert_eq!(output["stdout_truncated"], true);
        assert!(output["stdout"].as_str().unwrap().len() <= RETAIN_BYTES + 32);
        let output = run_observed(
            "trap '' TERM; sleep 15 & echo $! > child; wait",
            shell(d.path()),
            d.path(),
            Duration::from_secs(1),
            || false,
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(output["stop_reason"], "timed out");
        assert_eq!(output["leader_reaped"], true);
        assert_eq!(output["command"], "trap '' TERM; sleep 15 & echo $! > child; wait");
        let pid = std::fs::read_to_string(d.path().join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..50 {
            if nix::sys::signal::kill(Pid::from_raw(pid), None) == Err(nix::errno::Errno::ESRCH) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("descendant {pid} still exists");
    }

    #[tokio::test]
    async fn a_script_gets_no_daemon_environment_and_is_killed_on_timeout() {
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("probe.sh");
        std::fs::write(&script, "#!/bin/sh\nenv\nsleep 15 & echo $! > child\nwait\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // SAFETY: test-only; the variable is unique to this test.
        unsafe { std::env::set_var("MIUMIU_TEST_SECRET_KEY", "sk-secret") };
        let sandbox = Sandbox::new(d.path().to_path_buf(), Default::default()).unwrap();
        let program = |path, args| Program { invocation: Invocation::Exec { path, args }, confinement: sandbox.program_confinement(Some((d.path(), crate::tools::confinement::Access::Read))).unwrap() };
        let error = run_program(program(&script, &[]), d.path(), Duration::from_secs(1), || false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        let pid = std::fs::read_to_string(d.path().join("child")).unwrap().trim().parse().unwrap();
        for _ in 0..50 {
            if nix::sys::signal::kill(Pid::from_raw(pid), None) == Err(nix::errno::Errno::ESRCH) {
                let output = run_program(program(Path::new("/usr/bin/env"), &[]), d.path(), Duration::from_secs(5), || false).await.unwrap();
                assert_eq!(output["stdout"], "");
                assert_eq!(output["command"], "/usr/bin/env");
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("descendant {pid} still exists");
    }
}
