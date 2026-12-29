//! Keeps the music playing when the machine is busy.
//!
//! Chrome moves itself out of our systemd service into a scope of its own
//! (`app-com.google.Chrome-<pid>.scope`), so `CPUWeight=` or `Nice=` in the unit file does
//! not protect it. Once Chrome runs, this:
//!
//! - gives Chrome's scope a larger share of the CPU than other apps (downloading,
//!   decrypting and decoding), and
//! - gives Chrome's audio process, which feeds PipeWire, real-time priority. The audio
//!   thread in the page and PipeWire itself already get that from rtkit.
//!
//! Chrome starts the audio process on demand and may restart it, so this keeps checking.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

/// systemd's default is 100.
const CPU_WEIGHT: u32 = 1000;
/// Low on purpose: above every normal process, below PipeWire (83..88) and the page's
/// audio thread (8).
const RT_PRIORITY: u32 = 5;
const INTERVAL: Duration = Duration::from_secs(5);

/// Apply the priorities now and whenever Chrome or its audio process is replaced.
pub async fn guard(profile: PathBuf) {
    let mut state = Applied::default();
    loop {
        let profile = profile.clone();
        state = tokio::task::spawn_blocking(move || {
            state.check(&profile);
            state
        })
        .await
        .unwrap_or_default();
        tokio::time::sleep(INTERVAL).await;
    }
}

/// The processes already handled (or failed: each failure is reported once, not retried).
#[derive(Default)]
struct Applied {
    chrome: Option<u32>,
    audio_failed: Option<u32>,
}

impl Applied {
    fn check(&mut self, profile: &Path) {
        let procs = processes();
        let Some(chrome) = procs.iter().find(|p| is_browser(&p.cmdline, profile)) else {
            return;
        };
        if self.chrome != Some(chrome.pid) {
            match raise_weight(chrome.pid) {
                // Still in our service: Chrome has not moved to its scope yet.
                Ok(None) => {}
                Ok(Some(unit)) => {
                    info!(unit, weight = CPU_WEIGHT, "raised Chrome's CPU weight");
                    self.chrome = Some(chrome.pid);
                }
                Err(e) => {
                    warn!("cannot raise Chrome's CPU weight: {e:#}");
                    self.chrome = Some(chrome.pid);
                }
            }
        }
        for p in &procs {
            if p.ppid != chrome.pid
                || !is_audio(&p.cmdline)
                || self.audio_failed == Some(p.pid)
                || all_realtime(p.pid)
            {
                continue;
            }
            // Every thread; threads started later inherit it.
            let done = run(Command::new("chrt")
                .args(["--all-tasks", "--rr", "--pid"])
                .args([RT_PRIORITY.to_string(), p.pid.to_string()]));
            match done {
                Ok(()) => info!(
                    pid = p.pid,
                    priority = RT_PRIORITY,
                    "Chrome's audio process is real-time"
                ),
                Err(e) => {
                    warn!("cannot make Chrome's audio process real-time: {e:#}");
                    self.audio_failed = Some(p.pid);
                }
            }
        }
    }
}

struct Process {
    pid: u32,
    ppid: u32,
    cmdline: String,
}

fn processes() -> Vec<Process> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            let cmdline = std::fs::read(e.path().join("cmdline")).ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            Some(Process {
                pid,
                ppid: stat_field(&stat, 4)?,
                cmdline: String::from_utf8_lossy(&cmdline).into_owned(),
            })
        })
        .collect()
}

/// Field `n` (as numbered in proc(5), from 3 on) of a `/proc/<pid>/stat` line. The command
/// name before it is in parentheses and may contain spaces.
fn stat_field(stat: &str, n: usize) -> Option<u32> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(n - 3)?.parse().ok()
}

/// The main process of the Chrome that uses our profile. Chrome rewrites its command line
/// with spaces between the arguments, so accept those as well as NULs.
fn is_browser(cmdline: &str, profile: &Path) -> bool {
    let flag = format!("--user-data-dir={}", profile.display());
    let ours = cmdline
        .split_once(&flag)
        .is_some_and(|(_, rest)| rest.is_empty() || rest.starts_with(['\0', ' ']));
    ours && !cmdline.contains("--type=")
}

fn is_audio(cmdline: &str) -> bool {
    cmdline.contains("--utility-sub-type=audio.mojom.AudioService")
}

fn all_realtime(pid: u32) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return true; // gone
    };
    tasks
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("stat")).ok())
        // Policy: 1 = SCHED_FIFO, 2 = SCHED_RR.
        .all(|s| matches!(stat_field(&s, 41), Some(1 | 2)))
}

/// Raise the weight of Chrome's own scope. `None` while Chrome is in some other unit, which
/// is left alone: it may hold unrelated programs.
fn raise_weight(pid: u32) -> Result<Option<String>> {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let Some(unit) = own_scope(&cgroup, pid) else {
        return Ok(None);
    };
    run(Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", unit])
        .arg(format!("CPUWeight={CPU_WEIGHT}")))?;
    Ok(Some(unit.to_string()))
}

fn own_scope(cgroup: &str, pid: u32) -> Option<&str> {
    let unit = cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::"))?
        .rsplit('/')
        .next()?;
    unit.ends_with(&format!("-{pid}.scope")).then_some(unit)
}

fn run(cmd: &mut Command) -> Result<()> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd.output().with_context(|| format!("running {name}"))?;
    if !out.status.success() {
        bail!("{name}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_our_browser_process() {
        let profile = Path::new("/home/u/amm/chrome");
        let main =
            "/opt/google/chrome/chrome\0--user-data-dir=/home/u/amm/chrome\0--no-first-run\0";
        assert!(is_browser(main, profile));
        assert!(is_browser(&main.replace('\0', " "), profile));
        assert!(!is_browser(&format!("{main}--type=renderer\0"), profile));
        assert!(!is_browser(main, Path::new("/home/u/amm")));
        assert!(!is_browser("/opt/google/chrome/chrome\0", profile));
    }

    #[test]
    fn stat_fields_survive_odd_names() {
        let stat = "12 (a) b (c) S 34 5 6";
        assert_eq!(stat_field(stat, 4), Some(34));
        assert_eq!(stat_field(stat, 41), None);
    }

    #[test]
    fn touches_only_chromes_own_scope() {
        let scope = "0::/user.slice/app.slice/app-com.google.Chrome-77.scope\n";
        assert_eq!(own_scope(scope, 77), Some("app-com.google.Chrome-77.scope"));
        assert_eq!(own_scope(scope, 7), None);
        assert_eq!(
            own_scope("0::/app.slice/apple-music-mqtt.service\n", 77),
            None
        );
    }
}
