#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use fragpipe::mobile_lease::{is_lock_held, is_resource_locked};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tempfile::tempdir;

const ID: &str = "android:hw:HW42";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Holder {
    child: Child,
    lines: Receiver<String>,
}

impl Holder {
    fn spawn(dir: &Path, id: &str) -> Self {
        Self::request(dir, id, &["--json"])
    }

    fn request(dir: &Path, id: &str, flags: &[&str]) -> Self {
        Self::launch(Command::new(env!("CARGO_BIN_EXE_fragpipe")), dir, id, flags)
    }

    fn launch(mut command: Command, dir: &Path, id: &str, flags: &[&str]) -> Self {
        let mut child = command
            .args(["mobile-lease", "hold", "--resource-id", id, "--lock-dir"])
            .arg(dir)
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            loop {
                let mut line = String::new();
                if stdout.read_line(&mut line).unwrap() == 0 || tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn reply(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(TIMEOUT)
            .expect("flushed reply while stdin is open");
        assert!(line.ends_with('\n'));
        serde_json::from_str(&line).unwrap()
    }

    fn acquired(&self, id: &str) -> Value {
        json!({"schema": 1, "status": "acquired", "resourceId": id, "pid": self.child.id()})
    }

    fn finish(mut self) -> ExitStatus {
        // In particular, never call Child::wait (which closes stdin) to make
        // a contending process exit. It must exit on its own with stdin open.
        assert_eq!(
            self.lines.recv_timeout(TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        );
        self.child.wait().unwrap()
    }

    fn close(mut self) {
        drop(self.child.stdin.take());
        assert_eq!(self.finish().code(), Some(0));
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn hold_until_eof() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("leases");
    assert!(!is_resource_locked(&dir, ID).unwrap());
    assert!(!dir.exists());
    let holder = Holder::spawn(&dir, ID);
    assert_eq!(holder.reply(), holder.acquired(ID));
    assert!(is_resource_locked(&dir, ID).unwrap());
    assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    let anchor = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let inode = anchor.metadata().unwrap().ino();
    let bytes = fs::read(&anchor).unwrap();
    let metadata: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(metadata["pid"], holder.child.id());
    assert_eq!(metadata["resourceId"], ID);
    assert!(metadata["acquiredAtUnixMs"].as_u64().unwrap() > 0);

    let loser = Holder::spawn(&dir, ID);
    assert_eq!(
        loser.reply(),
        json!({"schema": 1, "status": "error", "code": "device_busy"})
    );
    assert_eq!(loser.finish().code(), Some(4));
    assert_eq!(fs::read(&anchor).unwrap(), bytes);
    holder.close();
    assert!(!is_resource_locked(&dir, ID).unwrap());
    assert_eq!(anchor.metadata().unwrap().ino(), inode);

    let next = Holder::spawn(&dir, ID);
    assert_eq!(next.reply(), next.acquired(ID));
    assert_eq!(anchor.metadata().unwrap().ino(), inode);
    let metadata: Value = serde_json::from_slice(&fs::read(&anchor).unwrap()).unwrap();
    assert_eq!(metadata["pid"], next.child.id());
    next.close();
}

#[test]
fn simultaneous_holders_get_one_winner_and_one_immediate_error() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("leases");
    let a = Holder::spawn(&dir, ID);
    let b = Holder::spawn(&dir, ID);
    let first = a.reply();
    let second = b.reply();
    let busy = json!({"schema": 1, "status": "error", "code": "device_busy"});
    let (winner, loser) = if first == busy {
        assert_eq!(second, b.acquired(ID));
        (b, a)
    } else {
        assert_eq!(first, a.acquired(ID));
        assert_eq!(second, busy);
        (a, b)
    };
    assert_eq!(loser.finish().code(), Some(4));
    assert!(is_resource_locked(&dir, ID).unwrap());
    winner.close();
    assert!(!is_resource_locked(&dir, ID).unwrap());
}

#[test]
fn signals_release_without_closing_stdin() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("leases");
    for signal in [Signal::INT, Signal::TERM, Signal::KILL] {
        // Simulate a launcher that ignores termination signals across exec.
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"trap '' INT TERM; exec "$@""#, "sh"])
            .arg(env!("CARGO_BIN_EXE_fragpipe"));
        let holder = Holder::launch(command, &dir, ID, &["--json"]);
        assert_eq!(holder.reply(), holder.acquired(ID));
        let pid = Pid::from_raw(holder.child.id() as i32).unwrap();
        kill_process(pid, signal).unwrap();
        assert_eq!(holder.finish().signal(), Some(signal.as_raw()));
        assert!(!is_resource_locked(&dir, ID).unwrap());
    }
}

#[test]
fn distinct_canonical_keys_do_not_contend() {
    let tmp = tempdir().unwrap();
    let keys = [
        "android:hw:lab%3Aa",
        "android:hw:lab%253Aa",
        "avd:lab_1:Pixel%208%20%E2%98%83",
        "worker:lab-1:slot_0.~",
        "x86sim:lab1:01234567-89ab-cdef-0123-456789abcdef",
    ];
    let holders = keys.map(|id| Holder::spawn(tmp.path(), id));
    for (holder, id) in holders.iter().zip(keys) {
        assert_eq!(holder.reply(), holder.acquired(id));
        assert!(is_resource_locked(tmp.path(), id).unwrap());
    }
    for holder in holders {
        holder.close();
    }
}

#[test]
fn malformed_invocations_fail_before_locking() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("leases");
    for flags in [&[][..], &["--json", "--json"], &["--json", "--unknown"]] {
        let child = Holder::request(&dir, ID, flags);
        assert_eq!(
            child.reply(),
            json!({"schema": 1, "status": "error", "code": "invalid_request"})
        );
        assert_eq!(child.finish().code(), Some(2));
    }
    assert!(!dir.exists());
}

#[test]
fn invalid_keys_fail_before_creating_the_directory() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("leases");
    for id in [
        "",
        "../escape",
        "android:hw:",
        "android:hw:..",
        "avd:lab:../escape",
        "worker:lab:..%2Fescape",
        "android:hw:x%5C..%5Cy",
        "avd:lab:a/b",
        "worker:lab:a:b",
        "android:hw:bad space",
        "android:hw:%3a",
        "android:hw:%41",
        "android:hw:%FF",
        "android:hw:%00",
        "android:hw:%",
        "android:hw:%20a",
        "avd:local:Pixel",
        "worker:-host:slot",
        "avd:lab.1:Pixel",
        "worker::slot",
        "usb:lab:HW42",
        "x86sim:lab:01234567-89AB-cdef-0123-456789abcdef",
        "x86sim:lab:abc",
    ] {
        let child = Holder::spawn(&dir, id);
        assert_eq!(
            child.reply(),
            json!({"schema": 1, "status": "error", "code": "invalid_request"}),
            "{id}"
        );
        assert_eq!(child.finish().code(), Some(2), "{id}");
    }
    assert!(is_resource_locked(&dir, &format!("worker:{}:slot", "a".repeat(128))).is_ok());
    assert!(is_resource_locked(&dir, &format!("worker:{}:slot", "a".repeat(129))).is_err());
    assert!(!dir.exists());
}

#[test]
fn existing_slot_probe_never_creates_or_writes() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("example-slot.lock");
    assert!(!is_lock_held(&path).unwrap());
    assert!(!path.exists());
    fs::write(&path, "owner").unwrap();
    let file = File::open(&path).unwrap();
    file.try_lock().unwrap();
    assert!(is_lock_held(&path).unwrap());
    // Parallel test launches can inherit the open description until exec.
    // Release the fixture's lock explicitly, leaving its descriptor open.
    file.unlock().unwrap();
    assert!(!is_lock_held(&path).unwrap());
    assert_eq!(fs::read_to_string(path).unwrap(), "owner");
}

#[test]
fn writable_or_redirected_lease_directory_is_not_an_authority() {
    let tmp = tempdir().unwrap();
    let shared = tmp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
    let alias = tmp.path().join("alias");
    symlink(tmp.path(), &alias).unwrap();
    for dir in [&shared, &alias] {
        let child = Holder::spawn(dir, ID);
        assert_eq!(
            child.reply(),
            json!({"schema": 1, "status": "error", "code": "unavailable"})
        );
        assert_eq!(child.finish().code(), Some(3));
    }
    assert!(fs::read_dir(shared).unwrap().next().is_none());
}

#[test]
fn unsafe_anchor_cannot_redirect_metadata() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("leases");
    let holder = Holder::spawn(&dir, ID);
    assert_eq!(holder.reply(), holder.acquired(ID));
    holder.close();
    let anchor = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let victim = tmp.path().join("victim");
    fs::write(&victim, "unrelated").unwrap();
    let other = tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    symlink(&victim, other.join(anchor.file_name().unwrap())).unwrap();
    let child = Holder::spawn(&other, ID);
    assert_eq!(
        child.reply(),
        json!({"schema": 1, "status": "error", "code": "unavailable"})
    );
    assert_eq!(child.finish().code(), Some(3));
    assert_eq!(fs::read_to_string(victim).unwrap(), "unrelated");
}
