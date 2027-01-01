mod stage;

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use fleetix::network_exec::{
    DaemonEvent, NetworkExecRequest, NetworkExecTarget, ProfileHealthReport,
    client::NetworkExecClient,
};

use super::orchestrator::Cancellation;
use super::{ExitObservation, Rendezvous1v1Args};
pub(super) use stage::{Peers, build_once_and_stage, load_peers};

#[cfg(feature = "mcp")]
pub(crate) fn validate_deployment(path: &std::path::Path, name: &str) -> Result<()> {
    stage::resolve(path, name, None, None).map(drop)
}

pub(super) struct Peer {
    pub client: NetworkExecClient,
    pub root: PathBuf,
    pub probe: PathBuf,
    pub game: PathBuf,
    pub library_path: String,
}

fn validate_health(report: &ProfileHealthReport, host: &str, profile: &str) -> Result<()> {
    ensure!(
        report.healthy && report.isolation_table_loaded,
        "{host} VPN profile is unhealthy"
    );
    ensure!(
        report.profile.host == host
            && report.profile.profile == profile
            && report.profile.namespace == format!("vpn-{profile}")
            && report.profile.interface == format!("wg-{profile}"),
        "{host} VPN inspection identity mismatch"
    );
    Ok(())
}

fn inspect_profile(client: &NetworkExecClient, host: &str, profile: &str) -> Result<()> {
    let report = client.inspect(profile).map_err(|mut e| {
        // Fleetix can include the local socket in an otherwise redacted diagnostic.
        if let NetworkExecTarget::Local { socket_path } = &client.target
            && let Some(path) = socket_path.to_str().filter(|s| !s.is_empty())
            && e.message.ends_with(path)
        {
            e.message.truncate(e.message.len() - path.len());
            e.message.push_str("[REDACTED]");
        }
        anyhow::anyhow!("{host} VPN inspection failed: {e}")
    })?;
    validate_health(&report, host, profile)
}

pub(super) fn validate_profiles_and_exits(
    peers: &Peers,
    cancel: &Cancellation,
    home_wan_ipv4: &mut String,
    exits: &mut Vec<ExitObservation>,
) -> Result<()> {
    let settings = &peers.settings;
    let dns_name = format!("{}.", settings.server.domain);
    let peers = [
        (
            &peers.local.client,
            settings.local_host.as_str(),
            settings.local_profile.as_str(),
        ),
        (
            &peers.remote.client,
            settings.remote_host.as_str(),
            settings.remote_profile.as_str(),
        ),
    ];
    for (client, host, profile) in peers {
        cancel.check()?;
        inspect_profile(client, host, profile)?;
    }

    let wan = egress(cancel, |args| {
        let out = Command::new("curl").args(args).output()?;
        Ok(out.status.success().then_some(out.stdout))
    })
    .context("Local host egress")?;
    *home_wan_ipv4 = wan.to_string();
    let mut previous = None;
    for (client, host, profile) in peers {
        let exit = egress(cancel, |args| {
            Ok(execute(client, host, profile, "curl", args, 15, cancel)?.map(String::into_bytes))
        })
        .with_context(|| format!("{host} VPN egress"))?;
        validate_exit(wan, previous, exit).with_context(|| format!("{host} VPN exit"))?;
        previous = Some(exit);
        // Force the DNS NSS backend, not /etc/hosts or the host's resolved cache.
        let records = execute(
            client,
            host,
            profile,
            "getent",
            &["-s", "dns", "ahostsv4", &dns_name],
            10,
            cancel,
        )?
        .with_context(|| format!("{host} {dns_name} lookup failed"))?;
        exits.push(ExitObservation {
            host: host.into(),
            profile: profile.into(),
            namespace: format!("vpn-{profile}"),
            public_ipv4: exit.to_string(),
            dns_resolved_ipv4: parse_dns(&records, wan)
                .with_context(|| format!("{host} {dns_name} DNS"))?,
            verified_distinct_from_wan: true,
        });
    }
    Ok(())
}

// Only an ordinary nonzero process exit is eligible for endpoint fallback.
// Never propagate daemon messages, stderr, or untrusted response bodies into reports.
fn execute(
    client: &NetworkExecClient,
    host: &str,
    profile: &str,
    program: &str,
    args: &[&str],
    timeout_secs: u64,
    cancel: &Cancellation,
) -> Result<Option<String>> {
    cancel.check()?;
    let mut stdout = String::new();
    let evidence = client
        .exec_streaming(
            NetworkExecRequest {
                profile: profile.into(),
                program: program.into(),
                args: args.iter().map(|s| (*s).into()).collect(),
                env: Default::default(),
                cwd: None,
                timeout_secs,
                max_output_bytes: 4096,
            },
            |event| {
                if let DaemonEvent::Stdout { chunk } = event {
                    stdout.push_str(chunk);
                }
            },
            &cancel.flag,
        )
        .map_err(|e| anyhow::anyhow!("{host} {program} execution failed: {:?}", e.code))?;
    ensure!(
        evidence.host == host
            && evidence.profile == profile
            && evidence.namespace == format!("vpn-{profile}")
            && evidence.interface == format!("wg-{profile}")
            && !evidence.timed_out
            && !evidence.cancelled
            && !evidence.stdout_truncated
            && !evidence.stderr_truncated
            && evidence.signal.is_none()
            && evidence.exit_code.is_some(),
        "{host} {program} execution evidence invalid or incomplete"
    );
    Ok((evidence.exit_code == Some(0)).then_some(stdout))
}

fn egress(
    cancel: &Cancellation,
    mut query: impl FnMut(&[&str]) -> Result<Option<Vec<u8>>>,
) -> Result<Ipv4Addr> {
    let mut answer = None;
    for url in ["https://api.ipify.org", "https://checkip.amazonaws.com"] {
        cancel.check()?;
        let Some(body) = query(&[
            "--disable",
            "--noproxy",
            "*",
            "--ipv4",
            "--silent",
            "--fail",
            "--connect-timeout",
            "4",
            "--max-time",
            "8",
            "--max-filesize",
            "64",
            "--write-out",
            "\n%{http_code}",
            url,
        ])?
        else {
            continue;
        };
        let Some(body) = body.strip_suffix(b"\n200") else {
            continue;
        };
        let ip = std::str::from_utf8(body)?
            .trim_ascii()
            .parse::<Ipv4Addr>()?;
        ensure_public(ip)?;
        ensure!(
            answer.is_none_or(|prior| prior == ip),
            "IPv4 echo services disagree"
        );
        answer = Some(ip);
    }
    answer.context("no public IPv4 echo response")
}

fn ensure_public(ip: Ipv4Addr) -> Result<()> {
    // IANA special-purpose, shared, documentation, benchmark and non-unicast ranges.
    ensure!(
        !ip.is_private()
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_documentation()
            && !matches!(
                ip.octets(),
                [0 | 224..=255, ..]
                    | [100, 64..=127, ..]
                    | [192, 0, 0, _]
                    | [192, 88, 99, _]
                    | [198, 18..=19, ..]
            ),
        "non-public IPv4 address"
    );
    Ok(())
}

fn validate_exit(wan: Ipv4Addr, other: Option<Ipv4Addr>, exit: Ipv4Addr) -> Result<()> {
    ensure_public(exit)?;
    ensure!(exit != wan, "VPN exit matches home WAN");
    ensure!(other != Some(exit), "VPN exits share an IPv4 address");
    Ok(())
}

fn parse_dns(records: &str, wan: Ipv4Addr) -> Result<Vec<String>> {
    ensure!(!records.is_empty(), "no A records");
    for line in records.lines() {
        let mut fields = line.split_ascii_whitespace();
        let ip = fields
            .next()
            .context("missing A record")?
            .parse::<Ipv4Addr>()?;
        ensure!(
            matches!(fields.next(), Some("STREAM" | "DGRAM" | "RAW")),
            "invalid DNS result"
        );
        ensure!(ip == wan, "A record does not match public ingress");
    }
    // getent emits a row per socket type; every row must name this one ingress.
    Ok(vec![wan.to_string()])
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAN: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);
    const LOCAL: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
    const REMOTE: Ipv4Addr = Ipv4Addr::new(9, 9, 9, 9);

    #[cfg(unix)]
    #[test]
    fn inspection_reports_transport_phase_without_socket_path() -> Result<()> {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        // Keep the address short and exercise Fragpipe's own path redaction.
        let dir = tempfile::tempdir_in("/tmp")?;
        let socket = dir.path().join("daemon.sock");
        let client = NetworkExecClient::local(&socket);
        let inspect = || {
            inspect_profile(&client, "local", "first")
                .unwrap_err()
                .to_string()
        };
        let missing = inspect();
        assert_eq!(
            missing,
            "local VPN inspection failed: ControllerDisconnected: daemon_socket_unavailable (NotFound): [REDACTED]"
        );

        let listener = UnixListener::bind(socket)?;
        let closed = std::thread::scope(|scope| {
            let request = scope.spawn(|| {
                let (stream, _) = listener.accept().unwrap();
                BufReader::new(stream)
                    .read_line(&mut String::new())
                    .unwrap()
            });
            let error = inspect();
            assert!(request.join().unwrap() > 0);
            error
        });
        assert_eq!(
            closed,
            "local VPN inspection failed: ControllerDisconnected: session_disconnected: read"
        );
        Ok(())
    }

    #[test]
    fn both_peers_require_a_healthy_matching_profile() {
        for (host, profile) in [("local", "first"), ("remote", "second")] {
            let mut report = ProfileHealthReport {
                profile: fleetix::network_exec::VpnExecProfile {
                    host: host.into(),
                    profile: profile.into(),
                    namespace: format!("vpn-{profile}"),
                    interface: format!("wg-{profile}"),
                    dns_servers: vec![],
                },
                netns_exists: true,
                interface_up: true,
                default_route_v4: true,
                default_route_v6: false,
                dns_resolv_present: true,
                isolation_table_loaded: true,
                handshake_age_secs: Some(5),
                rx_bytes: 1,
                tx_bytes: 1,
                healthy: false,
                failure_reasons: vec![],
            };
            assert!(validate_health(&report, host, profile).is_err());
            report.healthy = true;
            validate_health(&report, host, profile).unwrap();
            report.profile.namespace = "wrong".into();
            assert!(validate_health(&report, host, profile).is_err());
        }
    }

    #[test]
    fn exits_must_be_public_and_pairwise_distinct() {
        validate_exit(WAN, None, LOCAL).unwrap();
        validate_exit(WAN, Some(LOCAL), REMOTE).unwrap();
        assert!(validate_exit(WAN, Some(LOCAL), LOCAL).is_err());
        assert!(validate_exit(WAN, None, WAN).is_err());
        assert!(validate_exit(WAN, Some(LOCAL), WAN).is_err());
        for bad in [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "198.18.0.1",
            "203.0.113.1",
            "224.1.1.1",
            "255.255.255.255",
        ] {
            assert!(
                validate_exit(WAN, None, bad.parse().unwrap()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn echo_fallback_rejects_bad_or_conflicting_answers() {
        let check = |first: Option<&str>, second: Option<&str>| {
            let mut replies = [first, second].into_iter();
            egress(&Cancellation::default(), |_| {
                Ok(replies
                    .next()
                    .unwrap()
                    .map(|s| format!("{s}\n200").into_bytes()))
            })
        };
        assert_eq!(check(None, Some("8.8.8.8\n")).unwrap(), WAN);
        assert!(check(None, None).is_err());
        for bad in ["::1", "192.168.1.1", "8.8.8.8\n9.9.9.9", "9.9.9.9"] {
            assert!(check(Some("8.8.8.8"), Some(bad)).is_err());
        }
    }

    #[test]
    fn cancellation_during_wan_lookup_prevents_the_next_request() {
        let cancel = Cancellation::default();
        let mut calls = 0;
        let result = egress(&cancel, |_| {
            calls += 1;
            cancel
                .flag
                .store(true, std::sync::atomic::Ordering::Release);
            Ok(Some(b"8.8.8.8\n200".to_vec()))
        });
        assert_eq!(calls, 1);
        assert_eq!(result.unwrap_err().to_string(), "rendezvous run cancelled");
    }

    #[test]
    fn dns_requires_only_the_expected_ingress() {
        let ok = "8.8.8.8 STREAM relay.invalid\n8.8.8.8 DGRAM\n8.8.8.8 RAW\n";
        assert_eq!(parse_dns(ok, WAN).unwrap(), ["8.8.8.8"]);
        for bad in [
            "",
            "\n",
            "bad STREAM",
            "8.8.8.8",
            "1.1.1.1 STREAM",
            "8.8.8.8 STREAM\n1.1.1.1 RAW",
        ] {
            assert!(parse_dns(bad, WAN).is_err());
        }
    }
}
