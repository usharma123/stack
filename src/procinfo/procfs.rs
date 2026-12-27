//! What the text of Linux's `/proc` files says about a process, its PID namespace and the mount.

use super::Process;

/// The PID reported as the first field of `/proc/self/stat`, used on Linux to verify that
/// `/proc` matches this process's PID namespace.
pub(super) fn parse_proc_self_pid(stat: &str) -> Option<u32> {
    stat.split(' ').next()?.parse().ok()
}

/// The `NSpid:` list from `/proc/self/status` (PIDs from `/proc`'s namespace down to this
/// process's own PID namespace).
fn parse_nspid_line(status: &str) -> Option<Vec<u32>> {
    let line = status.lines().find(|l| l.starts_with("NSpid:"))?;
    let rest = line.strip_prefix("NSpid:")?.trim();
    if rest.is_empty() {
        return None;
    }
    rest.split_whitespace().map(|s| s.parse::<u32>().ok()).collect()
}

/// Verify that `/proc` belongs to this exact PID namespace (not an ancestor namespace, even
/// when the process happens to have the same numeric PID in both namespaces).
pub(super) fn verify_proc_namespace_fields(stat: &str, status: &str, actual_pid: u32, has_pid_ns: bool) -> Result<(), String> {
    let proc_pid = parse_proc_self_pid(stat).ok_or_else(|| "cannot parse /proc/self/stat to verify PID namespace".to_string())?;
    if proc_pid != actual_pid {
        return Err(format!("/proc does not match this process's PID namespace (/proc/self reports PID {proc_pid}, expected {actual_pid})"));
    }
    match parse_nspid_line(status) {
        Some(levels) => {
            if levels.len() != 1 || levels[0] != actual_pid {
                return Err(format!(
                    "/proc does not match this process's PID namespace (/proc/self/status reports NSpid {levels:?}, expected [{actual_pid}])"
                ));
            }
            Ok(())
        }
        None if has_pid_ns => Err("cannot verify /proc PID namespace (NSpid missing from /proc/self/status)".into()),
        None => Ok(()),
    }
}

/// Parse the fields of `/proc/<pid>/stat` that determine thread-group identity and liveness:
/// `(state, ppid, pgrp, num_threads, starttime)`.
/// The command name is parenthesized and may contain anything, so fields follow the last `) `.
fn parse_linux_stat(stat: &str) -> Option<(&str, u32, u32, u64, u64)> {
    let fields: Vec<&str> = stat.get(stat.rfind(')')? + 2..)?.split(' ').collect();
    let state = *fields.first()?;
    let parent = fields.get(1)?.parse().ok()?;
    let group = fields.get(2)?.parse().ok()?;
    let num_threads = fields.get(17)?.parse().ok()?;
    let started = fields.get(19)?.parse().ok()?;
    Some((state, parent, group, num_threads, started))
}

/// Build a [`Process`] from `/proc/<pid>/stat`, treating a zombie thread-group leader (`Z`/`X`)
/// with live sibling threads (`num_threads > 1`) as a live thread group rather than exited. A
/// `Z`/`X` leader with `num_threads == 0` returns `None`.
pub(super) fn parse_linux_stat_process(pid: u32, stat: &str) -> Option<Process> {
    let (state, parent, group, num_threads, started) = parse_linux_stat(stat)?;
    if matches!(state, "Z" | "X" | "x") && num_threads <= 1 {
        return None;
    }
    Some(Process { pid, parent, group, started })
}

/// Whether `/proc/<pid>/stat` describes a fully dead zombie thread group (state `Z`/`X` with
/// `num_threads == 1`, meaning no live sibling threads remain). Returns `Some(false)` if the
/// leader is live OR has live sibling threads (`num_threads > 1`), and `None` when the stat
/// record or thread count cannot be verified (failing closed).
pub(super) fn parse_linux_stat_is_dead_zombie(stat: &str) -> Option<bool> {
    let (state, _, _, num_threads, _) = parse_linux_stat(stat)?;
    if matches!(state, "Z" | "X" | "x") {
        if num_threads == 1 {
            Some(true)
        } else if num_threads > 1 {
            Some(false)
        } else {
            None
        }
    } else {
        Some(false)
    }
}

/// Extract `mnt_id:` from `/proc/self/fdinfo/<fd>`.
pub(super) fn parse_fdinfo_mnt_id(fdinfo: &str) -> Option<u64> {
    let line = fdinfo.lines().find(|l| l.starts_with("mnt_id:"))?;
    line.strip_prefix("mnt_id:")?.trim().parse().ok()
}

/// Verify from `/proc/self/mountinfo` that the active `/proc` mount is the root procfs without
/// `hidepid` visibility restrictions that could omit live members of a command's session.
///
/// Linux lists `/proc/self/mountinfo` by mount ID, which can disagree with stack ancestry when
/// `/proc` is overmounted. When `opened_mnt_id` is supplied (from `/proc/self/fdinfo/<fd>` of the
/// opened `/proc` directory), that exact mount row is checked; otherwise multiple `/proc` rows are
/// rejected as ambiguous.
pub(super) fn verify_proc_mountinfo(mountinfo: &str, opened_mnt_id: Option<u64>) -> Result<(), String> {
    let mut rows: Vec<(u64, &str, &str, &str, &str)> = Vec::new();
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let pre_fields: Vec<&str> = pre.split_whitespace().collect();
        let post_fields: Vec<&str> = post.split_whitespace().collect();
        if pre_fields.len() < 6 || post_fields.len() < 3 {
            continue;
        }
        let Ok(mount_id) = pre_fields[0].parse::<u64>() else {
            continue;
        };
        let root = pre_fields[3];
        let mount_point = pre_fields[4];
        let mount_opts = pre_fields[5];
        let fs_type = post_fields[0];
        let super_opts = post_fields[2];
        if mount_point == "/proc" {
            rows.push((mount_id, root, fs_type, mount_opts, super_opts));
        }
    }
    if rows.is_empty() {
        return Err("cannot verify /proc mount in /proc/self/mountinfo".into());
    }
    let (_, root, fs_type, mount_opts, super_opts) = match opened_mnt_id {
        Some(target_id) => rows
            .into_iter()
            .find(|(id, _, _, _, _)| *id == target_id)
            .ok_or_else(|| format!("opened /proc mount id {target_id} not found in /proc/self/mountinfo"))?,
        None => {
            if rows.len() > 1 {
                return Err("multiple /proc mounts in /proc/self/mountinfo and opened /proc mount id could not be verified".into());
            }
            rows[0]
        }
    };
    if fs_type != "proc" {
        return Err(format!("/proc is mounted as {fs_type}, not procfs"));
    }
    if root != "/" {
        return Err(format!("/proc is not mounted from procfs root ({root})"));
    }
    for opt in mount_opts.split(',').chain(super_opts.split(',')) {
        if let Some(val) = opt.strip_prefix("hidepid=") {
            if val != "0" && val != "off" {
                return Err(format!("/proc is mounted with visibility restriction ({opt})"));
            }
        } else if opt == "hidepid" {
            return Err("/proc is mounted with visibility restriction (hidepid)".into());
        }
    }
    Ok(())
}

/// The namespace number in a `/proc/<pid>/ns/pid` link's target, `pid:[4026531836]`.
pub(super) fn parse_namespace(link: &str) -> Option<u64> {
    link.strip_prefix("pid:[")?.strip_suffix(']')?.parse().ok()
}
