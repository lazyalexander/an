//! One controller-authorized claim. The inherited flock is held outside the
//! adapter's process group until the last group member has exited.
use super::*;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(serde::Deserialize)]
struct Candidate {
    task: String,
    authority: String,
    stop_cursor: u64,
}

fn claim(task: &str, deadline: Instant) -> Result<Option<Candidate>> {
    let mut db = connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !permission::controller_active(&tx, task)? || get(&tx, "task", task)?["closed"] == true {
        return Ok(None);
    }
    let pending = Path::new("cursor.launch");
    let candidate: Candidate = serde_json::from_reader(File::open(pending)?)?;
    ensure!(candidate.task == task, "Wrong task for wake candidate");
    let graph = find(&tx, "graph", task)?.unwrap_or_else(empty);
    let events = graph["events"].as_array().context("Missing graph events")?;
    if paused(&graph)
        || projection::stop_cursor(events) != candidate.stop_cursor
        || hash(canonical(&permission::stamp(&tx, task)?).as_bytes()) != candidate.authority
    {
        return Ok(None);
    }
    // Control and authority writers cannot commit between validation and rename.
    // The controller may concurrently unlink a candidate to cancel admission.
    ensure!(
        !Path::new("cursor.admitting").try_exists()?,
        "Wake already claimed"
    );
    if Instant::now() >= deadline {
        return Ok(None);
    }
    std::fs::rename(pending, "cursor.admitting")?;
    drop(tx); // No SQLite changes. Release the writer before starting the adapter.
    Ok(Some(candidate))
}

fn present(pid: i32) -> bool {
    (unsafe { libc::kill(pid, 0) == 0 })
        || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn inherited_lease(lease_fd: i32) -> Result<File> {
    // A wrapper can close pass_fds before executing An. Fail before claim if
    // the guard cannot actually hold the controller's locked file description.
    ensure!(lease_fd > 2, "Expected wake lease");
    let fd = unsafe { libc::fcntl(lease_fd, libc::F_DUPFD_CLOEXEC, 3) };
    ensure!(fd >= 0, "Missing inherited wake lease");
    let lease = unsafe { File::from_raw_fd(fd) };
    let held = lease.metadata()?;
    let expected = std::fs::metadata("wake.lock")?;
    ensure!(
        (held.dev(), held.ino()) == (expected.dev(), expected.ino()),
        "Wrong wake lease"
    );
    lease.try_lock()?;
    Ok(lease)
}

fn read_before(
    channel: &mut UnixStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        channel.set_read_timeout(Some(remaining))?;
        match channel.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => bytes = &mut bytes[count..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn stop_preparation(group: i32) {
    unsafe {
        libc::kill(-group, libc::SIGTERM);
    }
    let escalate = Instant::now() + Duration::from_secs(1);
    while present(-group) {
        if Instant::now() >= escalate {
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn run(task: &str, timeout_s: u64, lease_fd: i32, admission_ms: u64) -> Result<()> {
    let _lease = inherited_lease(lease_fd)?;
    let mut channel = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(admission_ms))
        .context("Invalid admission deadline")?;
    // An unregistered bootstrap has no lease and cannot prepare or claim.
    let mut registration = [0; 4];
    read_before(&mut channel, &mut registration, deadline)?;
    let group = i32::from_be_bytes(registration);
    ensure!(
        group > 1 && unsafe { libc::getsid(group) } == group,
        "Invalid wake group"
    );
    let mut request = [0];
    if channel.write_all(b"R").is_err()
        || read_before(&mut channel, &mut request, deadline).is_err()
        || request != *b"C"
    {
        stop_preparation(group);
        return Ok(());
    }
    // The broker has finished preparing. Keep the normal postclaim channel
    // blocking so controller settlement or death determines its EOF.
    channel.set_read_timeout(None)?;
    let Some(candidate) = claim(task, deadline)? else {
        channel.write_all(b"-")?;
        return Ok(());
    };
    // A broken reply can leave an uncertain claim. Keep supervising its group.
    let _ = channel.write_all(b"+");
    let start = Instant::now();
    // The controller closes its copy at confirmed group exit. Its death also
    // closes the socket, even if its PID has not yet been reaped. Until then
    // the controller owns monitoring and the guard can sleep in the kernel.
    while let Err(e) = channel.read(&mut [0]) {
        if e.kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
    let mut stopping = None;
    while present(-group) {
        let now = Instant::now();
        let signal = if let Some(since) = stopping {
            (now.duration_since(since) >= Duration::from_secs(1)).then_some(libc::SIGKILL)
        } else {
            let revoked = reader::monitor(task).is_ok_and(|report| {
                report["verifiable"] == false
                    || report["authority"] != candidate.authority
                    || report["stop_cursor"]
                        .as_u64()
                        .is_some_and(|c| c > candidate.stop_cursor)
            });
            (revoked || start.elapsed().as_secs() >= timeout_s).then_some(libc::SIGTERM)
        };
        if let Some(sig) = signal {
            stopping.get_or_insert(now);
            unsafe {
                libc::kill(-group, sig);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
