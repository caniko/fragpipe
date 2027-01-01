use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{
    Cancellation, Endpoint, GameTransport, ProbeMatrixCell, Rendezvous1v1Args,
    RendezvousDiagnosticReport, bootstrap,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    passed: bool,
    transport: GameTransport,
    namespace: String,
    server_peer_id: String,
    announced_peer_id: String,
    discovered_peer_id: String,
    ticket_exact_match: bool,
    duration_ms: u64,
}

pub(in crate::rendezvous) fn plan(
    run_id: &str,
    hosts: [&str; 2],
) -> impl Iterator<Item = ProbeMatrixCell> {
    (0..8).map(move |i| ProbeMatrixCell {
        origin: hosts[usize::from(i / 4)].into(),
        transport: if i % 4 < 2 {
            GameTransport::Tcp
        } else {
            GameTransport::Quic
        },
        attempt: i % 2 + 1,
        namespace: format!("diag.vpn.{run_id}.{i}"),
        passed: false,
        server_peer_id: String::new(),
        announced_peer_id: String::new(),
        discovered_peer_id: String::new(),
        ticket_exact_match: false,
        duration_ms: 0,
        error: None,
    })
}

fn exact_ticket(cell: &ProbeMatrixCell, server: &str) -> bool {
    cell.ticket_exact_match
        && cell.server_peer_id == server
        && !cell.announced_peer_id.trim().is_empty()
        && cell.announced_peer_id != server
        && cell.announced_peer_id == cell.discovered_peer_id
}

fn record(cell: &mut ProbeMatrixCell, stdout: &str, server: &str) -> Result<()> {
    let probe: Probe = serde_json::from_str(stdout).context("invalid probe stdout")?;
    cell.server_peer_id = probe.server_peer_id;
    cell.announced_peer_id = probe.announced_peer_id;
    cell.discovered_peer_id = probe.discovered_peer_id;
    cell.ticket_exact_match = probe.ticket_exact_match;
    cell.duration_ms = probe.duration_ms;
    ensure!(
        probe.transport == cell.transport && probe.namespace == cell.namespace,
        "probe returned a different transport or namespace"
    );
    ensure!(
        probe.passed && exact_ticket(cell, server),
        "probe failed or peer/ticket mismatch"
    );
    cell.passed = true;
    Ok(())
}

fn validate_cells(
    cells: &[ProbeMatrixCell],
    run_id: &str,
    hosts: [&str; 2],
    server: &str,
) -> Result<()> {
    ensure!(
        cells.len() == 8
            && cells
                .iter()
                .zip(plan(run_id, hosts))
                .all(|(got, expected)| {
                    got.origin == expected.origin
                        && got.transport == expected.transport
                        && got.attempt == expected.attempt
                        && got.namespace == expected.namespace
                        && got.passed
                        && got.error.is_none()
                        && exact_ticket(got, server)
                }),
        "expected 8/8 verified rendezvous probes"
    );
    Ok(())
}

pub(super) fn validate(
    report: &RendezvousDiagnosticReport,
    settings: &super::super::RendezvousConfig,
) -> Result<()> {
    ensure!(
        report.probe_total == 8 && report.probe_passes == 8,
        "incomplete probe matrix"
    );
    validate_cells(
        &report.probe_matrix,
        &report.run_id,
        settings.hosts(),
        &settings.server.peer_id,
    )
}

pub(super) fn run(
    args: &Rendezvous1v1Args,
    endpoints: [Endpoint<'_>; 2],
    run_id: &str,
    cells: &mut Vec<ProbeMatrixCell>,
    cancel: &Cancellation,
) -> Result<()> {
    cells.clear();
    let start = Instant::now();
    let settings = endpoints[0].settings;
    let server = &settings.server;
    for (index, mut cell) in plan(run_id, settings.hosts()).enumerate() {
        cancel.check()?;
        let left = Duration::from_secs(args.timeout_secs).saturating_sub(start.elapsed());
        ensure!(!left.is_zero(), "probe matrix timed out");
        let transport = match cell.transport {
            GameTransport::Tcp => "tcp",
            GameTransport::Quic => "quic",
        };
        let endpoint = endpoints[index / 4];
        let request = endpoint.staged(
            &endpoint.peer.probe,
            vec![
                "--bootstrap".into(),
                bootstrap(server, cell.transport),
                "--expected-peer-id".into(),
                server.peer_id.clone(),
                "--namespace".into(),
                cell.namespace.clone(),
                "--transport".into(),
                transport.into(),
            ],
            left.as_secs().clamp(1, 25),
        )?;
        let started = Instant::now();
        if let Err(error) = endpoint
            .capture(request, &cancel.flag)
            .and_then(|stdout| record(&mut cell, &stdout, &server.peer_id))
        {
            cell.error = Some(error.to_string());
            cell.duration_ms = started.elapsed().as_millis() as u64;
        }
        cells.push(cell);
    }
    validate_cells(cells, run_id, settings.hosts(), &server.peer_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const SERVER: &str = "relay";
    const HOSTS: [&str; 2] = ["first", "second"];

    fn response(cell: &ProbeMatrixCell) -> serde_json::Value {
        json!({"passed":true, "ticket_exact_match":true, "namespace":cell.namespace,
            "transport":cell.transport, "server_peer_id":SERVER, "announced_peer_id":"announcer",
            "discovered_peer_id":"announcer", "duration_ms":12})
    }

    #[test]
    fn requires_all_eight_distinct_attempts() {
        let mut cells: Vec<_> = plan("42", HOSTS).collect();
        for cell in &mut cells {
            let stdout = response(cell).to_string();
            record(cell, &stdout, SERVER).unwrap();
        }
        validate_cells(&cells, "42", HOSTS, SERVER).unwrap();
        assert!(validate_cells(&cells[..7], "42", HOSTS, SERVER).is_err());
        cells[7].passed = false;
        assert!(validate_cells(&cells, "42", HOSTS, SERVER).is_err());
        cells[7].passed = true;
        cells[7].namespace = cells[6].namespace.clone();
        assert!(validate_cells(&cells, "42", HOSTS, SERVER).is_err());
    }

    #[test]
    fn rejects_wrong_endpoint_peer_namespace_or_ticket_even_on_exit_zero() {
        for (field, value) in [
            ("passed", json!(false)),
            ("ticket_exact_match", json!(false)),
            ("server_peer_id", json!("other")),
            ("announced_peer_id", json!("other")),
            ("discovered_peer_id", json!("other")),
            ("namespace", json!("stale")),
            ("transport", json!("quic")),
        ] {
            let mut cell = plan("42", HOSTS).next().unwrap();
            let mut probe = response(&cell);
            probe[field] = value;
            assert!(
                record(&mut cell, &probe.to_string(), SERVER).is_err(),
                "{field}"
            );
            assert!(!cell.passed);
        }
    }
}
