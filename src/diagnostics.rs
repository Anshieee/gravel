//! On-demand diagnostics for the server and its live descendants.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::server::iso_utc;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Process {
    pub pid: u32,
    pub start_time_ms: u64,
    pub ppid: u32,
    pub pgid: Option<i64>,
    pub status: String,
    pub cpu_percent: f64,
    pub rss_bytes: u64,
    pub elapsed: String,
    pub command: String,
    pub depth: usize,
    pub child_pids: Vec<u32>,
}

#[derive(Debug, Serialize)]
pub(crate) struct DiagnosticError {
    pub message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProcessDiagnostics {
    pub server_pid: u32,
    pub read_at: String,
    pub process_count: usize,
    pub total_rss_bytes: u64,
    pub total_cpu_percent: f64,
    pub processes: Vec<Process>,
    pub error: Option<DiagnosticError>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) enum ProcessSignal {
    #[serde(rename = "SIGINT")]
    Interrupt,
    #[serde(rename = "SIGKILL")]
    Kill,
    #[serde(rename = "SIGTERM")]
    Terminate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignalInput {
    pub pid: u32,
    pub start_time_ms: u64,
    pub signal: ProcessSignal,
}

/// Start time of a live process in epoch milliseconds (Linux `/proc`),
/// for pidfd-verified signalling of processes we did not spawn (for
/// example discovered local servers). `None` on other platforms or when
/// the process is gone.
#[cfg(target_os = "linux")]
pub(crate) fn process_start_time_ms(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    // Fields after `comm` start at field 3 (state); starttime is field 22.
    let start_ticks: u64 = fields.get(19)?.parse().ok()?;
    let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
    let boot_secs: u64 = proc_stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?.trim().parse().ok()?;
    let ticks_per_second = 100u64;
    Some(boot_secs * 1000 + start_ticks * 1000 / ticks_per_second)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_start_time_ms(_pid: u32) -> Option<u64> {
    None
}

/// One `/proc` process-table row for stoppable-group decisions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProcTableRow {
    pub ppid: u32,
    pub pgid: u32,
    pub start_time_ms: u64,
}

/// Snapshot of the Linux process table keyed by pid (empty elsewhere).
#[cfg(target_os = "linux")]
pub(crate) fn process_table() -> std::collections::HashMap<u32, ProcTableRow> {
    let boot_secs: u64 = std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("btime "))
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    let mut table = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return table;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        let parse = |index: usize| fields.get(index).and_then(|v| v.parse::<u32>().ok());
        let (Some(ppid), Some(pgid), Some(start_ticks)) =
            (parse(1), parse(2), parse(19))
        else {
            continue;
        };
        table.insert(
            pid,
            ProcTableRow {
                ppid,
                pgid,
                start_time_ms: boot_secs * 1000 + u64::from(start_ticks) * 10,
            },
        );
    }
    table
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_table() -> std::collections::HashMap<u32, ProcTableRow> {
    std::collections::HashMap::new()
}

/// Signal a whole process group (`kill(-pgid)`). Refuses our own group
/// and pid 0/1 (upstream `signalProcessGroup` guards).
#[cfg(target_os = "linux")]
pub(crate) fn signal_process_group(pgid: u32, signal: ProcessSignal) -> Result<(), String> {
    if pgid <= 1 {
        return Err(format!("kill ESRCH: not a spawned process group ({pgid})"));
    }
    let own_group = unsafe { libc::getpgrp() } as u32;
    if pgid == own_group {
        return Err("Refusing to signal this server's process group.".to_string());
    }
    let signal = match signal {
        ProcessSignal::Interrupt => libc::SIGINT,
        ProcessSignal::Terminate => libc::SIGTERM,
        ProcessSignal::Kill => libc::SIGKILL,
    };
    let result = unsafe { libc::kill(-(pgid as i32), signal) };
    if result < 0 {
        return Err(format!(
            "Could not signal process group {pgid}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn signal_process_group(_pgid: u32, _signal: ProcessSignal) -> Result<(), String> {
    Err("unsupported: process-group signalling is not supported on this platform".to_string())
}

pub(crate) async fn signal(input: SignalInput) -> Result<(), String> {
    tokio::task::spawn_blocking(move || platform::signal(std::process::id(), input))
        .await
        .map_err(|error| format!("Could not signal the process: {error}"))?
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostResources {
    pub sampled_at: u64,
    pub cpu_utilization: Option<f64>,
    pub cpu_count: usize,
    pub available_memory_bytes: u64,
    pub total_memory_bytes: u64,
}

pub(crate) struct Snapshot {
    pub processes: ProcessDiagnostics,
    pub server_cpu_percent: Option<f64>,
    pub server_rss_bytes: Option<u64>,
    pub read_bytes_per_second: Option<f64>,
    pub write_bytes_per_second: Option<f64>,
    pub host: HostResources,
    /// Cumulative per-process counters (including the server itself,
    /// which `processes` excludes) for the telemetry history ring.
    pub process_totals: Vec<ProcessTotal>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProcessTotal {
    pub pid: u32,
    pub start_time_ms: u64,
    pub cpu_time_ms: u64,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
}

#[derive(Default)]
struct Sample {
    processes: BTreeMap<u32, ProcessSample>,
    host_cpu: Option<(u64, u64)>,
    memory: Option<(u64, u64)>,
    boot_ms: Option<u64>,
    ticks_per_second: Option<u64>,
    error: Option<DiagnosticError>,
}

struct ProcessSample {
    pid: u32,
    parent: u32,
    group: i64,
    command: String,
    status: char,
    start_ticks: u64,
    cpu_ticks: u64,
    rss_bytes: u64,
    depth: usize,
    io: Option<(u64, u64)>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) async fn sample() -> Snapshot {
    let server_pid = std::process::id();
    let previous = read_sample(server_pid).await;
    let started = Instant::now();
    tokio::time::sleep(SAMPLE_INTERVAL).await;
    let current = read_sample(server_pid).await;
    snapshot_from_samples(previous, current, server_pid, started.elapsed())
}

#[cfg(target_os = "linux")]
pub(crate) struct LocalProcess {
    pub parent: u32,
    pub name: String,
    start_ticks: u64,
}

#[cfg(target_os = "linux")]
impl LocalProcess {
    pub(crate) fn still_live(&self, pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| platform::process_stat(&stat, pid, 0, 1))
            .is_some_and(|process| {
                process.start_ticks == self.start_ticks && !matches!(process.status, 'Z' | 'X')
            })
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn local_processes() -> BTreeMap<u32, LocalProcess> {
    platform::sample(std::process::id())
        .processes
        .into_iter()
        .map(|(pid, process)| {
            (pid, LocalProcess {
                parent: process.parent,
                name: process.command,
                start_ticks: process.start_ticks,
            })
        })
        .collect()
}

async fn read_sample(server_pid: u32) -> Sample {
    tokio::task::spawn_blocking(move || platform::sample(server_pid))
        .await
        .unwrap_or_else(|error| Sample {
            error: Some(DiagnosticError {
                message: format!("Process collection failed: {error}"),
            }),
            ..Sample::default()
        })
}

fn snapshot_from_samples(
    previous: Sample,
    current: Sample,
    server_pid: u32,
    interval: Duration,
) -> Snapshot {
    let now = now_ms();
    let seconds = interval.as_secs_f64().max(0.001);
    let ticks_per_second = current.ticks_per_second.unwrap_or(1) as f64;
    let prior = |row: &ProcessSample| {
        previous
            .processes
            .get(&row.pid)
            .filter(|prior| prior.start_ticks == row.start_ticks)
    };
    let cpu_percent = |row: &ProcessSample| {
        prior(row).map_or(0.0, |old| {
            row.cpu_ticks.saturating_sub(old.cpu_ticks) as f64 / ticks_per_second / seconds * 100.0
        })
    };
    let mut child_pids = BTreeMap::<u32, Vec<u32>>::new();
    let mut rates: Option<(f64, f64)> = None;
    for row in current.processes.values() {
        if row.pid != server_pid {
            child_pids.entry(row.parent).or_default().push(row.pid);
        }
        if let Some(((last_read, last_write), (read, write))) =
            prior(row).and_then(|old| old.io).zip(row.io)
        {
            let (total_read, total_write) = rates.get_or_insert((0.0, 0.0));
            *total_read += read.saturating_sub(last_read) as f64 / seconds;
            *total_write += write.saturating_sub(last_write) as f64 / seconds;
        }
    }

    let server = current.processes.get(&server_pid);
    let process_totals: Vec<ProcessTotal> = current
        .processes
        .values()
        .map(|row| ProcessTotal {
            pid: row.pid,
            start_time_ms: process_start_ms(&current, row).unwrap_or(now),
            cpu_time_ms: (row.cpu_ticks as f64 * 1000.0 / ticks_per_second) as u64,
            io_read_bytes: row.io.map(|(read, _)| read),
            io_write_bytes: row.io.map(|(_, write)| write),
        })
        .collect();
    let processes: Vec<_> = current
        .processes
        .values()
        .filter(|row| row.pid != server_pid)
        .map(|row| {
            let start_time_ms = process_start_ms(&current, row).unwrap_or(now);
            Process {
                pid: row.pid,
                start_time_ms,
                ppid: row.parent,
                pgid: Some(row.group),
                status: row.status.to_string(),
                cpu_percent: cpu_percent(row),
                rss_bytes: row.rss_bytes,
                elapsed: elapsed(now.saturating_sub(start_time_ms) / 1_000),
                command: row.command.clone(),
                depth: row.depth.saturating_sub(1),
                child_pids: child_pids.remove(&row.pid).unwrap_or_default(),
            }
        })
        .collect();
    let cpu_utilization = previous.host_cpu.zip(current.host_cpu).and_then(
        |((old_total, old_idle), (total, idle))| {
            let ticks = total.saturating_sub(old_total);
            let active = ticks.saturating_sub(idle.saturating_sub(old_idle));
            (ticks > 0).then(|| active as f64 / ticks as f64)
        },
    );
    let (available_memory_bytes, total_memory_bytes) = current.memory.unwrap_or_default();
    Snapshot {
        processes: ProcessDiagnostics {
            server_pid,
            read_at: iso_utc((now / 1_000) as i64),
            process_count: processes.len(),
            total_rss_bytes: processes.iter().map(|process| process.rss_bytes).sum(),
            total_cpu_percent: processes.iter().map(|process| process.cpu_percent).sum(),
            processes,
            error: current.error,
        },
        server_cpu_percent: server.map(cpu_percent),
        server_rss_bytes: server.map(|row| row.rss_bytes),
        read_bytes_per_second: rates.map(|rate| rate.0),
        write_bytes_per_second: rates.map(|rate| rate.1),
        process_totals,
        host: HostResources {
            sampled_at: now,
            cpu_utilization,
            cpu_count: std::thread::available_parallelism().map_or(0, |count| count.get()),
            available_memory_bytes,
            total_memory_bytes,
        },
    }
}

fn process_start_ms(sample: &Sample, row: &ProcessSample) -> Option<u64> {
    let elapsed = u128::from(row.start_ticks) * 1_000 / u128::from(sample.ticks_per_second?);
    Some(sample.boot_ms?.saturating_add(u64::try_from(elapsed).ok()?))
}

fn elapsed(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3_600, seconds / 60 % 60),
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{
        collections::{BTreeSet, VecDeque},
        fs,
        io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        path::Path,
    };

    use super::*;

    const MAX_PROCESSES: usize = 2_048;

    pub(super) fn signal(server_pid: u32, input: SignalInput) -> Result<(), String> {
        let pid = input.pid;
        if pid == server_pid {
            return Err("Refusing to signal the T3 server process.".into());
        }
        let target = libc::pid_t::try_from(pid)
            .ok()
            .filter(|pid| *pid > 1)
            .ok_or_else(|| "Process ID is out of range.".to_string())?;
        // Pin the kernel's process identity before verifying the selected
        // process. If that process exits, sending through this fd fails
        // even when the numeric PID has already been reused.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, target, 0_u32) };
        if raw < 0 {
            return Err(format!("Could not open process {pid}: {}", io::Error::last_os_error()));
        }
        // pidfd_open returned a new descriptor owned by this call.
        let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
        let current = sample(server_pid);
        let selected = current.processes.get(&pid).is_some_and(|row| {
            !matches!(row.status, 'Z' | 'X')
                && process_start_ms(&current, row) == Some(input.start_time_ms)
        });
        if !selected {
            return Err(format!("Process {pid} no longer matches a live T3 descendant."));
        }
        let signal = match input.signal {
            ProcessSignal::Interrupt => libc::SIGINT,
            ProcessSignal::Terminate => libc::SIGTERM,
            ProcessSignal::Kill => libc::SIGKILL,
        };
        // A null siginfo pointer requests the kernel's default metadata.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0_u32,
            )
        };
        if result < 0 {
            return Err(format!("Could not signal process {pid}: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(super) fn sample(server_pid: u32) -> Sample {
        // These sysconf keys take no pointers and read static system parameters.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let (Some(ticks_per_second), Some(page_size)) = (positive(ticks), positive(page_size))
        else {
            return Sample {
                error: Some(DiagnosticError {
                    message: "Linux clock or page size is unavailable".into(),
                }),
                ..Sample::default()
            };
        };
        let host_stat = fs::read_to_string("/proc/stat").unwrap_or_default();
        let boot_ms = host_stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))
            .and_then(|value| value.parse::<u64>().ok())
            .map(|seconds| seconds.saturating_mul(1_000));
        let memory = fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
            Some((
                memory_value(&text, "MemAvailable:")?,
                memory_value(&text, "MemTotal:")?,
            ))
        });
        let mut result = Sample {
            host_cpu: host_cpu(&host_stat),
            memory,
            boot_ms,
            ticks_per_second: Some(ticks_per_second),
            ..Sample::default()
        };
        let mut pending = VecDeque::from([(server_pid, None, 0)]);
        while let Some((pid, expected_parent, depth)) = pending.pop_front() {
            if result.processes.contains_key(&pid) {
                continue;
            }
            if result.processes.len() >= MAX_PROCESSES {
                result.error = Some(DiagnosticError {
                    message: format!(
                        "Process collection reached the {MAX_PROCESSES} process limit"
                    ),
                });
                break;
            }
            let directory = Path::new("/proc").join(pid.to_string());
            let Some(text) = fs::read_to_string(directory.join("stat")).ok() else {
                continue;
            };
            let Some(mut row) = process_stat(&text, pid, depth, page_size) else {
                continue;
            };
            if expected_parent.is_some_and(|parent| parent != row.parent) {
                continue;
            }
            row.io = fs::read_to_string(directory.join("io"))
                .ok()
                .and_then(|text| {
                    Some((
                        io_value(&text, "read_bytes:")?,
                        io_value(&text, "write_bytes:")?,
                    ))
                });
            pending.extend(
                children(&directory)
                    .into_iter()
                    .map(|child| (child, Some(pid), depth + 1)),
            );
            result.processes.insert(pid, row);
        }
        if !result.processes.contains_key(&server_pid) {
            result.error = Some(DiagnosticError {
                message: "The server process could not be read from /proc".into(),
            });
        }
        result
    }

    fn positive(value: libc::c_long) -> Option<u64> {
        (value > 0).then_some(value as u64)
    }

    fn children(directory: &Path) -> BTreeSet<u32> {
        fs::read_dir(directory.join("task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|task| fs::read_to_string(task.path().join("children")).ok())
            .flat_map(|text| {
                text.split_whitespace()
                    .filter_map(|pid| pid.parse().ok())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub(super) fn process_stat(
        text: &str,
        pid: u32,
        depth: usize,
        page_size: u64,
    ) -> Option<ProcessSample> {
        let (_, named) = text.split_once('(')?;
        let (command, stat) = named.rsplit_once(')')?;
        // The remaining fields start with state (field 3 of proc_pid_stat).
        let fields = stat.split_whitespace().take(22).collect::<Vec<_>>();
        let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
        Some(ProcessSample {
            pid,
            parent: fields.get(1)?.parse().ok()?,
            group: fields.get(2)?.parse().ok()?,
            command: if command.trim().is_empty() {
                "Unknown".into()
            } else {
                command.trim().into()
            },
            status: fields.first()?.chars().next()?,
            cpu_ticks: number(11)?.saturating_add(number(12)?),
            start_ticks: number(19)?,
            rss_bytes: (fields.get(21)?.parse::<i64>().ok()?.max(0) as u64)
                .saturating_mul(page_size),
            depth,
            io: None,
        })
    }

    fn host_cpu(stat: &str) -> Option<(u64, u64)> {
        let fields = stat
            .lines()
            .find_map(|line| line.strip_prefix("cpu "))?
            .split_whitespace()
            .take(8)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let idle = fields.get(3)?.saturating_add(*fields.get(4)?);
        Some((fields.into_iter().fold(0_u64, u64::saturating_add), idle))
    }

    fn memory_value(text: &str, name: &str) -> Option<u64> {
        io_value(text, name).map(|kib| kib.saturating_mul(1024))
    }

    fn io_value(text: &str, name: &str) -> Option<u64> {
        text.lines()
            .find_map(|line| line.strip_prefix(name))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::*;

    pub(super) fn sample(_server_pid: u32) -> Sample {
        Sample {
            error: Some(DiagnosticError {
                message: "Live process collection is unavailable on this platform".into(),
            }),
            ..Sample::default()
        }
    }

    pub(super) fn signal(_server_pid: u32, _input: SignalInput) -> Result<(), String> {
        Err("Process signals are unavailable on this platform.".into())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn process_stat_handles_spaces_and_parentheses_in_the_command() {
        let stat = "7 (my (child) process) S 3 4 0 0 0 0 0 0 0 0 12 8 0 0 0 0 0 0 109 0 4";
        let process = platform::process_stat(stat, 7, 1, 4096).expect("valid proc stat");
        assert_eq!(process.command, "my (child) process");
        assert_eq!(process.parent, 3);
        assert_eq!(process.cpu_ticks, 20);
        assert_eq!(process.start_ticks, 109);
        assert_eq!(process.rss_bytes, 16_384);
    }

    #[tokio::test]
    async fn collects_a_live_descendant_and_excludes_the_server_from_child_totals() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("5")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn scratch child");
        let pid = child.id().expect("scratch child PID");
        let snapshot = sample().await;
        child.kill().await.expect("stop scratch child");
        assert!(snapshot.processes.error.is_none());
        assert!(snapshot.server_rss_bytes.is_some());
        assert!(
            !snapshot
                .processes
                .processes
                .iter()
                .any(|row| row.pid == snapshot.processes.server_pid)
        );
        let row = snapshot
            .processes
            .processes
            .iter()
            .find(|row| row.pid == pid)
            .expect("scratch child");
        assert_eq!(row.ppid, snapshot.processes.server_pid);
        assert_eq!(row.command, "sleep");
        assert_eq!(row.depth, 0);
        assert!(row.start_time_ms > 0);
    }
}
