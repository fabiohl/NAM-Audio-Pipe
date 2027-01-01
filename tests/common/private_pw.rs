// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Private, isolated PipeWire daemon harness for integration testing.
//!
//! Spawns a lightweight, sandboxed `pipewire` daemon in a dedicated temporary
//! directory with minimal modules (`libpipewire-module-protocol-native`,
//! `libpipewire-module-client-node`, `libpipewire-module-access`,
//! `libpipewire-module-adapter`, `libpipewire-module-link-factory`).
//!
//! Ensures 100% isolation from the host user's PipeWire session:
//! - Uses `PIPEWIRE_RUNTIME_DIR`, `XDG_RUNTIME_DIR` and `PIPEWIRE_REMOTE`.
//! - Never touches systemd units (`systemctl --user`).
//! - Subprocess under test inherits private env vars explicitly (no `std::env::set_var`).
//! - RAII Drop unconditionally issues `SIGKILL`, reaps child and removes tempdir.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Errors encountered when managing the private PipeWire daemon.
#[derive(Debug)]
pub enum PrivatePwError {
    /// The `pipewire` binary was not found on the system (typed GAP).
    BinaryMissing,
    /// The `wireplumber` session manager binary was not found on the system (typed GAP).
    SessionManagerMissing,
    /// Timed out waiting for the daemon socket to appear or respond.
    Timeout(String),
    /// Standard I/O error during daemon management.
    Io(std::io::Error),
}

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl From<std::io::Error> for PrivatePwError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// An isolated, sandboxed PipeWire daemon instance running in a temporary directory.
pub struct PrivatePipewire {
    child: Option<Child>,
    wp_child: Option<Child>,
    dir: PathBuf,
}

impl PrivatePipewire {
    /// Starts a private, isolated PipeWire daemon in a fresh temp directory.
    pub fn start() -> Result<Self, PrivatePwError> {
        if !tool_available("pipewire") {
            return Err(PrivatePwError::BinaryMissing);
        }
        if !tool_available("wireplumber") {
            return Err(PrivatePwError::SessionManagerMissing);
        }

        let dir = crate::common::temp_dir();
        let conf_path = dir.join("pipewire.conf");
        let minimal_conf = r#"
context.properties = {
    core.daemon = true
    core.name   = pipewire-0
    support.dbus = false
    log.level = 0
}
context.spa-libs = {
    support.* = support/libspa-support
    audio.convert.* = audioconvert/libspa-audioconvert
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
  { name = libpipewire-module-link-factory }
  { name = libpipewire-module-spa-node-factory }
  { name = libpipewire-module-session-manager }
]
context.objects = [
    {
        factory = spa-node-factory
        args = {
            factory.name    = support.node.driver
            node.name       = "Dummy-Driver"
            priority.driver = 20000
        }
    }
    {
        factory = adapter
        args = {
            factory.name     = support.null-audio-sink
            node.name        = "Private-Null-Sink"
            node.description = "Private Null Sink"
            media.class      = "Audio/Sink"
            object.linger    = true
            monitor.channel-volumes = true
            audio.position   = [ FL FR ]
        }
    }
]
"#;
        fs::write(&conf_path, minimal_conf)?;

        let wp_conf_dir = dir.join("wireplumber").join("wireplumber.conf.d");
        fs::create_dir_all(&wp_conf_dir)?;
        let wp_conf = r#"
wireplumber.profiles = {
  main = {
    support.dbus = disabled
    monitor.alsa = disabled
    monitor.alsa-midi = disabled
    monitor.bluez = disabled
    monitor.bluez-midi = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
  }
}
"#;
        fs::write(wp_conf_dir.join("isolated.conf"), wp_conf)?;

        let mut instance = Self {
            child: None,
            wp_child: None,
            dir,
        };
        instance.spawn_daemon(&conf_path)?;
        Ok(instance)
    }

    fn spawn_daemon(&mut self, conf_path: &Path) -> Result<(), PrivatePwError> {
        let child = Command::new("pipewire")
            .arg("-c")
            .arg(conf_path)
            .env("PIPEWIRE_RUNTIME_DIR", &self.dir)
            .env("XDG_RUNTIME_DIR", &self.dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        self.child = Some(child);

        // Wait for socket to become available within 5 seconds
        let socket = self.socket_path();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < deadline {
            if socket.exists() {
                let mut cmd = Command::new("pw-cli");
                self.apply_envs(&mut cmd);
                cmd.args(["info", "0"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Ok(st) = cmd.status()
                    && st.success()
                {
                    ready = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !ready {
            self.kill_hard();
            return Err(PrivatePwError::Timeout(
                "private pipewire socket pipewire-0 did not appear within 5s".into(),
            ));
        }

        if !tool_available("wireplumber") {
            self.kill_hard();
            return Err(PrivatePwError::SessionManagerMissing);
        }
        let mut wp_cmd = Command::new("wireplumber");
        self.apply_envs(&mut wp_cmd);
        wp_cmd
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", &self.dir)
            .env("XDG_STATE_HOME", &self.dir)
            .env("XDG_CACHE_HOME", &self.dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let wp = match wp_cmd.spawn() {
            Ok(wp) => wp,
            Err(e) => {
                self.kill_hard();
                return Err(PrivatePwError::Io(e));
            }
        };
        self.wp_child = Some(wp);
        if !self.wait_for_port(
            "-i",
            "Private-Null-Sink:playback_FL",
            Duration::from_secs(5),
        ) {
            self.kill_hard();
            return Err(PrivatePwError::Timeout(
                "private wireplumber did not expose Private-Null-Sink ports within 5s".into(),
            ));
        }

        Ok(())
    }

    /// Path to the isolated temporary runtime directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// PipeWire remote identifier string.
    pub fn socket_name(&self) -> String {
        "pipewire-0".into()
    }

    /// Path to the `pipewire-0` UNIX socket file.
    pub fn socket_path(&self) -> PathBuf {
        self.dir.join("pipewire-0")
    }

    /// Applies the isolation environment variables to the provided command.
    pub fn apply_envs(&self, cmd: &mut Command) {
        cmd.env("PIPEWIRE_RUNTIME_DIR", &self.dir)
            .env("XDG_RUNTIME_DIR", &self.dir)
            .env("PIPEWIRE_REMOTE", "pipewire-0");
    }

    /// Kills the daemon and session manager child processes immediately with `SIGKILL` and reaps them.
    pub fn kill_hard(&mut self) {
        for handle in [&mut self.wp_child, &mut self.child] {
            if let Some(mut child) = handle.take() {
                let pid = child.id() as libc::pid_t;
                // SAFETY: `pid` comes from the owned `Child` handle and no memory is
                // dereferenced; the child is reaped right after.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                let _ = child.wait();
            }
        }
    }

    /// Freezes the daemon child process with `SIGSTOP`.
    pub fn freeze(&self) {
        if let Some(child) = &self.child {
            let pid = child.id() as libc::pid_t;
            // SAFETY: `pid` comes from the live owned `Child` handle; no memory is
            // dereferenced.
            unsafe {
                libc::kill(pid, libc::SIGSTOP);
            }
        }
    }

    /// Thaws the frozen daemon child process with `SIGCONT`.
    pub fn thaw(&self) {
        if let Some(child) = &self.child {
            let pid = child.id() as libc::pid_t;
            // SAFETY: `pid` comes from the live owned `Child` handle; no memory is
            // dereferenced.
            unsafe {
                libc::kill(pid, libc::SIGCONT);
            }
        }
    }

    /// Restarts the private PipeWire daemon with the existing configuration.
    pub fn restart(&mut self) -> Result<(), PrivatePwError> {
        self.kill_hard();
        let socket = self.socket_path();
        let _ = fs::remove_file(&socket);
        let conf_path = self.dir.join("pipewire.conf");
        self.spawn_daemon(&conf_path)
    }

    /// Runs `pw-dump` against the private daemon and checks if the NAM capture sink node
    /// is registered in the graph (optionally matching PID).
    pub fn wait_for_nam_sink_matching(&self, timeout: Duration, target_pid: Option<u32>) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let mut cmd = Command::new("pw-dump");
            self.apply_envs(&mut cmd);
            if cmd
                .output()
                .ok()
                .is_some_and(|out| crate::common::parse_nam_sink_in_dump(&out.stdout, target_pid))
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Waits for NAM capture sink matching `pid` within `timeout`.
    pub fn wait_for_nam_sink_pid(&self, pid: u32, timeout: Duration) -> bool {
        self.wait_for_nam_sink_matching(timeout, Some(pid))
    }

    /// Waits for NAM capture sink within `timeout`.
    pub fn wait_for_nam_sink(&self, timeout: Duration) -> bool {
        self.wait_for_nam_sink_matching(timeout, None)
    }

    /// Waits until `pw-link <direction_flag>` output contains `needle`.
    pub fn wait_for_port(&self, direction_flag: &str, needle: &str, timeout: Duration) -> bool {
        crate::common::wait_for_pw_port_in_dir(Some(&self.dir), direction_flag, needle, timeout)
    }

    /// Creates a PipeWire link between `src_port` and `dst_port` inside the private graph.
    pub fn link_ports(&self, src_port: &str, dst_port: &str) -> Result<(), String> {
        crate::common::pw_link_ports_in_dir(Some(&self.dir), src_port, dst_port)
    }

    /// Links `NAM-Audio-Pipe-playback` outputs to `Private-Null-Sink` so streams negotiate and advance cleanly.
    pub fn link_nam_playback_to_null_sink(&self, timeout: Duration) -> bool {
        crate::common::link_nam_playback_to_null_in_dir(Some(&self.dir), timeout)
    }

    /// Links `Private-Null-Sink` monitors into `NAM-Audio-Pipe-input` playback ports.
    pub fn link_null_monitor_to_nam_input(&self, timeout: Duration) -> bool {
        crate::common::link_null_monitor_to_nam_input_in_dir(Some(&self.dir), timeout)
    }

    /// Spawns `pw-play` connected to the private daemon playing `wav` into
    /// `NAM-Audio-Pipe-input` sink with volume 0 (silent stream).
    pub fn spawn_tone(&self, wav: &Path) -> Option<Child> {
        let mut cmd = Command::new("pw-play");
        self.apply_envs(&mut cmd);
        cmd.args(["--target", "NAM-Audio-Pipe-input", "--volume", "0"])
            .arg(wav)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }
}

/// Runs `f` in a child invocation of the current test binary bound to a fresh [`PrivatePipewire`].
///
/// Inside the child process (`NAM_PRIVATE_PW_CHILD` set before `main`), `f()` runs directly so
/// in-process `libpipewire` clients connect to the private daemon without calling `std::env::set_var`.
pub fn run_in_private_pw<F: FnOnce()>(test_name: &str, gap_marker: &str, f: F) {
    if std::env::var_os("NAM_PRIVATE_PW_CHILD").is_some_and(|v| !v.is_empty()) {
        f();
        return;
    }

    let pw = match PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(PrivatePwError::BinaryMissing) => {
            if !gap_marker.is_empty() {
                println!("TEST_RESULT[{gap_marker}]=GAP:pipewire_binary_missing");
            }
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(PrivatePwError::SessionManagerMissing) => {
            if !gap_marker.is_empty() {
                println!("TEST_RESULT[{gap_marker}]=GAP:wireplumber_missing");
            }
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire for {test_name}: {e:?}"),
    };

    let exe = std::env::current_exe().expect("resolve current test executable");
    let mut cmd = Command::new(exe);
    pw.apply_envs(&mut cmd);
    cmd.env("NAM_PRIVATE_PW_CHILD", pw.dir()).args([
        "--include-ignored",
        "--exact",
        test_name,
        "--nocapture",
    ]);
    let output = cmd.output().expect("spawn isolated test child");

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if !is_libtest_noise(line) {
            println!("{line}");
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    assert!(
        output.status.success(),
        "isolated PrivatePipewire child failed for {test_name} ({:?})",
        output.status
    );
    let ran_positive = stdout.lines().any(|line| {
        line.strip_prefix("test result: ok. ")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|count| count.parse::<usize>().ok())
            .is_some_and(|count| count > 0)
    });
    assert!(
        ran_positive,
        "isolated PrivatePipewire child ran 0 tests for {test_name}:\n{stdout}"
    );
}

fn is_libtest_noise(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("running ")
        || trimmed.starts_with("test result:")
        || (trimmed.starts_with("test ") && trimmed.ends_with("... ok"))
}

impl Drop for PrivatePipewire {
    fn drop(&mut self) {
        self.kill_hard();
        let _ = fs::remove_dir_all(&self.dir);
    }
}
