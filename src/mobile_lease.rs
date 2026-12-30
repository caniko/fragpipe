//! Host-side mobile leases. Run on the resource's lease authority; never fall
//! back to another directory or to an Android worker slot lock.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::process::{Signal, geteuid};
use serde_json::json;

/// Host-local namespace on the selected lease authority.
pub const DEFAULT_LOCK_DIR: &str = "/run/lock/canix/mobile-lease";

#[derive(clap::Subcommand)]
pub enum Lease {
    /// Acquire a resource and hold it until stdin closes.
    Hold {
        #[arg(long)]
        resource_id: String,
        #[arg(long, default_value = DEFAULT_LOCK_DIR)]
        lock_dir: PathBuf,
        #[arg(long, required = true)]
        json: bool,
    },
}

fn unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn valid_component(component: &str) -> bool {
    if matches!(component, "" | "." | "..") {
        return false;
    }
    if component.bytes().all(unreserved) {
        return true;
    }

    // Decode once for UTF-8 and traversal checks, never for the filename.
    let mut decoded = Vec::with_capacity(component.len());
    let mut bytes = component.bytes();
    while let Some(byte) = bytes.next() {
        if unreserved(byte) {
            decoded.push(byte);
        } else if byte == b'%' {
            let (Some(hi), Some(lo)) = (bytes.next().and_then(hex), bytes.next().and_then(hex))
            else {
                return false;
            };
            let escaped = hi << 4 | lo;
            if unreserved(escaped) {
                return false;
            }
            decoded.push(escaped);
        } else {
            return false;
        }
    }
    let Ok(value) = str::from_utf8(&decoded) else {
        return false;
    };
    value.trim() == value
        && !value.chars().any(char::is_control)
        && !value.starts_with(['/', '\\'])
        && !value.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
}

fn valid_host(host: &str) -> bool {
    host != "local"
        && host.len() <= 128
        && host
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn valid_udid(udid: &str) -> bool {
    udid.len() == 36
        && udid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || matches!(b, b'a'..=b'f'),
        })
}

fn anchor_path(dir: &Path, id: &str) -> io::Result<PathBuf> {
    let mut parts = id.split(':');
    let valid = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("android"), Some("hw"), Some(hw), None) => valid_component(hw),
        (Some("avd" | "worker"), Some(host), Some(name), None) => {
            valid_host(host) && valid_component(name)
        }
        (Some("x86sim"), Some(host), Some(udid), None) => valid_host(host) && valid_udid(udid),
        _ => false,
    };
    if !valid || dir.as_os_str().is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    // Fixed FNV-1a-128, not Rust's version-dependent DefaultHasher. Even a
    // long percent-encoded name maps to one bounded, case-stable basename.
    let hash = id
        .bytes()
        .fold(0x6c62272e07bb014262b821756295c58d_u128, |h, b| {
            (h ^ u128::from(b)).wrapping_mul(0x1000000000000000000013b)
        });
    Ok(dir.join(format!("mobile-{hash:032x}.lock")))
}

fn open_anchor(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create).mode(0o600);
    // O_NOFOLLOW | O_NONBLOCK: neither follow a symlink nor hang on a FIFO.
    #[cfg(target_os = "linux")]
    options.custom_flags(0o400000 | 0o4000);
    #[cfg(target_os = "macos")]
    options.custom_flags(0x100 | 0x4);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other("expected a private regular lock anchor"));
    }
    Ok(file)
}

/// Snapshot only: check a mobile lease without creating a directory or anchor.
/// Invalid resource IDs and inaccessible anchors are errors, not availability.
pub fn is_resource_locked(lock_dir: &Path, resource_id: &str) -> io::Result<bool> {
    is_lock_held(&anchor_path(lock_dir, resource_id)?)
}

/// Probe an existing exclusive flock (including a worker's `<slot>.lock`)
/// read-only. Missing anchors are idle; stale metadata never implies ownership.
pub fn is_lock_held(path: &Path) -> io::Result<bool> {
    let file = match open_anchor(path, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    has_exclusive_lock(&file)
}

// /proc/locks uses the superblock device, not necessarily st_dev (Btrfs
// subvolumes). Resolve the open descriptor's mount, not a path prefix.
#[cfg(target_os = "linux")]
fn lock_table_device(file: &File) -> io::Result<String> {
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsRawFd;

    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let mount_id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .ok_or(io::ErrorKind::InvalidData)?
        .trim();
    let mut mounts = BufReader::new(File::open("/proc/self/mountinfo")?);
    let mut row = Vec::new();
    while mounts.read_until(b'\n', &mut row)? != 0 {
        // Only the leading numeric fields are necessarily UTF-8.
        let mut fields = row.split(|&b| b == b' ');
        if fields.next() == Some(mount_id.as_bytes()) {
            let (major, minor) = fields
                .nth(1)
                .and_then(|dev| str::from_utf8(dev).ok())
                .and_then(|dev| dev.split_once(':'))
                .ok_or(io::ErrorKind::InvalidData)?;
            let major = major
                .parse::<u32>()
                .map_err(|_| io::ErrorKind::InvalidData)?;
            let minor = minor
                .parse::<u32>()
                .map_err(|_| io::ErrorKind::InvalidData)?;
            return Ok(format!("{major:02x}:{minor:02x}"));
        }
        row.clear();
    }
    Err(io::Error::other("lock anchor mount disappeared"))
}

// Taking even a shared flock for inspection can make a real holder lose a
// nonblocking acquisition. Linux F_GETLK cannot see flock locks, so inspect
// the authority's kernel lock table by device and inode, not by PID or path.
#[cfg(target_os = "linux")]
fn has_exclusive_lock(file: &File) -> io::Result<bool> {
    use std::io::{BufRead, BufReader};

    let inode = format!(":{}", file.metadata()?.ino());
    let mut device = None;
    let mut locks = BufReader::new(File::open("/proc/locks")?);
    let mut line = String::new();
    while locks.read_line(&mut line)? != 0 {
        // id: FLOCK ADVISORY WRITE pid major:minor:inode start end
        // Waiters instead have '->' in the second column.
        let mut fields = line.split_ascii_whitespace();
        if fields.nth(1) == Some("FLOCK")
            && fields.nth(1) == Some("WRITE")
            && let Some(dev) = fields.nth(1).and_then(|key| key.strip_suffix(&inode))
        {
            // Idle anchors need no mount table lookup.
            if device.is_none() {
                device = Some(lock_table_device(file)?);
            }
            if device.as_deref() == Some(dev) {
                return Ok(true);
            }
        }
        line.clear();
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn has_exclusive_lock(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    // Darwin shares the lock manager between flock and fcntl. Query a
    // whole-file read lock for conflicts; F_GETLK does not install a lock.
    #[repr(C)]
    struct Flock {
        start: i64,
        len: i64,
        pid: i32,
        kind: i16,
        whence: i16,
    }
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const F_GETLK: i32 = 7;
    const F_RDLCK: i16 = 1;
    const F_UNLCK: i16 = 2;
    let mut query = Flock {
        start: 0,
        len: 0,
        pid: 0,
        kind: F_RDLCK,
        whence: 0,
    };
    // SAFETY: the live fd and initialized Darwin struct flock remain valid
    // for the call. F_GETLK writes the result in place and retains no pointer.
    if unsafe { fcntl(file.as_raw_fd(), F_GETLK, &raw mut query) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(query.kind != F_UNLCK)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn has_exclusive_lock(_: &File) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

enum Failure {
    Invalid,
    Unavailable,
    Busy,
    Internal,
}

fn acquire(dir: &Path, id: &str) -> Result<File, Failure> {
    let path = anchor_path(dir, id).map_err(|_| Failure::Invalid)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|_| Failure::Unavailable)?;
    // A second directory writer could replace a locked anchor. The authority
    // supplies a trusted parent; reject symlinks and unsafe existing leaf dirs.
    let directory = fs::symlink_metadata(dir).map_err(|_| Failure::Unavailable)?;
    if !directory.is_dir() || directory.uid() != geteuid().as_raw() || directory.mode() & 0o022 != 0
    {
        return Err(Failure::Unavailable);
    }
    let mut file = open_anchor(&path, true).map_err(|_| Failure::Unavailable)?;
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => Failure::Busy,
        TryLockError::Error(_) => Failure::Unavailable,
    })?;

    // Never truncate on open: a losing contender must not touch the holder's
    // metadata. Never unlink: all contenders must keep locking the same inode.
    let acquired = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Failure::Internal)?;
    let metadata = json!({
        "pid": process::id(),
        "resourceId": id,
        "acquiredAtUnixMs": acquired.as_millis(),
    });
    file.set_len(0)
        .and_then(|()| writeln!(file, "{metadata}"))
        .map_err(|_| Failure::Internal)?;
    Ok(file)
}

fn reply(line: std::fmt::Arguments<'_>) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()
}

fn fail(error: Failure) -> i32 {
    let (exit, code) = match error {
        Failure::Internal => (1, "internal"),
        Failure::Invalid => (2, "invalid_request"),
        Failure::Unavailable => (3, "unavailable"),
        Failure::Busy => (4, "device_busy"),
    };
    let _ = writeln!(io::stderr(), "mobile-lease: {code}");
    match reply(format_args!(
        r#"{{"schema":1,"status":"error","code":"{code}"}}"#
    )) {
        Ok(()) => exit,
        Err(_) => 1,
    }
}

// Ignored dispositions survive exec (notably SIGINT from background shells).
// Restore termination before acquiring any descriptor, never in the probes.
fn reset_termination_signals() -> Result<(), Failure> {
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIG_DFL: usize = 0;
    const SIG_ERR: usize = usize::MAX;
    for sig in [Signal::INT, Signal::TERM] {
        // SAFETY: SIG_DFL is the Unix null handler sentinel for both signals.
        // No callback is installed and the old disposition is never invoked.
        if unsafe { signal(sig.as_raw(), SIG_DFL) } == SIG_ERR {
            return Err(Failure::Internal);
        }
    }
    Ok(())
}

pub fn invalid_request() -> i32 {
    fail(Failure::Invalid)
}

/// CLI only: resets SIGINT/SIGTERM to their default dispositions. The holder
/// owns the only descriptor; EOF drops it and process death closes it.
pub fn run(lease: Lease) -> i32 {
    let Lease::Hold {
        resource_id,
        lock_dir,
        ..
    } = lease;
    if let Err(error) = reset_termination_signals() {
        return fail(error);
    }
    let _lease = match acquire(&lock_dir, &resource_id) {
        Ok(file) => file,
        Err(error) => return fail(error),
    };
    if reply(format_args!(
        r#"{{"schema":1,"status":"acquired","resourceId":{},"pid":{}}}"#,
        serde_json::Value::String(resource_id),
        process::id()
    ))
    .is_err()
    {
        return 1;
    }
    // A failure after acknowledgement must not produce a second result.
    match io::copy(&mut io::stdin().lock(), &mut io::sink()) {
        Ok(_) => 0,
        Err(_) => 1,
    }
}
