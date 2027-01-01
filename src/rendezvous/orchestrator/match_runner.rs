use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use fleetix::network_exec::{DaemonEvent, NetworkExecRequest};

use super::{
    Cancellation, Endpoint, MatchEvidence, Rendezvous1v1Args, RendezvousDiagnosticReport,
    bootstrap, evidence,
};

// The daemon runs as a separate UID. Create, read and remove its files via the
// same endpoint. Know the path before issuing mkdir, even if its reply is lost.
pub(super) struct Workspace<'a> {
    pub endpoint: Endpoint<'a>,
    pub root: String,
    removed: bool,
}

impl<'a> Workspace<'a> {
    fn create(endpoint: Endpoint<'a>, cancel: &Cancellation) -> Result<Self> {
        cancel.check()?;
        let id = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let root = format!("/tmp/fragpipe-rendezvous-{}", id.trim());
        let workspace = Self {
            endpoint,
            root,
            removed: false,
        };
        let root = &workspace.root;
        let mkdir = endpoint.request(
            Path::new("mkdir"),
            vec![
                "-m700".into(),
                "--".into(),
                root.clone(),
                format!("{root}/identity"),
                format!("{root}/fatal"),
            ],
            15,
        )?;
        endpoint.capture(mkdir, &cancel.flag)?;
        Ok(workspace)
    }

    fn remove(&mut self) -> Result<()> {
        let rm = self.endpoint.request(
            Path::new("rm"),
            vec!["-rf".into(), "--".into(), self.root.clone()],
            15,
        )?;
        self.endpoint.capture(rm, &AtomicBool::new(false))?;
        self.removed = true;
        Ok(())
    }

    fn game(
        &self,
        run_id: &str,
        addr: &str,
        host: Option<&str>,
        timeout: u64,
    ) -> Result<NetworkExecRequest> {
        let identity = format!("{}/identity", self.root);
        let mut args = match host {
            None => vec!["--auto-host-internet".into()],
            Some(peer) => vec![
                "--auto-join-internet".into(),
                "--discover-host-peer-id".into(),
                peer.into(),
            ],
        };
        args.extend([
            "--auto-play".into(),
            "--headless".into(),
            "--disable-steam".into(),
            "--rendezvous-bootstrap".into(),
            addr.into(),
            "--rendezvous-namespace".into(),
            format!("diag.vpn.{run_id}.match"),
            "--identity-dir".into(),
            identity.clone(),
        ]);
        let mut request = self
            .endpoint
            .staged(&self.endpoint.peer.game, args, timeout)?;
        request.max_output_bytes = 32 * 1024 * 1024;
        let prefix = &self.endpoint.settings.game_env_prefix;
        request.env.extend([
            (format!("{prefix}_IDENTITY_DIR"), identity),
            (
                format!("{prefix}_MATCH_JOURNAL_PATH"),
                format!("{}/match.jsonl", self.root),
            ),
            (
                format!("{prefix}_FATAL_REPORT_DIR"),
                format!("{}/fatal", self.root),
            ),
            (format!("{prefix}_QUALIFICATION_RUN_ID"), run_id.into()),
        ]);
        Ok(request)
    }
}

impl Drop for Workspace<'_> {
    fn drop(&mut self) {
        if !self.removed
            && let Err(error) = self.remove()
        {
            eprintln!(
                "{} cleanup failed for {}: {error}",
                self.endpoint.exit.host, self.root
            );
        }
    }
}

#[derive(Default)]
struct Markers {
    peer: String,
    reserved: String,
    discovered: bool,
    outcome: Option<(u8, u8)>,
    upgrade: Option<(String, String)>,
}

fn remember(slot: &mut String, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && (slot.is_empty() || slot == value),
        "missing or conflicting Internet marker"
    );
    if slot.is_empty() {
        slot.push_str(value);
    }
    Ok(())
}

impl Markers {
    fn line(&mut self, line: &str, expected_host: Option<&str>) -> Result<()> {
        if line.contains("INTERNET_RELAY_RESERVATION_FAILED=") {
            bail!("relay reservation failed");
        }
        if [
            "[FATAL]",
            "panicked",
            "DAG_VIOLATION",
            "DAG violation",
            "DAG VIOLATION",
            "DagViolation",
            "CONNECTION_LOST",
            "PEER_READY_TIMEOUT",
            "Graceful shutdown: exit_code=",
            "DESYNC: second hash mismatch after recovery attempt",
        ]
        .iter()
        .any(|m| line.contains(m))
        {
            bail!("fatal game or Action DAG violation marker");
        }
        if let Some((_, outcome)) = line.split_once("GAME OVER: Player ") {
            let (winner, rest) = outcome
                .split_once(" wins with ")
                .context("invalid winner")?;
            let (vp, _) = rest.split_once(" VP!").context("missing winner VP")?;
            let result = (winner.parse()?, vp.parse()?);
            ensure!(
                self.outcome.is_none_or(|old| old == result),
                "conflicting outcomes"
            );
            self.outcome = Some(result);
        }
        let mut words = line.split_ascii_whitespace();
        while let Some(word) = words.next() {
            if let Some(peer) = word.strip_prefix("INTERNET_PEER_ID=") {
                remember(&mut self.peer, peer)?;
            } else if let Some(addr) = word.strip_prefix("INTERNET_RELAY_RESERVED=") {
                remember(&mut self.reserved, addr)?;
            } else if word == "INTERNET_DISCOVERED_HOST" {
                let peer = words
                    .next()
                    .and_then(|s| s.strip_prefix("peer="))
                    .context("missing discovered peer")?;
                ensure!(Some(peer) == expected_host, "discovered wrong host");
                self.discovered = true;
            } else if word == "INTERNET_DCUTR_UPGRADED"
                && let Some(peer) = words.next().and_then(|s| s.strip_prefix("peer="))
                && let Some(addr) = words.next().and_then(|s| s.strip_prefix("addr="))
                && addr.starts_with('/')
                && !addr.contains("/p2p-circuit")
            {
                self.upgrade = Some((peer.into(), addr.into()));
            }
        }
        Ok(())
    }

    fn ready(&self, server: &str) -> Result<bool> {
        if self.peer.is_empty() || self.reserved.is_empty() {
            return Ok(false);
        }
        ensure!(
            self.reserved.starts_with('/')
                && self
                    .reserved
                    .ends_with(&format!("/p2p/{server}/p2p-circuit/p2p/{}", self.peer)),
            "unexpected relay or reservation owner"
        );
        Ok(true)
    }

    fn finish(&self, host: Option<&str>, server: &str) -> Result<(u8, u8)> {
        if let Some(host) = host {
            ensure!(
                self.discovered && !self.peer.is_empty() && self.peer != host,
                "missing discovery or distinct joiner identity"
            );
        } else {
            ensure!(self.ready(server)?, "exited before relay readiness");
        }
        self.outcome.context("missing GAME OVER outcome")
    }

    fn direct_addr(&self, remote: &str) -> Option<String> {
        self.upgrade
            .as_ref()
            .filter(|(peer, _)| peer == remote)
            .map(|(_, addr)| addr.clone())
    }
}

// A daemon event is a chunk, not a line. Never join stdout and stderr fragments.
#[derive(Default)]
struct Output {
    partial: [String; 2],
    markers: Markers,
}

impl Output {
    fn feed(&mut self, stream: usize, chunk: &str, host: Option<&str>) -> Result<()> {
        let pending = &mut self.partial[stream];
        for part in chunk.split_inclusive('\n') {
            pending.push_str(part);
            if part.ends_with('\n') {
                self.markers.line(pending, host)?;
                pending.clear();
            }
        }
        Ok(())
    }
}

fn play(
    endpoint: Endpoint<'_>,
    request: NetworkExecRequest,
    mut log: fs::File,
    host: Option<&str>,
    mut ready: Option<mpsc::Sender<String>>,
    cancel: &AtomicBool,
) -> Result<Markers> {
    let mut output = Output::default();
    let mut parsed = Ok(());
    let status = endpoint.execute(request, cancel, |event| {
        let (stream, chunk) = match event {
            DaemonEvent::Stdout { chunk } => (0, chunk),
            DaemonEvent::Stderr { chunk } => (1, chunk),
            _ => return,
        };
        if parsed.is_err() {
            return;
        }
        parsed = (|| -> Result<()> {
            log.write_all(chunk.as_bytes())?;
            output.feed(stream, chunk, host)?;
            if ready.is_some()
                && output.markers.ready(&endpoint.settings.server.peer_id)?
                && let Some(tx) = ready.take()
            {
                tx.send(output.markers.peer.clone())
                    .context("joiner no longer waiting")?;
            }
            Ok(())
        })();
        if parsed.is_err() {
            cancel.store(true, Ordering::Release);
        }
    });
    parsed?;
    status?;
    for tail in output.partial {
        output.markers.line(&tail, host)?;
    }
    output
        .markers
        .finish(host, &endpoint.settings.server.peer_id)?;
    Ok(output.markers)
}

// Arm on both sides of the rendezvous: an early return or unwind must signal
// the other exec_streaming call *before* thread::scope waits for its worker.
fn guarded<T>(cancel: &AtomicBool, f: impl FnOnce() -> Result<T>) -> Result<T> {
    struct Guard<'a>(&'a AtomicBool);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let guard = Guard(cancel);
    let value = f()?;
    std::mem::forget(guard);
    Ok(value)
}

pub(super) fn run(
    args: &Rendezvous1v1Args,
    endpoints: [Endpoint<'_>; 2],
    dir: &Path,
    report: &RendezvousDiagnosticReport,
    cancel: &Cancellation,
) -> Result<MatchEvidence> {
    let local_log = evidence::create(report, dir, "local.log")?;
    let remote_log = evidence::create(report, dir, "remote.log")?;
    let mut local = Workspace::create(endpoints[0], cancel)?;
    let mut remote = Workspace::create(endpoints[1], cancel)?;
    let addr = bootstrap(&endpoints[0].settings.server, args.game_transport);
    let run_id = report.run_id.as_str();
    let request = local.game(run_id, &addr, None, args.timeout_secs)?;
    let (a, b) = thread::scope(|scope| -> Result<_> {
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        let timeout = Duration::from_secs(args.timeout_secs);
        let host = scope.spawn(|| {
            guarded(&cancel.flag, || {
                play(
                    local.endpoint,
                    request,
                    local_log,
                    None,
                    Some(tx),
                    &cancel.flag,
                )
            })
        });
        let joiner = guarded(&cancel.flag, || {
            let id = rx
                .recv_timeout(timeout)
                .context("Local never confirmed relay readiness")?;
            cancel.check()?;
            ensure!(!host.is_finished(), "Local exited before discovery");
            let left = timeout.saturating_sub(start.elapsed());
            ensure!(!left.is_zero(), "match timeout");
            let request = remote.game(run_id, &addr, Some(&id), left.as_secs().max(1))?;
            play(
                remote.endpoint,
                request,
                remote_log,
                Some(&id),
                None,
                &cancel.flag,
            )
        });
        let host = host
            .join()
            .map_err(|_| anyhow::anyhow!("Local worker panicked"))?;
        match (host, joiner) {
            (Err(a), Err(b)) => bail!("Local: {a:#}; Remote: {b:#}"),
            (a, b) => Ok((a?, b?)),
        }
    })?;
    cancel.check()?;
    let host_path = evidence::collect(&local, dir, report, &cancel.flag)?;
    let joiner_path = evidence::collect(&remote, dir, report, &cancel.flag)?;
    let completed = evidence::compare(&host_path, &joiner_path, run_id)?;
    completed.check_outcomes([a.outcome, b.outcome])?;
    let direct = a.direct_addr(&b.peer).or_else(|| b.direct_addr(&a.peer));
    local.remove()?;
    remote.remove()?;
    Ok(MatchEvidence {
        discovery_namespace: format!("diag.vpn.{run_id}.match"),
        bootstrap_transport: args.game_transport,
        host_peer_id: a.peer,
        joiner_peer_id: b.peer,
        host_relay_reserved_addr: a.reserved,
        discovery_join_verified: b.discovered,
        host_journal_path: host_path,
        joiner_journal_path: joiner_path,
        match_id: completed.match_id,
        winner_slot: completed.winner_slot,
        final_turn: completed.final_turn,
        end_chain_hash: completed.end_chain_hash,
        terminal_dag_hash: completed.terminal_dag_hash,
        committed_turn_count: completed.committed_turn_count,
        hashes_match: true,
        dcutr_upgraded: direct.is_some(),
        dcutr_observed_addr: direct,
        server_reservations_correlated: false,
        server_circuits_correlated: false,
        parental_ui_exercised: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const SERVER: &str = "relay";

    #[test]
    fn waits_for_both_markers_and_rejects_failure_even_after_readiness() {
        let mut output = Output::default();
        output.feed(0, "INFO INTERNET_PEER_", None).unwrap();
        output.feed(1, &format!("INFO INTERNET_RELAY_RESERVED=/ip4/1.1.1.1/tcp/4001/p2p/{SERVER}/p2p-circuit/p2p/A\n"), None).unwrap();
        assert!(!output.markers.ready(SERVER).unwrap());
        output.feed(0, "ID=A\n", None).unwrap();
        assert!(output.markers.ready(SERVER).unwrap());
        assert!(
            output
                .feed(1, "INTERNET_RELAY_RESERVATION_FAILED=denied\n", None)
                .is_err()
        );
        assert!(
            output
                .feed(0, "ACTION DAG VIOLATION (raw remote)\n", None)
                .is_err()
        );
        assert!(output.feed(1, "[FATAL] disconnected\n", None).is_err());
        let mut unreserved = Markers::default();
        unreserved.line("INTERNET_PEER_ID=A", None).unwrap();
        unreserved
            .line("GAME OVER: Player 0 wins with 7 VP!", None)
            .unwrap();
        assert!(unreserved.finish(None, SERVER).is_err());
        unreserved
            .line("INTERNET_RELAY_RESERVED=/p2p/other/p2p-circuit/p2p/A", None)
            .unwrap();
        assert!(unreserved.ready(SERVER).is_err());
    }

    #[test]
    fn discovery_is_required_and_dcutr_is_separate_and_peer_bound() {
        let mut b = Markers::default();
        b.line("INTERNET_PEER_ID=B", Some("A")).unwrap();
        b.line("GAME OVER: Player 0 wins with 7 VP!", Some("A"))
            .unwrap();
        assert!(b.finish(Some("A"), SERVER).is_err());
        assert!(
            b.line("INTERNET_DISCOVERED_HOST peer=AB addr=/example", Some("A"))
                .is_err()
        );
        b.line("INTERNET_DISCOVERED_HOST peer=A addr=/example", Some("A"))
            .unwrap();
        assert_eq!(b.finish(Some("A"), SERVER).unwrap(), (0, 7));
        b.line("INTERNET_DCUTR_FAILED peer=A reason=timeout", Some("A"))
            .unwrap();
        assert_eq!(b.direct_addr("A"), None);
        b.line(
            "INFO INTERNET_DCUTR_UPGRADED peer=A addr=/ip4/8.8.8.8/tcp/4002",
            Some("A"),
        )
        .unwrap();
        assert_eq!(b.direct_addr("A").as_deref(), Some("/ip4/8.8.8.8/tcp/4002"));
        assert_eq!(b.direct_addr("B"), None);
    }

    #[test]
    fn error_or_unwind_cancels_the_other_worker() {
        let flag = AtomicBool::new(false);
        assert!(guarded::<()>(&flag, || bail!("timeout")).is_err());
        assert!(flag.swap(false, Ordering::Acquire));
        let panic = std::panic::catch_unwind(|| guarded::<()>(&flag, || panic!("worker panic")));
        assert!(panic.is_err());
        assert!(flag.load(Ordering::Acquire));
    }

    #[test]
    fn game_bootstrap_is_pinned_on_both_transports() {
        let server = super::super::super::Server {
            domain: "relay.invalid".into(),
            port: 4001,
            peer_id: SERVER.into(),
            unit: "relay.service".into(),
        };
        assert_eq!(
            bootstrap(&server, super::super::GameTransport::Tcp),
            format!("/dns4/relay.invalid/tcp/4001/p2p/{SERVER}")
        );
        assert_eq!(
            bootstrap(&server, super::super::GameTransport::Quic),
            format!("/dns4/relay.invalid/udp/4001/quic-v1/p2p/{SERVER}")
        );
    }
}
