// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{fs, path::Path, sync::Mutex, time::Instant};

use sea_orm::{DatabaseBackend, FromQueryResult, Statement};

use crate::{
    auth::error::AuthError,
    dto::system_metrics::{ContainerMetrics, DatabaseMetrics, DiskMetrics, MachineMetrics},
    state::SharedState,
};

#[derive(Debug, FromQueryResult)]
struct ConnectionStatsRow {
    total_connections: i64,
    active_connections: i64,
    idle_connections: i64,
}

#[derive(Debug, FromQueryResult)]
struct DatabaseSizeRow {
    database_size_bytes: i64,
}

#[derive(Debug, FromQueryResult)]
struct DatabaseStatRow {
    numbackends: i64,
    xact_commit: i64,
    xact_rollback: i64,
    blks_read: i64,
    blks_hit: i64,
    tup_returned: i64,
    tup_fetched: i64,
    tup_inserted: i64,
    tup_updated: i64,
    tup_deleted: i64,
}

// Read from /proc and statvfs on Linux, with the meanings sysinfo used; elsewhere values stay zero.
pub fn collect_machine_metrics() -> MachineMetrics {
    let memory = fs::read_to_string("/proc/meminfo")
        .map(|text| parse_meminfo(&text))
        .unwrap_or_default();
    let (load_1m, load_5m, load_15m) = fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| parse_loadavg(&text))
        .unwrap_or_default();
    MachineMetrics {
        cpu_usage_percent: cpu_usage_percent(),
        total_memory_bytes: memory.total,
        used_memory_bytes: memory.total.saturating_sub(memory.available),
        free_memory_bytes: memory.free,
        total_swap_bytes: memory.swap_total,
        used_swap_bytes: memory.swap_total.saturating_sub(memory.swap_free),
        uptime_seconds: fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|text| parse_uptime(&text))
            .unwrap_or_default(),
        load_average_1m: load_1m,
        load_average_5m: load_5m,
        load_average_15m: load_15m,
        disks: fs::read_to_string("/proc/mounts")
            .map(|text| {
                mounted_disks(&text)
                    .into_iter()
                    .map(|mount_point| {
                        let (total_space_bytes, available_space_bytes) =
                            disk_space(&mount_point).unwrap_or_default();
                        DiskMetrics {
                            mount_point,
                            total_space_bytes,
                            available_space_bytes,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Memory {
    total: u64,
    free: u64,
    available: u64,
    swap_total: u64,
    swap_free: u64,
}

fn parse_meminfo(text: &str) -> Memory {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024))
    };
    let free = field("MemFree").unwrap_or_default();
    // Kernels before 3.14 have no MemAvailable; estimate it as sysinfo does.
    let available = field("MemAvailable").unwrap_or_else(|| {
        free.saturating_add(field("Buffers").unwrap_or_default())
            .saturating_add(field("Cached").unwrap_or_default())
            .saturating_add(field("SReclaimable").unwrap_or_default())
            .saturating_sub(field("Shmem").unwrap_or_default())
    });
    Memory {
        total: field("MemTotal").unwrap_or_default(),
        free,
        available,
        swap_total: field("SwapTotal").unwrap_or_default(),
        swap_free: field("SwapFree").unwrap_or_default(),
    }
}

fn parse_loadavg(text: &str) -> Option<(f64, f64, f64)> {
    let mut values = text.split_whitespace().map(str::parse::<f64>);
    Some((
        values.next()?.ok()?,
        values.next()?.ok()?,
        values.next()?.ok()?,
    ))
}

fn parse_uptime(text: &str) -> Option<u64> {
    text.split('.').next()?.trim().parse().ok()
}

// The aggregate "cpu" line of /proc/stat as (busy, total) jiffies.
fn parse_cpu_times(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let [user, nice, system, idle, iowait, irq, softirq, steal] = values.try_into().ok()?;
    let busy = user + nice + system + irq + softirq + steal;
    Some((busy, busy + idle + iowait))
}

// Usage since the previous call (since boot on the first), so a request never has to wait for a
// second sample.
fn cpu_usage_percent() -> f32 {
    static PREVIOUS: Mutex<Option<(u64, u64)>> = Mutex::new(None);
    // Sampled under the lock, so concurrent requests store their samples in reading order.
    let Ok(mut previous) = PREVIOUS.lock() else {
        return 0.0;
    };
    let Some(current) = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|text| parse_cpu_times(&text))
    else {
        return 0.0;
    };
    cpu_usage_between(previous.replace(current).unwrap_or((0, 0)), current)
}

// The kernel may report a smaller iowait than before, so the ratio is clamped to 0-100 as
// sysinfo does.
fn cpu_usage_between(previous: (u64, u64), current: (u64, u64)) -> f32 {
    let busy = current.0.saturating_sub(previous.0);
    let total = current.1.saturating_sub(previous.1);
    if total == 0 {
        return 0.0;
    }
    (busy as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32
}

// Mounted filesystems as sysinfo lists them: pseudo and network filesystems, /sys, /proc and /run
// (except /run/media) are left out; a mount point is listed once.
fn mounted_disks(mounts: &str) -> Vec<String> {
    let mut seen: Vec<(String, String, String)> = Vec::new();
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(spec), Some(file), Some(kind)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let file = file
            .replace("\\134", "\\")
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n");
        let ignored_kind = matches!(
            kind,
            "rootfs"
                | "sysfs"
                | "proc"
                | "devtmpfs"
                | "cgroup"
                | "cgroup2"
                | "pstore"
                | "squashfs"
                | "rpc_pipefs"
                | "iso9660"
                | "devpts"
                | "hugetlbfs"
                | "mqueue"
                | "tmpfs"
                | "cifs"
                | "nfs"
                | "nfs4"
                | "autofs"
        );
        let ignored_path = file.starts_with("/sys")
            || file.starts_with("/proc")
            || (file.starts_with("/run") && !file.starts_with("/run/media"))
            || spec.starts_with("sunrpc");
        let key = (spec.to_string(), file.clone(), kind.to_string());
        if !ignored_kind && !ignored_path && !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen.into_iter().map(|(_, file, _)| file).collect()
}

#[cfg(unix)]
pub fn disk_space(mount_point: &str) -> Option<(u64, u64)> {
    let path = std::ffi::CString::new(mount_point).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated and stat is a valid out-pointer; it is read only on success.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    // POSIX counts f_blocks and f_bavail in f_frsize units; f_bsize is only the preferred I/O size.
    let fragment_size = stat.f_frsize as u64;
    let total = fragment_size.saturating_mul(stat.f_blocks as u64);
    (total > 0).then(|| (total, fragment_size.saturating_mul(stat.f_bavail as u64)))
}

#[cfg(not(unix))]
pub fn disk_space(_mount_point: &str) -> Option<(u64, u64)> {
    None
}

/// Memory this process may use: the container's limit, or the machine's memory if that is lower.
pub fn memory_limit_bytes() -> Option<u64> {
    let machine = fs::read_to_string("/proc/meminfo")
        .ok()
        .map(|text| parse_meminfo(&text).total)
        .filter(|&total| total > 0);
    collect_container_metrics()
        .memory_limit_bytes
        .into_iter()
        .chain(machine)
        .min()
}

pub fn collect_container_metrics() -> ContainerMetrics {
    let inside_container = is_inside_container();
    let cgroup_v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    let cgroup_version = if cgroup_v2 {
        Some("v2".to_string())
    } else if Path::new("/sys/fs/cgroup").exists() {
        Some("v1".to_string())
    } else {
        None
    };

    let (memory_usage_bytes, memory_limit_bytes, cpu_quota_cores, cpu_usage_seconds) = if cgroup_v2
    {
        (
            read_u64("/sys/fs/cgroup/memory.current"),
            read_u64_maybe_max("/sys/fs/cgroup/memory.max"),
            read_cpu_quota_v2("/sys/fs/cgroup/cpu.max"),
            read_cpu_usage_seconds_v2("/sys/fs/cgroup/cpu.stat"),
        )
    } else {
        (
            read_u64("/sys/fs/cgroup/memory/memory.usage_in_bytes"),
            read_u64_maybe_max("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
            read_cpu_quota_v1(
                "/sys/fs/cgroup/cpu/cpu.cfs_quota_us",
                "/sys/fs/cgroup/cpu/cpu.cfs_period_us",
            ),
            read_cpu_usage_seconds_v1("/sys/fs/cgroup/cpuacct/cpuacct.usage"),
        )
    };

    let memory_available_bytes = match (memory_limit_bytes, memory_usage_bytes) {
        (Some(limit), Some(usage)) if limit > usage => Some(limit - usage),
        _ => None,
    };

    ContainerMetrics {
        inside_container,
        cgroup_version,
        memory_limit_bytes,
        memory_usage_bytes,
        memory_available_bytes,
        cpu_quota_cores,
        cpu_usage_seconds,
    }
}

pub async fn collect_database_metrics(
    app_state: &SharedState,
) -> Result<DatabaseMetrics, AuthError> {
    let db = &app_state.database;

    let latency_started = Instant::now();
    db.ping().await.map_err(|e| {
        eprintln!("system metrics db ping error: {e}");
        AuthError::DbTimeout
    })?;
    let roundtrip_latency_ms = Some(latency_started.elapsed().as_secs_f64() * 1000.0);

    let conn_stats = ConnectionStatsRow::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        r#"SELECT
            COUNT(*)::bigint AS total_connections,
            COUNT(*) FILTER (WHERE state = 'active')::bigint AS active_connections,
            COUNT(*) FILTER (WHERE state = 'idle')::bigint AS idle_connections
        FROM pg_stat_activity WHERE datname = current_database()"#,
    ))
    .one(db)
    .await
    .ok()
    .flatten();

    let db_size = DatabaseSizeRow::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT pg_database_size(current_database())::bigint AS database_size_bytes",
    ))
    .one(db)
    .await
    .ok()
    .flatten();

    let db_stat = DatabaseStatRow::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        r#"SELECT
            numbackends::bigint, xact_commit::bigint, xact_rollback::bigint,
            blks_read::bigint, blks_hit::bigint, tup_returned::bigint,
            tup_fetched::bigint, tup_inserted::bigint, tup_updated::bigint, tup_deleted::bigint
        FROM pg_stat_database WHERE datname = current_database()"#,
    ))
    .one(db)
    .await
    .ok()
    .flatten();

    Ok(DatabaseMetrics {
        roundtrip_latency_ms,
        total_connections: conn_stats.as_ref().map(|r| r.total_connections),
        active_connections: conn_stats.as_ref().map(|r| r.active_connections),
        idle_connections: conn_stats.as_ref().map(|r| r.idle_connections),
        database_size_bytes: db_size.map(|r| r.database_size_bytes),
        numbackends: db_stat.as_ref().map(|r| r.numbackends),
        xact_commit: db_stat.as_ref().map(|r| r.xact_commit),
        xact_rollback: db_stat.as_ref().map(|r| r.xact_rollback),
        blks_read: db_stat.as_ref().map(|r| r.blks_read),
        blks_hit: db_stat.as_ref().map(|r| r.blks_hit),
        tup_returned: db_stat.as_ref().map(|r| r.tup_returned),
        tup_fetched: db_stat.as_ref().map(|r| r.tup_fetched),
        tup_inserted: db_stat.as_ref().map(|r| r.tup_inserted),
        tup_updated: db_stat.as_ref().map(|r| r.tup_updated),
        tup_deleted: db_stat.as_ref().map(|r| r.tup_deleted),
    })
}

fn is_inside_container() -> bool {
    if Path::new("/.dockerenv").exists() {
        return true;
    }
    fs::read_to_string("/proc/1/cgroup")
        .ok()
        .map(|v| {
            let lowered = v.to_lowercase();
            lowered.contains("docker")
                || lowered.contains("kubepods")
                || lowered.contains("containerd")
                || lowered.contains("podman")
        })
        .unwrap_or(false)
}

fn read_u64(path: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

fn read_u64_maybe_max(path: &str) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    let value = raw.trim();
    if value.eq_ignore_ascii_case("max") {
        return None;
    }
    value.parse::<u64>().ok()
}

fn read_cpu_quota_v2(path: &str) -> Option<f64> {
    let raw = fs::read_to_string(path).ok()?;
    let mut parts = raw.split_whitespace();
    let quota = parts.next()?;
    let period = parts.next()?.parse::<f64>().ok()?;
    if quota.eq_ignore_ascii_case("max") || period <= 0.0 {
        return None;
    }
    let quota = quota.parse::<f64>().ok()?;
    Some(quota / period)
}

fn read_cpu_usage_seconds_v2(path: &str) -> Option<f64> {
    let raw = fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next()? == "usage_usec" {
            let usage_usec = parts.next()?.parse::<f64>().ok()?;
            return Some(usage_usec / 1_000_000.0);
        }
    }
    None
}

fn read_cpu_quota_v1(quota_path: &str, period_path: &str) -> Option<f64> {
    let quota = read_u64(quota_path)? as f64;
    let period = read_u64(period_path)? as f64;
    if period <= 0.0 {
        return None;
    }
    Some(quota / period)
}

fn read_cpu_usage_seconds_v1(path: &str) -> Option<f64> {
    let usage_ns = read_u64(path)? as f64;
    Some(usage_ns / 1_000_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_uses_available_memory_for_used_and_falls_back_like_sysinfo() {
        let text = "MemTotal:       16000 kB\nMemFree:         4000 kB\nMemAvailable:   10000 kB\n\
                    Buffers:          500 kB\nCached:          3000 kB\nSwapTotal:       2000 kB\nSwapFree:        1500 kB\n";
        assert_eq!(
            parse_meminfo(text),
            Memory {
                total: 16000 * 1024,
                free: 4000 * 1024,
                available: 10000 * 1024,
                swap_total: 2000 * 1024,
                swap_free: 1500 * 1024,
            }
        );
        let old_kernel = "MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 200 kB\n\
                          SReclaimable: 30 kB\nShmem: 20 kB\n";
        assert_eq!(parse_meminfo(old_kernel).available, 360 * 1024);
        assert_eq!(parse_meminfo(""), Memory::default());
    }

    #[test]
    fn load_uptime_and_cpu_lines_are_parsed() {
        assert_eq!(
            parse_loadavg("0.52 0.58 0.59 1/389 12345\n"),
            Some((0.52, 0.58, 0.59))
        );
        assert_eq!(parse_loadavg("bad"), None);
        assert_eq!(parse_uptime("350735.47 234388.90\n"), Some(350735));
        let stat = "cpu  100 5 50 800 20 3 2 10 0 0\ncpu0 1 2 3 4 5 6 7 8 0 0\n";
        assert_eq!(parse_cpu_times(stat), Some((170, 990)));
        assert_eq!(cpu_usage_between((170, 990), (270, 1190)), 50.0);
        assert_eq!(cpu_usage_between((170, 990), (170, 990)), 0.0);
        // iowait fell by 60 jiffies: 100 busy over a total that only grew by 40.
        assert_eq!(cpu_usage_between((170, 990), (270, 1030)), 100.0);
        assert_eq!(cpu_usage_between((270, 1030), (170, 990)), 0.0);
    }

    #[test]
    fn disks_skip_pseudo_filesystems_and_list_each_mount_once() {
        let mounts = "\
overlay / overlay rw,relatime 0 0
proc /proc proc rw 0 0
tmpfs /dev tmpfs rw 0 0
sysfs /sys sysfs ro 0 0
cgroup /sys/fs/cgroup cgroup2 ro 0 0
/dev/sda1 /etc/hosts ext4 rw 0 0
/dev/sda1 /etc/hosts ext4 rw 0 0
/dev/sdb1 /data\\040files xfs rw 0 0
tmpfs /run/secrets tmpfs ro 0 0
/dev/sdc1 /run/media/usb vfat rw 0 0
server:/x /mnt/nfs nfs4 rw 0 0
";
        assert_eq!(
            mounted_disks(mounts),
            ["/", "/etc/hosts", "/data files", "/run/media/usb"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_root_filesystem_reports_space() {
        let (total, available) = disk_space("/").unwrap();
        assert!(total > 0 && available <= total);
        assert!(disk_space("/definitely/not/mounted\u{0}").is_none());
    }
}
