mod evidence;
mod match_runner;
mod matrix;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use fleetix::network_exec::{DaemonEvent, NetworkExecRequest};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use super::preflight::{Peer, Peers};
use super::{
    ExitObservation, GameTransport, MatchEvidence, ProbeMatrixCell, Rendezvous1v1Args,
    RendezvousDiagnosticReport,
};

pub use evidence::{correlate_server_logs, write_diagnostic_report};
pub(super) use matrix::plan;

fn bootstrap(server: &super::Server, transport: GameTransport) -> String {
    let (protocol, suffix) = match transport {
        GameTransport::Quic => ("udp", "/quic-v1"),
        GameTransport::Tcp => ("tcp", ""),
    };
    format!(
        "/dns4/{}/{protocol}/{}{suffix}/p2p/{}",
        server.domain, server.port, server.peer_id
    )
}

#[derive(Default)]
pub(super) struct Cancellation {
    pub(super) flag: Arc<AtomicBool>,
    signals: Vec<signal_hook::SigId>,
}

impl Cancellation {
    pub(super) fn install() -> Result<Self> {
        let mut cancel = Self::default();
        for signal in [SIGHUP, SIGINT, SIGTERM] {
            cancel
                .signals
                .push(signal_hook::flag::register(signal, cancel.flag.clone())?);
        }
        Ok(cancel)
    }

    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            !self.flag.load(Ordering::Acquire),
            "rendezvous run cancelled"
        );
        Ok(())
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        for id in self.signals.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

#[derive(Clone, Copy)]
struct Endpoint<'a> {
    peer: &'a Peer,
    exit: &'a ExitObservation,
    settings: &'a super::RendezvousConfig,
}

impl Endpoint<'_> {
    fn request(
        &self,
        program: &Path,
        args: Vec<String>,
        timeout_secs: u64,
    ) -> Result<NetworkExecRequest> {
        Ok(NetworkExecRequest {
            profile: self.exit.profile.clone(),
            program: program.to_str().context("non-UTF8 executable")?.to_owned(),
            args,
            env: Default::default(),
            cwd: None,
            timeout_secs,
            max_output_bytes: 64 * 1024,
        })
    }

    fn staged(
        &self,
        program: &Path,
        args: Vec<String>,
        timeout_secs: u64,
    ) -> Result<NetworkExecRequest> {
        let mut request = self.request(program, args, timeout_secs)?;
        request.cwd = Some(self.peer.root.clone());
        if !self.peer.library_path.is_empty() {
            request
                .env
                .insert("LD_LIBRARY_PATH".into(), self.peer.library_path.clone());
        }
        Ok(request)
    }

    fn execute(
        &self,
        request: NetworkExecRequest,
        cancel: &AtomicBool,
        on_event: impl FnMut(&DaemonEvent),
    ) -> Result<()> {
        let result = self
            .peer
            .client
            .exec_streaming(request, on_event, cancel)
            .map_err(|e| anyhow::anyhow!("{} network execution: {:?}", self.exit.host, e.code))?;
        ensure!(
            result.host == self.exit.host
                && result.profile == self.exit.profile
                && result.namespace == self.exit.namespace
                && result.interface == format!("wg-{}", self.exit.profile),
            "execution outside expected VPN on {}",
            self.exit.host
        );
        ensure!(
            result.exit_code == Some(0)
                && result.signal.is_none()
                && !result.timed_out
                && !result.cancelled
                && !result.stdout_truncated
                && !result.stderr_truncated,
            "{}: exit {:?}, signal {:?}, timeout={}, cancelled={}, truncated={}",
            result.host,
            result.exit_code,
            result.signal,
            result.timed_out,
            result.cancelled,
            result.stdout_truncated || result.stderr_truncated
        );
        Ok(())
    }

    fn capture(&self, request: NetworkExecRequest, cancel: &AtomicBool) -> Result<String> {
        let mut stdout = String::new();
        self.execute(request, cancel, |event| {
            if let DaemonEvent::Stdout { chunk } = event {
                stdout.push_str(chunk);
            }
        })?;
        Ok(stdout)
    }
}

fn endpoints<'a>(peers: &'a Peers, exits: &'a [ExitObservation]) -> Result<[Endpoint<'a>; 2]> {
    let settings = &peers.settings;
    let endpoint = |peer, host: &str, profile: &str| {
        let exit = exits
            .iter()
            .find(|e| {
                e.host == host
                    && e.profile == profile
                    && e.namespace == format!("vpn-{profile}")
                    && e.verified_distinct_from_wan
            })
            .with_context(|| format!("missing {host} VPN preflight"))?;
        Ok::<_, anyhow::Error>(Endpoint {
            peer,
            exit,
            settings,
        })
    };
    Ok([
        endpoint(&peers.local, &settings.local_host, &settings.local_profile)?,
        endpoint(
            &peers.remote,
            &settings.remote_host,
            &settings.remote_profile,
        )?,
    ])
}

pub(super) fn prepare(
    args: &Rendezvous1v1Args,
    dir: &Path,
    report: &RendezvousDiagnosticReport,
) -> Result<()> {
    evidence::validate_dir(report, dir)?;
    ensure!(
        !args.dry_run && args.timeout_secs > 0,
        "execution disabled or zero timeout"
    );
    ensure!(
        !report.run_id.is_empty()
            && report.run_id.len() <= 113
            && report
                .run_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b)),
        "invalid diagnostic namespace"
    );
    Ok(())
}

pub(super) fn recheck(
    report: &mut RendezvousDiagnosticReport,
    cancel: &Cancellation,
    inspect: impl FnOnce(&mut String, &mut Vec<ExitObservation>) -> Result<()>,
) -> Result<()> {
    report.exits_distinct = false;
    report.post_exits.clear();
    cancel.check()?;
    let mut wan = String::new();
    inspect(&mut wan, &mut report.post_exits)?;
    cancel.check()?;
    ensure!(wan == report.home_wan_ipv4, "home WAN changed during run");
    evidence::check_exits(report)?;
    report.exits_distinct = true;
    Ok(())
}

pub(super) fn run_probe_matrix(
    args: &Rendezvous1v1Args,
    peers: &Peers,
    cancel: &Cancellation,
    report: &mut RendezvousDiagnosticReport,
) -> Result<()> {
    cancel.check()?;
    ensure!(
        report.artifacts.as_ref().is_some_and(|a| a.hosts_match),
        "staging unverified"
    );
    let endpoints = endpoints(peers, &report.pre_exits)?;
    let result = matrix::run(
        args,
        endpoints,
        &report.run_id,
        &mut report.probe_matrix,
        cancel,
    );
    report.probe_total = report.probe_matrix.len() as u8;
    report.probe_passes = report
        .probe_matrix
        .iter()
        .filter(|cell| cell.passed)
        .count() as u8;
    result?;
    cancel.check()
}

pub(super) fn run_full_match(
    args: &Rendezvous1v1Args,
    peers: &Peers,
    cancel: &Cancellation,
    run_dir: &Path,
    report: &mut RendezvousDiagnosticReport,
) -> Result<()> {
    ensure!(!args.smoke_only, "smoke-only run cannot launch a match");
    matrix::validate(report, &peers.settings)?;
    cancel.check()?;
    let endpoints = endpoints(peers, &report.pre_exits)?;
    report.full_match = Some(match_runner::run(args, endpoints, run_dir, report, cancel)?);
    cancel.check()
}
