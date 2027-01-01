//! VPN diagnostics only. These reports cannot satisfy the residential off-LAN gate.

pub mod orchestrator;
pub mod preflight;

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GameTransport {
    Quic,
    Tcp,
}

#[derive(Debug, Parser)]
#[command(name = "rendezvous-1v1")]
pub struct Rendezvous1v1Args {
    /// Project config path.
    #[arg(long, default_value = "fragpipe.toml")]
    pub config: PathBuf,

    /// Remote peer name from the config.
    #[arg(long)]
    pub remote: String,

    /// Print the plan without staging or launching processes.
    #[arg(long)]
    pub dry_run: bool,

    /// Run the probe matrix without a full match.
    #[arg(long)]
    pub smoke_only: bool,

    /// Bootstrap transport for the full match.
    #[arg(long, value_enum, default_value_t = GameTransport::Quic)]
    pub game_transport: GameTransport,

    /// Override the configured local VPN profile.
    #[arg(long)]
    pub local_profile: Option<String>,

    /// Override the configured remote VPN profile.
    #[arg(long)]
    pub remote_profile: Option<String>,

    /// Run timeout in seconds.
    #[arg(long, default_value_t = 300)]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceClass {
    VpnDiagnostic,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitObservation {
    pub host: String,
    pub profile: String,
    pub namespace: String,
    pub public_ipv4: String,
    pub dns_resolved_ipv4: Vec<String>,
    pub verified_distinct_from_wan: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactDigestRecord {
    pub binary_sha256: String,
    pub probe_sha256: String,
    pub assets_manifest_sha256: String,
    pub hosts_match: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeMatrixCell {
    pub origin: String,
    pub transport: GameTransport,
    pub attempt: u8,
    pub namespace: String,
    pub passed: bool,
    pub server_peer_id: String,
    pub announced_peer_id: String,
    pub discovered_peer_id: String,
    pub ticket_exact_match: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchEvidence {
    pub discovery_namespace: String,
    pub bootstrap_transport: GameTransport,
    pub host_peer_id: String,
    pub joiner_peer_id: String,
    pub host_relay_reserved_addr: String,
    pub discovery_join_verified: bool,
    pub host_journal_path: PathBuf,
    pub joiner_journal_path: PathBuf,
    pub match_id: String,
    pub winner_slot: u8,
    pub final_turn: u32,
    pub end_chain_hash: String,
    pub terminal_dag_hash: String,
    pub committed_turn_count: u32,
    pub hashes_match: bool,
    pub dcutr_upgraded: bool,
    pub dcutr_observed_addr: Option<String>,
    pub server_reservations_correlated: bool,
    pub server_circuits_correlated: bool,
    pub parental_ui_exercised: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RendezvousDiagnosticReport {
    #[serde(with = "schema")]
    pub schema: String,
    pub evidence_class: EvidenceClass,
    #[serde(with = "residential_gate")]
    pub satisfies_independent_residential_gate: bool,
    pub run_id: String,
    pub timestamp_utc: String,
    #[serde(with = "status")]
    pub status: String,
    pub home_wan_ipv4: String,
    pub pre_exits: Vec<ExitObservation>,
    pub post_exits: Vec<ExitObservation>,
    pub exits_distinct: bool,
    pub artifacts: Option<ArtifactDigestRecord>,
    pub probe_matrix: Vec<ProbeMatrixCell>,
    pub probe_passes: u8,
    pub probe_total: u8,
    pub full_match: Option<MatchEvidence>,
    pub failure_reason: Option<String>,
}

// Keep the public String/bool fields, but enforce the same constraints on input,
// direct serde output and the report writer's pre-write check.
macro_rules! checked_field {
    ($module:ident, $ty:ty, $borrowed:ty, $valid:expr, $error:literal) => {
        mod $module {
            use serde::{Deserialize, Deserializer, Serialize, Serializer};

            pub(super) fn check(value: &$borrowed) -> anyhow::Result<()> {
                anyhow::ensure!(($valid)(value), $error);
                Ok(())
            }

            pub fn serialize<S: Serializer>(value: &$borrowed, s: S) -> Result<S::Ok, S::Error> {
                check(value).map_err(serde::ser::Error::custom)?;
                value.serialize(s)
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
                let value = <$ty>::deserialize(d)?;
                check(&value).map_err(serde::de::Error::custom)?;
                Ok(value)
            }
        }
    };
}

checked_field!(
    schema,
    String,
    str,
    |s: &str| s == super::RendezvousDiagnosticReport::SCHEMA,
    "invalid rendezvous VPN diagnostic schema"
);
checked_field!(
    residential_gate,
    bool,
    bool,
    |gate: &bool| !*gate,
    "VPN diagnostics cannot satisfy the independent residential gate"
);
checked_field!(
    status,
    String,
    str,
    |s: &str| matches!(s, "pass" | "fail"),
    "diagnostic status must be pass or fail"
);

impl RendezvousDiagnosticReport {
    pub const SCHEMA: &str = "fragpipe.rendezvous_vpn_diagnostic.v1";

    /// Validate the report and its intended file path before creating any artifacts.
    pub fn validate_boundary(&self, output_path: &Path) -> Result<()> {
        ensure!(self.evidence_class == EvidenceClass::VpnDiagnostic);
        residential_gate::check(&self.satisfies_independent_residential_gate)?;
        schema::check(&self.schema)?;
        status::check(&self.status)?;
        check_output_path(output_path)
    }
}

fn check_output_path(output_path: &Path) -> Result<()> {
    let absolute = std::path::absolute(output_path)?;
    let resolved = resolve_existing_prefix(&absolute)?;
    let forbidden = |path: &Path| path.ancestors().any(|p| p.ends_with("dist/evidence"));
    ensure!(
        !forbidden(&absolute) && !forbidden(&resolved),
        "diagnostic path inside dist/evidence"
    );

    // A symlink can erase the protected name from the resolved path. Compare
    // destinations too, including when the evidence directory doesn't exist yet.
    let mut evidence = PathBuf::new();
    for root in absolute.ancestors().skip(1) {
        evidence.clear();
        evidence.push(root);
        evidence.push("dist");
        let linked_dist = evidence.is_symlink();
        evidence.push("evidence");
        if linked_dist || evidence.is_symlink() {
            ensure!(
                !resolved.starts_with(resolve_existing_prefix(&evidence)?),
                "diagnostic path inside dist/evidence"
            );
        }
    }
    Ok(())
}

fn resolve_existing_prefix(path: &Path) -> Result<PathBuf> {
    // The run directory may not exist yet. Resolve aliases in the existing prefix
    // and reject traversal through a missing directory rather than guessing its target.
    let mut prefix = path;
    loop {
        match prefix.symlink_metadata() {
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::NotFound => prefix = prefix.parent().ok_or(e)?,
            Err(e) => return Err(e.into()),
        }
    }
    let suffix = path.strip_prefix(prefix)?;
    ensure!(
        !suffix.components().any(|c| c == Component::ParentDir),
        "unresolved parent in diagnostic path"
    );
    let mut resolved = prefix.canonicalize()?;
    resolved.push(suffix);
    Ok(resolved)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RendezvousConfig {
    remote: String,
    local_host: String,
    remote_host: String,
    local_profile: String,
    remote_profile: String,
    probe_package: String,
    probe_binary: String,
    game_env_prefix: String,
    game_features: String,
    server: Server,
}

impl RendezvousConfig {
    fn hosts(&self) -> [&str; 2] {
        [&self.local_host, &self.remote_host]
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    domain: String,
    port: u16,
    peer_id: String,
    unit: String,
}

fn label(host: &str) -> String {
    let mut name = host.to_owned();
    name[..1].make_ascii_uppercase();
    name
}

pub fn run(args: Rendezvous1v1Args) -> Result<()> {
    ensure!(args.timeout_secs > 0, "timeout must be positive");
    if args.dry_run {
        let (_, peers) = preflight::load_peers(&args)?;
        let local = label(&peers.settings.local_host);
        let remote = label(&peers.settings.remote_host);
        println!(
            "VPN profiles: {local}={} {remote}={} ({})",
            peers.settings.local_profile, peers.settings.remote_profile, args.remote
        );
        println!("8 probes:");
        for cell in orchestrator::plan("dry-run", peers.settings.hosts()) {
            println!("  {} {:?} #{}", cell.origin, cell.transport, cell.attempt);
        }
        if !args.smoke_only {
            println!(
                "Full match: {local} hosts, {remote} discovers via {:?}; correlate server logs",
                args.game_transport
            );
        }
        println!("Recheck VPN exits and write diagnostic report");
        return Ok(());
    }

    let now = chrono::Utc::now();
    let stamp = now.format("%Y%m%d%H%M%S%f").to_string();
    let run_id = format!("{stamp}-{}", std::process::id());
    let dir = Path::new("logs/fragpipe/rendezvous-1v1").join(format!("run-{stamp}"));
    let output = dir.join("diagnostic_report.json");
    let mut report = RendezvousDiagnosticReport {
        schema: RendezvousDiagnosticReport::SCHEMA.into(),
        evidence_class: EvidenceClass::VpnDiagnostic,
        satisfies_independent_residential_gate: false,
        run_id,
        timestamp_utc: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        status: "fail".into(),
        home_wan_ipv4: String::new(),
        pre_exits: Vec::new(),
        post_exits: Vec::new(),
        exits_distinct: false,
        artifacts: None,
        probe_matrix: Vec::new(),
        probe_passes: 0,
        probe_total: 0,
        full_match: None,
        failure_reason: None,
    };
    orchestrator::prepare(&args, &dir, &report)?;
    let result = execute(&args, &dir, &mut report);
    match &result {
        Ok(_) => report.status = "pass".into(),
        Err(error) => report.failure_reason = Some(format!("{error:#}")),
    }
    let written = orchestrator::write_diagnostic_report(&report, &output, result.as_ref().ok())
        .with_context(|| format!("writing {}", output.display()));
    if written.is_ok() {
        println!("VPN diagnostic: {}", output.display());
    }
    combine(result.map(drop), written)
}

fn execute(
    args: &Rendezvous1v1Args,
    dir: &Path,
    report: &mut RendezvousDiagnosticReport,
) -> Result<RendezvousConfig> {
    let (cfg, mut peers) = preflight::load_peers(args)?;
    let cancel = orchestrator::Cancellation::install()?;
    preflight::validate_profiles_and_exits(
        &peers,
        &cancel,
        &mut report.home_wan_ipv4,
        &mut report.pre_exits,
    )?;
    let result = (|| {
        cancel.check()?;
        report.artifacts = Some(preflight::build_once_and_stage(
            cfg,
            &mut peers,
            args.smoke_only,
            &cancel,
        )?);
        orchestrator::run_probe_matrix(args, &peers, &cancel, report)?;
        if !args.smoke_only {
            orchestrator::run_full_match(args, &peers, &cancel, dir, report)?;
            orchestrator::correlate_server_logs(&peers.settings.server.unit, dir, report)?;
        }
        Ok(())
    })();

    // Workers and match workspaces have been dropped. Recheck even on failure,
    // but never start another network operation after cancellation.
    let post = orchestrator::recheck(report, &cancel, |wan, exits| {
        preflight::validate_profiles_and_exits(&peers, &cancel, wan, exits)
    })
    .context("post-run VPN exit check");
    combine(result, post)?;
    Ok(peers.settings)
}

fn combine(primary: Result<()>, cleanup: Result<()>) -> Result<()> {
    match (primary, cleanup) {
        (Err(error), Err(other)) => Err(error.context(format!("also failed: {other:#}"))),
        (Err(error), _) | (_, Err(error)) => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn cli_defaults_and_overrides() {
        let args =
            Rendezvous1v1Args::try_parse_from(["rendezvous-1v1", "--remote", "peer"]).unwrap();
        assert_eq!(args.config, Path::new("fragpipe.toml"));
        assert_eq!(args.remote, "peer");
        assert!(!args.dry_run && !args.smoke_only);
        assert_eq!(args.game_transport, GameTransport::Quic);
        assert_eq!(args.local_profile, None);
        assert_eq!(args.remote_profile, None);
        assert_eq!(args.timeout_secs, 300);

        let args = Rendezvous1v1Args::try_parse_from([
            "rendezvous-1v1",
            "--remote=peer",
            "--config=custom.toml",
            "--dry-run",
            "--smoke-only",
            "--game-transport=tcp",
            "--local-profile=local",
            "--remote-profile=remote",
            "--timeout-secs=42",
        ])
        .unwrap();
        assert_eq!(args.config, Path::new("custom.toml"));
        assert!(args.dry_run && args.smoke_only);
        assert_eq!(args.game_transport, GameTransport::Tcp);
        assert_eq!(args.local_profile.as_deref(), Some("local"));
        assert_eq!(args.remote_profile.as_deref(), Some("remote"));
        assert_eq!(args.timeout_secs, 42);
    }

    fn diagnostic() -> Value {
        json!({
            "schema": "fragpipe.rendezvous_vpn_diagnostic.v1",
            "evidence_class": "vpn_diagnostic",
            "satisfies_independent_residential_gate": false,
            "run_id": "r1", "timestamp_utc": "2026-01-01T00:00:00Z", "status": "fail",
            "home_wan_ipv4": "192.0.2.1",
            "pre_exits": [{
                "host": "local", "profile": "a", "namespace": "vpn-a",
                "public_ipv4": "192.0.2.2", "dns_resolved_ipv4": ["192.0.2.3"],
                "verified_distinct_from_wan": true
            }],
            "post_exits": [], "exits_distinct": false,
            "artifacts": null, "probe_matrix": [], "probe_passes": 0, "probe_total": 0,
            "full_match": null, "failure_reason": "remote exit unavailable"
        })
    }

    #[test]
    fn reports_round_trip_with_partial_and_full_evidence() {
        let mut wire = diagnostic();
        let report: RendezvousDiagnosticReport = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(report).unwrap(), wire);

        wire["status"] = json!("pass");
        wire["failure_reason"] = Value::Null;
        wire["exits_distinct"] = json!(true);
        wire["artifacts"] = json!({
            "binary_sha256": "a", "probe_sha256": "b", "assets_manifest_sha256": "c",
            "hosts_match": true
        });
        wire["probe_matrix"] = json!([{
            "origin": "local", "transport": "tcp", "attempt": 1, "namespace": "probe",
            "passed": true, "server_peer_id": "server", "announced_peer_id": "a",
            "discovered_peer_id": "a", "ticket_exact_match": true, "duration_ms": 52,
            "error": null
        }]);
        wire["probe_passes"] = json!(1);
        wire["probe_total"] = json!(1);
        wire["full_match"] = json!({
            "discovery_namespace": "match", "bootstrap_transport": "quic",
            "host_peer_id": "a", "joiner_peer_id": "b", "host_relay_reserved_addr": "relay",
            "discovery_join_verified": true, "host_journal_path": "host.jsonl",
            "joiner_journal_path": "joiner.jsonl", "match_id": "m1", "winner_slot": 1,
            "final_turn": 25, "end_chain_hash": "chain", "terminal_dag_hash": "dag",
            "committed_turn_count": 25, "hashes_match": true, "dcutr_upgraded": false,
            "dcutr_observed_addr": null, "server_reservations_correlated": true,
            "server_circuits_correlated": true, "parental_ui_exercised": false
        });
        let report: RendezvousDiagnosticReport = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(report).unwrap(), wire);
    }

    #[test]
    fn invalid_headers_are_rejected_on_input_and_output() {
        for (field, invalid) in [
            ("schema", json!("other.v1")),
            ("evidence_class", json!("independent_residential")),
            ("satisfies_independent_residential_gate", json!(true)),
            ("status", json!("pending")),
        ] {
            let mut wire = diagnostic();
            wire[field] = invalid;
            assert!(serde_json::from_value::<RendezvousDiagnosticReport>(wire).is_err());
        }

        let mut report: RendezvousDiagnosticReport = serde_json::from_value(diagnostic()).unwrap();
        report.satisfies_independent_residential_gate = true;
        assert!(report.validate_boundary(Path::new("report.json")).is_err());
        assert!(serde_json::to_value(&report).is_err());
        report.satisfies_independent_residential_gate = false;
        report.status = "pending".into();
        assert!(serde_json::to_value(&report).is_err());
        report.status = "fail".into();
        report.schema = "other.v1".into();
        assert!(serde_json::to_value(&report).is_err());
    }

    #[test]
    fn boundary_checks_directory_components_and_resolves_aliases() {
        let report: RendezvousDiagnosticReport = serde_json::from_value(diagnostic()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("dist/evidence")).unwrap();
        std::fs::create_dir(root.join("dist/other")).unwrap();
        for path in ["runs/r1/report.json", "dist/evidence-copy/report.json"] {
            report.validate_boundary(&root.join(path)).unwrap();
        }
        for path in [
            "dist/evidence",
            "dist/./evidence/r1/report.json",
            "dist/other/../evidence/report.json",
        ] {
            assert!(report.validate_boundary(&root.join(path)).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("dist/evidence"), root.join("alias")).unwrap();
            let aliased = root.join("alias/r1/report.json");
            assert!(report.validate_boundary(&aliased).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dist_cannot_hide_the_evidence_directory() {
        let report: RendezvousDiagnosticReport = serde_json::from_value(diagnostic()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("build/other")).unwrap();
        std::os::unix::fs::symlink("build", root.join("dist")).unwrap();
        let traversal = root.join("dist/other/../evidence/report.json");
        assert!(report.validate_boundary(&traversal).is_err());
        std::fs::create_dir(root.join("build/evidence")).unwrap();
        assert!(report.validate_boundary(&traversal).is_err());
        let target = root.join("build/evidence/report.json");
        assert!(report.validate_boundary(&target).is_err());
        report
            .validate_boundary(&root.join("dist/other/report.json"))
            .unwrap();
    }
}
