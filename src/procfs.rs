//! Process listing and the per-task bits that do not come from taskstats:
//! command line, user name, I/O priority.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;

/// Every (tgid, tid) pair currently in /proc.
pub fn list_tasks() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for e in rd.flatten() {
        let Some(tgid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        match fs::read_dir(format!("/proc/{tgid}/task")) {
            Ok(tasks) => {
                for t in tasks.flatten() {
                    if let Some(tid) = t.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                        out.push((tgid, tid));
                    }
                }
            }
            // Raced with exit, or no permission: still list the leader.
            Err(_) => out.push((tgid, tgid)),
        }
    }
    out
}

/// The command line iotop shows: argv joined by spaces, or `[comm]` for
/// kernel threads (which have an empty cmdline).
pub fn command(tgid: u32) -> String {
    if let Ok(raw) = fs::read(format!("/proc/{tgid}/cmdline")) {
        let s: String = String::from_utf8_lossy(&raw)
            .split('\0')
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !s.is_empty() {
            return s;
        }
    }
    match fs::read_to_string(format!("/proc/{tgid}/comm")) {
        Ok(c) => format!("[{}]", c.trim_end()),
        Err(_) => "<exited>".to_string(),
    }
}

/// Thread name, for the thread view (iotop appends it for non-leader threads).
pub fn thread_name(tgid: u32, tid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{tgid}/task/{tid}/comm"))
        .ok()
        .map(|s| s.trim_end().to_string())
}

#[derive(Default)]
pub struct Users {
    names: HashMap<u32, String>,
}

impl Users {
    pub fn name(&mut self, uid: u32) -> &str {
        self.names
            .entry(uid)
            .or_insert_with(|| lookup_user(uid).unwrap_or_else(|| uid.to_string()))
    }
}

fn lookup_user(uid: u32) -> Option<String> {
    // SAFETY: getpwuid_r writes only into the buffers we pass and the result
    // pointer; the returned name points into `buf`, which outlives its use.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result);
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        Some(CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned())
    }
}

/// Resolve a user given on the command line (name or numeric uid).
pub fn resolve_user(u: &str) -> Option<u32> {
    if let Ok(n) = u.parse::<u32>() {
        return Some(n);
    }
    let name = std::ffi::CString::new(u).ok()?;
    // SAFETY: as in lookup_user.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwnam_r(
            name.as_ptr(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() {
            return None;
        }
        Some(pwd.pw_uid)
    }
}

const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_CLASS_SHIFT: u32 = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoClass {
    Rt,
    Be,
    Idle,
}

/// The PRIO column: `be/4`, `rt/0`, `idle`.
pub fn io_priority(tgid: u32, tid: u32) -> String {
    // SAFETY: ioprio_get takes two integers and touches no memory.
    let raw =
        unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, tid as libc::c_int) };
    if raw < 0 {
        return "?".into();
    }
    let raw = raw as u32;
    let class = raw >> IOPRIO_CLASS_SHIFT;
    let data = raw & 0xff;
    match class {
        1 => format!("rt/{data}"),
        2 => format!("be/{data}"),
        3 => "idle".into(),
        // No explicit class: the kernel derives best-effort from the CPU nice
        // value, as iotop shows it.
        _ => {
            let nice = nice_of(tgid, tid).unwrap_or(0);
            format!("be/{}", ((nice + 20) / 5).clamp(0, 7))
        }
    }
}

fn nice_of(tgid: u32, tid: u32) -> Option<i64> {
    let stat = fs::read_to_string(format!("/proc/{tgid}/task/{tid}/stat")).ok()?;
    // Fields after the parenthesised comm; nice is field 19 overall, i.e. the
    // 17th after the ") ".
    let after = &stat[stat.rfind(')')? + 2..];
    after.split_whitespace().nth(16)?.parse().ok()
}

/// Set one thread's I/O priority, as iotop's `i` key does.
pub fn set_io_priority(tid: u32, class: IoClass, level: u32) -> std::io::Result<()> {
    let class_n: u32 = match class {
        IoClass::Rt => 1,
        IoClass::Be => 2,
        IoClass::Idle => 3,
    };
    let prio = (class_n << IOPRIO_CLASS_SHIFT) | (level & 0x7);
    // SAFETY: ioprio_set takes three integers and touches no memory.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            tid as libc::c_int,
            prio as libc::c_int,
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Thread ids of a process, for applying a priority to a whole process.
pub fn threads_of(tgid: u32) -> Vec<u32> {
    fs::read_dir(format!("/proc/{tgid}/task"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse().ok()))
                .collect()
        })
        .unwrap_or_else(|_| vec![tgid])
}

/// Whether the kernel is collecting the delay accounting that the SWAPIN and
/// IO> columns need. `None` if the sysctl is absent (older kernels always
/// collect it when built with CONFIG_TASK_DELAY_ACCT).
pub fn delayacct_enabled() -> Option<bool> {
    fs::read_to_string("/proc/sys/kernel/task_delayacct")
        .ok()
        .map(|s| s.trim() != "0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_listed_with_a_command() {
        let me = std::process::id();
        assert!(list_tasks().iter().any(|&(g, t)| g == me && t == me));
        assert!(!command(me).is_empty());
    }

    #[test]
    fn own_priority_is_formatted() {
        let me = std::process::id();
        let p = io_priority(me, me);
        assert!(
            p.starts_with("be/") || p.starts_with("rt/") || p == "idle",
            "{p}"
        );
    }
}
